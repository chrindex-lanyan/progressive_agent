use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

impl Tab {
    pub(super) async fn action(&mut self, args: Value, human: bool) -> Result<Value> {
        let op = args["action"].as_str().ok_or(INVALID)?;
        let origin = self.origin.ascii_serialization();
        match op {
            "navigate" => {
                self.takeover = human;
                self.navigate(args["url"].as_str().ok_or(INVALID)?).await?;
                return Ok(json!({"ok":true,"origin":origin}));
            }
            "takeover" | "release" | "show" => {
                if op == "show" {
                    if !self.instance.headed {
                        return Err("browser_desktop_unavailable");
                    }
                    let window = self
                        .call(
                            "Browser.getWindowForTarget",
                            json!({"targetId":self.target}),
                        )
                        .await?;
                    self.call(
                        "Browser.setWindowBounds",
                        json!({"windowId":window["windowId"],"bounds":{"windowState":"normal"}}),
                    )
                    .await?;
                    self.call("Page.bringToFront", json!({})).await?;
                }
                self.takeover = op != "release";
                self.model_pointer = None;
                return Ok(json!({"ok":true}));
            }
            // A blocked redirect still owns a live tab. The operator must
            // be able to release or close it without seeing its contents.
            "frame" => {
                if self.ready {
                    let image = self.preview().await;
                    // A Page.frameNavigated event can arrive while capturing.
                    if self.ready {
                        return Ok(
                            json!({"active":true,"takeover":self.takeover,"origin":origin,
                            "desktop":self.instance.headed, "pointer":self.model_pointer,
                            "image_base64":image?,"width":WIDTH,"height":HEIGHT}),
                        );
                    }
                }
                return Ok(
                    json!({"active":true,"blocked":true,"takeover":self.takeover,"origin":origin}),
                );
            }
            _ if !self.ready => return Err(DENIED),
            _ if human && args.get("origin").is_some_and(|value| value != &origin) => {
                return Err(DENIED);
            }
            _ => {}
        }
        match op {
            "snapshot" => {
                let tree = self.call("Accessibility.getFullAXTree", json!({})).await?;
                if !self.ready {
                    return Err(DENIED);
                }
                return Ok(snapshot(&tree));
            }
            "console" => return Ok(json!({"entries":self.console})),
            "network" => return Ok(json!({"entries":self.network})),
            "screenshot" => return self.screenshot().await,
            "click" => {
                let (x, y) = if human {
                    point(&args)?
                } else {
                    let node = self.element(&args).await?;
                    self.node_position(node).await?
                };
                self.call(
                    "Input.dispatchMouseEvent",
                    json!({"type":"mouseMoved","x":x,"y":y}),
                )
                .await?;
                if !human {
                    self.model_pointer = Some(json!({"x":x,"y":y,"action":"click"}));
                }
                for kind in ["mousePressed", "mouseReleased"] {
                    self.call(
                        "Input.dispatchMouseEvent",
                        json!({"type":kind,"x":x,"y":y,"button":"left","clickCount":1}),
                    )
                    .await?;
                }
            }
            "scroll" => {
                let (x, y) = point(&args)?;
                let delta_y = args["delta_y"].as_f64().ok_or(INVALID)?;
                let delta_x = args["delta_x"].as_f64().unwrap_or(0.0);
                self.call(
                    "Input.dispatchMouseEvent",
                    json!({"type":"mouseWheel","x":x,"y":y,"deltaX":delta_x,"deltaY":delta_y}),
                )
                .await?;
            }
            "type" => {
                let text = args["text"]
                    .as_str()
                    .filter(|t| !t.is_empty() && t.len() <= 16384)
                    .ok_or(INVALID)?;
                if !human {
                    let node = self.element(&args).await?;
                    self.call("DOM.focus", node.clone()).await?;
                    // A missing visual box must not prevent typing into an already focused node.
                    self.model_pointer = self
                        .node_position(node)
                        .await
                        .ok()
                        .map(|(x, y)| json!({"x":x,"y":y,"action":"type"}));
                }
                self.call("Input.insertText", json!({"text":text})).await?;
            }
            "key" => {
                let key = args["key"].as_str().ok_or(INVALID)?;
                let code = match key {
                    "Enter" => 13,
                    "Tab" => 9,
                    "Backspace" => 8,
                    "Escape" => 27,
                    "Delete" => 46,
                    "ArrowUp" => 38,
                    "ArrowDown" => 40,
                    "ArrowRight" => 39,
                    "ArrowLeft" => 37,
                    "Home" => 36,
                    "End" => 35,
                    "PageUp" => 33,
                    "PageDown" => 34,
                    _ => return Err(INVALID),
                };
                for kind in ["rawKeyDown", "keyUp"] {
                    self.call(
                        "Input.dispatchKeyEvent",
                        json!({"type":kind,"key":key,"code":key,"windowsVirtualKeyCode":code}),
                    )
                    .await?;
                }
            }
            _ => return Err(INVALID),
        }
        Ok(json!({"ok":true}))
    }

    async fn navigate(&mut self, url: &str) -> Result<()> {
        let previously_ready = self.ready;
        self.loaded = false;
        self.redirected = false;
        self.ready = false;
        self.model_pointer = None;
        self.frame = None;
        self.console.clear();
        self.network.clear();
        if let Some(forward) = &self.instance.forward {
            forward.begin_navigation();
        }
        let result = self.call("Page.navigate", json!({"url":url})).await?;
        // A redirect may already have reached another handler.
        if !self.redirected && result.get("errorText").is_some() {
            if let Some(forward) = &self.instance.forward {
                if let Some(reason) = forward.failure_before_send() {
                    return Err(reason);
                }
            } else if result["errorText"] == "net::ERR_CONNECTION_REFUSED" {
                return Err("browser_connection_refused");
            }
        }
        if result.get("errorText").is_some() || result["isDownload"] == true {
            return Err("browser_navigation_failed");
        }
        // Same-document changes do not create a loader or emit DOMContentLoaded.
        if result.get("loaderId").is_none() && previously_ready {
            self.ready = true;
        } else {
            let wait = async {
                while !self.loaded {
                    let data = self.socket.next().await;
                    self.message(data).await?;
                }
                Ok(())
            };
            timeout(Duration::from_secs(8), wait)
                .await
                .unwrap_or(Err(TIMEOUT))?;
        }
        self.ready.then_some(()).ok_or("browser_navigation_failed")
    }

    async fn element(&mut self, args: &Value) -> Result<Value> {
        let id = args["node_id"].as_u64().filter(|n| *n > 0).ok_or(INVALID)?;
        let node = json!({"backendNodeId":id});
        let details = self.call("DOM.describeNode", node.clone()).await?;
        if let Some(attrs) = details["node"]["attributes"].as_array()
            && attrs.chunks_exact(2).any(|pair| {
                pair[0] == "type"
                    && pair[1].as_str().is_some_and(|t| {
                        t.eq_ignore_ascii_case("file") || t.eq_ignore_ascii_case("password")
                    })
            })
        {
            return Err("browser_human_control_required");
        }
        Ok(node)
    }

    async fn node_position(&mut self, node: Value) -> Result<(f64, f64)> {
        self.call("DOM.scrollIntoViewIfNeeded", node.clone())
            .await?;
        let result = self.call("DOM.getBoxModel", node).await?;
        let quad = &result["model"]["border"];
        let center = |index: usize| -> Result<f64> {
            Ok(
                (quad[index].as_f64().ok_or(COMMAND)? + quad[index + 4].as_f64().ok_or(COMMAND)?)
                    / 2.0,
            )
        };
        Ok((center(0)?, center(1)?))
    }

    async fn preview(&mut self) -> Result<String> {
        if self.last_preview.replace(Instant::now()).is_none() {
            self.call(
                "Page.startScreencast",
                json!({"format":"jpeg","quality":PREVIEW_QUALITY,"maxWidth":WIDTH,"maxHeight":HEIGHT}),
            )
            .await?;
        }
        match &self.frame {
            Some(frame) => Ok(frame.clone()),
            None => {
                let image = self
                    .capture(json!({"format":"jpeg","quality":PREVIEW_QUALITY}))
                    .await?;
                if image.len() <= PREVIEW_LIMIT {
                    Ok(image)
                } else {
                    self.capture(json!({"format":"jpeg","quality":55})).await
                }
            }
        }
    }

    async fn capture(&mut self, options: Value) -> Result<String> {
        let mut result = self.call("Page.captureScreenshot", options).await?;
        match result["data"].take() {
            Value::String(data) if self.ready => Ok(data),
            _ => Err(COMMAND),
        }
    }

    async fn screenshot(&mut self) -> Result<Value> {
        let data = self
            .capture(json!({"format":"png","captureBeyondViewport":false}))
            .await?;
        let bytes = STANDARD.decode(data).map_err(|_| COMMAND)?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("browser_screenshot_too_large");
        }
        let root = self.dir.join("artifacts");
        fs::create_dir_all(&root).await.map_err(|_| COMMAND)?;
        if !fs::symlink_metadata(&root).await.is_ok_and(|m| m.is_dir()) {
            return Err(COMMAND);
        }
        let name = format!("{}.png", Uuid::new_v4());
        let mut file = fs::File::create_new(root.join(&name))
            .await
            .map_err(|_| COMMAND)?;
        file.write_all(&bytes).await.map_err(|_| COMMAND)?;
        file.flush().await.map_err(|_| COMMAND)?;
        Ok(json!({"pa_image_artifacts":[name],"width":WIDTH,"height":HEIGHT}))
    }
}

fn point(args: &Value) -> Result<(f64, f64)> {
    let x = args["x"]
        .as_f64()
        .filter(|n| (0.0..f64::from(WIDTH)).contains(n))
        .ok_or(INVALID)?;
    let y = args["y"]
        .as_f64()
        .filter(|n| (0.0..f64::from(HEIGHT)).contains(n))
        .ok_or(INVALID)?;
    Ok((x, y))
}

/// Return the public labels and roles, never field values, HTML or scripts.
fn snapshot(tree: &Value) -> Value {
    let mut rows = Vec::new();
    let mut bytes = 0;
    for node in tree["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|node| node["ignored"] != true)
    {
        let Some(id) = node["backendDOMNodeId"].as_u64() else {
            continue;
        };
        let role = node["role"]["value"].as_str().unwrap_or_default();
        if matches!(role, "InlineTextBox" | "generic" | "none") {
            continue;
        }
        let name = node["name"]["value"].as_str().unwrap_or_default();
        let row =
            json!({"node_id":id,"role":role,"name":name.chars().take(320).collect::<String>()});
        bytes += row.to_string().len() + 1;
        if bytes > 60 * 1024 {
            return json!({"nodes":rows,"truncated":true});
        }
        rows.push(row);
    }
    json!({"nodes":rows,"truncated":false})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_omits_form_values_and_ignored_nodes() {
        let tree = json!({"nodes":[
            {"backendDOMNodeId":6,"role":{"value":"textbox"},"name":{"value":"Login"},"value":{"value":"private input"}},
            {"backendDOMNodeId":7,"ignored":true,"name":{"value":"hidden"}}
        ]});
        assert_eq!(
            snapshot(&tree),
            json!({"nodes":[{"node_id":6,"role":"textbox","name":"Login"}],"truncated":false})
        );
    }
}
