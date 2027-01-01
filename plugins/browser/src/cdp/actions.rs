use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

impl Tab {
    pub(super) async fn action(&mut self, args: Value, human: bool) -> Result<Value> {
        let op = args["action"].as_str().ok_or(INVALID)?;
        let origin = self.origin.ascii_serialization();
        // Passive frame polling must never reflow a page under model control.
        if human
            && matches!(op, "navigate" | "takeover")
            && self.socket.native_id().is_none()
            && let Some(size) = sidebar_viewport(&args)
            && self.viewport_size != size
        {
            if self.last_preview.take().is_some() {
                self.call("Page.stopScreencast", json!({})).await?;
            }
            self.call(
                "Emulation.setDeviceMetricsOverride",
                json!({"width":size[0],"height":size[1],"deviceScaleFactor":1,"mobile":false}),
            )
            .await?;
            self.viewport_size = size;
            self.frame = None;
            self.popup_refresh = None;
        }
        match op {
            "navigate" => {
                self.set_control(human).await?;
                self.navigate(args["url"].as_str().ok_or(INVALID)?).await?;
                return Ok(json!({"ok":true,"origin":self.origin.ascii_serialization()}));
            }
            "takeover" | "release" | "show" => {
                if op == "show" {
                    if !self.socket.headed() {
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
                self.set_control(op != "release").await?;
                self.model_pointer = None;
                return Ok(json!({"ok":true}));
            }
            // A blocked redirect still owns a live tab. The operator must
            // be able to release or close it without seeing its contents.
            "frame" => {
                if self.ready {
                    if args["native"] == true
                        && let Some(view) = self.socket.native_id()
                    {
                        return Ok(
                            json!({"active":true,"native_view":view,"takeover":self.takeover,"origin":origin}),
                        );
                    }
                    let (width, height) = self.viewport().await?;
                    let image = self.preview(&args).await;
                    // A Page.frameNavigated event can arrive while capturing.
                    if self.ready {
                        let (id, data, format) = image?;
                        let mut response = json!({"active":true,"takeover":self.takeover,"origin":origin,
                            "desktop":self.socket.headed(), "pointer":self.model_pointer,
                            "frame_id":id,"width":width,"height":height});
                        if let Some(data) = data {
                            response["image_base64"] = data.into();
                            response["image_format"] = format.into();
                        }
                        return Ok(response);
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
                    point(&args, self.viewport().await?)?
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
                let (x, y) = point(&args, self.viewport().await?)?;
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
        // Defer the composite capture to the next image request. A native
        // WebView or an inactive sidebar needs no additional CDP traffic.
        if matches!(op, "click" | "key") || self.popup_refresh.is_some() {
            self.popup_refresh = Some(Instant::now());
        }
        if !human && matches!(op, "click" | "type") && self.socket.native_id().is_some() {
            self.highlight_pointer().await?;
        }
        Ok(json!({"ok":true}))
    }

    // A regular WebUI can view a desktop page through the image fallback.
    // CDP input uses CSS pixels, independent of the PNG or JPEG resolution.
    async fn viewport(&mut self) -> Result<(f64, f64)> {
        if self.socket.native_id().is_none() {
            let [width, height] = self.viewport_size;
            return Ok((width.into(), height.into()));
        }
        let metrics = self.call("Page.getLayoutMetrics", json!({})).await?;
        let viewport = &metrics["cssVisualViewport"];
        Ok((
            viewport["clientWidth"].as_f64().ok_or(COMMAND)?,
            viewport["clientHeight"].as_f64().ok_or(COMMAND)?,
        ))
    }

    async fn highlight_pointer(&mut self) -> Result<()> {
        if let Some(point) = &self.model_pointer {
            let x = point["x"].as_f64().unwrap_or_default().round() as i32;
            let y = point["y"].as_f64().unwrap_or_default().round() as i32;
            self.send(
                "Overlay.highlightRect",
                json!({"x":x.saturating_sub(8),"y":y.saturating_sub(8),
                "width":16,"height":16,"color":{"r":0,"g":130,"b":240,"a":0.45},
                "outlineColor":{"r":0,"g":90,"b":200,"a":0.95}}),
            )
            .await?;
        } else {
            self.send("Overlay.hideHighlight", json!({})).await?;
        }
        Ok(())
    }

    async fn set_control(&mut self, interactive: bool) -> Result<()> {
        if self.socket.native_id().is_some() {
            self.send("Overlay.hideHighlight", json!({})).await?;
            self.call("PA.control", json!({"interactive":interactive}))
                .await?;
        }
        self.takeover = interactive;
        Ok(())
    }

    async fn navigate(&mut self, url: &str) -> Result<()> {
        let previously_ready = self.ready;
        self.loaded = false;
        self.redirected = false;
        self.ready = false;
        self.model_pointer = None;
        self.frame = None;
        self.popup_refresh = None;
        self.console.clear();
        self.network.clear();
        if let Some(forward) = self.socket.forward() {
            forward.begin_navigation();
        }
        if self.takeover && self.socket.forward().is_none() {
            let tree = self.call("Page.getFrameTree", json!({})).await?;
            self.opening_frame = tree["frameTree"]["frame"]["id"].as_str().map(str::to_owned);
        }
        let result = self.call("Page.navigate", json!({"url":url})).await;
        self.opening_frame = None;
        let result = result?;
        if result["errorText"] == "net::ERR_BLOCKED_BY_CLIENT" && self.redirected {
            return Err("browser_redirect_blocked");
        }
        // A redirect may already have reached another handler.
        if !self.redirected && result.get("errorText").is_some() {
            if let Some(forward) = self.socket.forward() {
                if let Some(reason) = forward.failure_before_send() {
                    return Err(reason);
                }
            } else if matches!(
                result["errorText"].as_str(),
                Some("net::ERR_PROXY_CONNECTION_FAILED" | "net::ERR_TUNNEL_CONNECTION_FAILED")
            ) {
                return Err("browser_proxy_failed");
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

    async fn select_open(&mut self) -> Result<bool> {
        let doc = self.call("DOM.getDocument", json!({"depth":0})).await?;
        let result = self
            .call(
                "DOM.querySelector",
                json!({
                    "nodeId":doc["root"]["nodeId"],"selector":"select:open"
                }),
            )
            .await;
        // getDocument implicitly enables DOM events. WebView2 already
        // subscribes to them for the model pointer overlay.
        if self.socket.native_id().is_none() {
            self.send("DOM.disable", json!({})).await?;
        }
        Ok(result?["nodeId"].as_u64().is_some_and(|n| n != 0))
    }

    async fn capture_preview(&mut self) -> Result<String> {
        let image = self
            .capture(json!({"format":"jpeg","quality":PREVIEW_QUALITY}))
            .await?;
        if image.len() > PREVIEW_LIMIT {
            return self.capture(json!({"format":"jpeg","quality":55})).await;
        }
        Ok(image)
    }

    async fn preview(&mut self, args: &Value) -> Result<(String, Option<String>, &'static str)> {
        if self.last_preview.replace(Instant::now()).is_none() {
            self.call(
                "Page.startScreencast",
                json!({"format":"jpeg","quality":PREVIEW_QUALITY,"maxWidth":self.viewport_size[0],"maxHeight":self.viewport_size[1]}),
            )
            .await?;
        }
        let previous = args["if_frame_id"].as_str();
        if self.popup_refresh.is_some_and(|due| Instant::now() >= due) {
            let open = match self.select_open().await {
                Ok(open) => open,
                // Older engines may not support :open. Still capture the input once.
                Err(COMMAND) if self.ready => false,
                Err(error) => return Err(error),
            };
            let image = self.capture_preview().await?;
            // A navigation while awaiting CDP clears the pending capture.
            if self.popup_refresh.is_some() {
                if self.frame.as_ref().is_none_or(|old| old.jpeg != image) {
                    self.frame = Some(Preview::new(image));
                }
                self.popup_refresh = open.then(|| Instant::now() + Duration::from_millis(250));
            }
        }
        // A stationary viewport can be sharpened without encoding PNG during
        // scroll. Keep JPEG if a new frame arrives or PNG exceeds the RPC limit.
        let png = if args["lossless"] == true
            && self
                .frame
                .as_ref()
                .is_some_and(|f| Some(f.id.as_str()) == previous)
        {
            match self
                .capture(json!({"format":"png","captureBeyondViewport":false}))
                .await
            {
                Ok(data) if data.len() <= PREVIEW_LIMIT => Some(data),
                Ok(_) => None,
                Err(COMMAND) if self.ready => None,
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        if self.frame.is_none() {
            let image = self.capture_preview().await?;
            // A screencast update may have arrived while capturing.
            self.frame.get_or_insert_with(|| Preview::new(image));
        }
        let frame = self.frame.as_ref().ok_or(COMMAND)?;
        if Some(frame.id.as_str()) == previous {
            Ok((frame.id.clone(), png, "png"))
        } else {
            Ok((frame.id.clone(), Some(frame.jpeg.clone()), "jpeg"))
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
        let highlighted = self.socket.native_id().is_some() && self.model_pointer.is_some();
        if highlighted {
            self.send("Overlay.hideHighlight", json!({})).await?;
        }
        let data = self
            .capture(json!({"format":"png","captureBeyondViewport":false}))
            .await;
        if highlighted {
            self.highlight_pointer().await?;
        }
        let data = data?;
        let bytes = STANDARD.decode(data).map_err(|_| COMMAND)?;
        if bytes.len() > 4 * 1024 * 1024 {
            return Err("browser_screenshot_too_large");
        }
        // PNG IHDR records the actual pixel size, including desktop DPI.
        let dimension = |offset: usize| -> Result<u32> {
            let word = bytes.get(offset..offset + 4).ok_or(COMMAND)?;
            Ok(u32::from_be_bytes(word.try_into().map_err(|_| COMMAND)?))
        };
        let (width, height) = (dimension(16)?, dimension(20)?);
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
        Ok(json!({"pa_image_artifacts":[name],"width":width,"height":height}))
    }
}

// Match the available aspect ratio while keeping a desktop layout and
// bounding the number of pixels encoded for each preview.
fn sidebar_viewport(args: &Value) -> Option<[u32; 2]> {
    let width = args["viewport"]["width"].as_u64()?;
    let height = args["viewport"]["height"].as_u64()?;
    if width == 0 || height == 0 {
        return None;
    }
    let css_width = width.clamp(800, 1440);
    let css_height = (height as f64 * css_width as f64 / width as f64).floor();
    Some([css_width as u32, css_height.clamp(480.0, 1440.0) as u32])
}

fn point(args: &Value, (width, height): (f64, f64)) -> Result<(f64, f64)> {
    let x = args["x"]
        .as_f64()
        .filter(|n| (0.0..width).contains(n))
        .ok_or(INVALID)?;
    let y = args["y"]
        .as_f64()
        .filter(|n| (0.0..height).contains(n))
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
    fn sidebar_preview_preserves_aspect_ratio_within_desktop_bounds() {
        let viewport = |w, h| sidebar_viewport(&json!({"viewport":{"width":w,"height":h}}));
        assert_eq!(sidebar_viewport(&json!({})), None);
        assert_eq!(viewport(0, 800), None);
        assert_eq!(viewport(500, 800), Some([800, 1280]));
        assert_eq!(viewport(1024, 768), Some([1024, 768]));
        assert_eq!(viewport(320, 1000), Some([800, 1440]));
        assert_eq!(viewport(2000, 400), Some([1440, 480]));
    }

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
