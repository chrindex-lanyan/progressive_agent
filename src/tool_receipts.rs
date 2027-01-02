//! What the model sees. The durable receipt still owns the exact execution
//! evidence used by recovery, job acknowledgements, the operator and exports.
use serde_json::{Map, Value};

/// Leave unrelated tools, rejected calls and uncertain foreground effects intact.
pub(crate) fn model_content(name: &str, normalized: &Value) -> Option<String> {
    model_content_with_evidence(name, normalized, None)
}

pub(crate) fn model_content_with_evidence(
    name: &str,
    normalized: &Value,
    evidence_ref: Option<String>,
) -> Option<String> {
    if normalized["status"] != "completed" || normalized["effect"] == "unknown" {
        return None;
    }
    let source = &normalized["result"];
    let result = match name {
        "command.execute" if source["code"] != "job_accepted" => {
            source["scripts"].as_array()?;
            command(source, None)?
        }
        "job.start" | "job.read" | "command.execute" => job(source)?,
        _ => return None,
    };
    let mut receipt = without(normalized, &["result"])?;
    receipt.insert("result".into(), Value::Object(result));
    if let Some(evidence_ref) = evidence_ref {
        // Member history keeps only the start of older receipts. Even the
        // artifact descriptors of a command batch can exceed that prefix.
        #[derive(serde::Serialize)]
        struct MemberReceipt {
            evidence_ref: String,
            #[serde(flatten)]
            receipt: Map<String, Value>,
        }
        return serde_json::to_string(&MemberReceipt {
            evidence_ref,
            receipt,
        })
        .ok();
    }
    serde_json::to_string(&receipt).ok()
}

/// Keep offsets in the original UTF-8 text. A short ref resolves through the
/// original receipt, never through a mutable list of UI search results.
pub(crate) fn recall_content(
    call: uuid::Uuid,
    source: &Value,
    remaining: crate::recall::Remaining,
) -> String {
    use serde_json::json;
    let evidence = |row: &Value| {
        let mut item = json!({
            "ref": crate::recall::event_ref(call, row["seq"].as_str().unwrap_or_default()),
            "seq": row["seq"], "role": row["role"], "source": row["source"],
            "created_at": row["created_at"], "representation": row["representation"],
        });
        if let Some(name) = row["tool_name"].as_str() {
            item["tool_name"] = json!(crate::runtime::wire_tool_name(name));
        }
        item
    };
    let mut result = if let Some(hits) = source["matches"].as_array() {
        let rows: Vec<_> = hits
            .iter()
            .map(|hit| {
                let mut row = evidence(hit);
                if hit["neighbor_of_event_id"].is_string() {
                    row["neighbor"] = json!(true);
                } else if hit["match_start"].is_number() {
                    row["match_start"] = hit["match_start"].clone();
                    row["match_end"] = hit["match_end"].clone();
                }
                for key in [
                    "snippet",
                    "snippet_start",
                    "snippet_end",
                    "snippet_truncated",
                ] {
                    row[key] = hit[key].clone();
                }
                row
            })
            .collect();
        let mut page = json!({"matches":rows, "has_more":source["has_more"]});
        if source["next_cursor"].is_string() {
            page["next_cursor"] = json!(crate::recall::page_ref(call));
            page["limit_reason"] = source["limit_reason"].clone();
        }
        page
    } else if source["status"] == "duplicate" {
        json!({"hint":"Reuse the earlier result in this run."})
    } else {
        let mut row = evidence(&source["source"]);
        for key in [
            "text",
            "start_offset",
            "next_offset",
            "end_of_event",
            "truncated",
        ] {
            row[key] = source[key].clone();
        }
        row
    };
    for key in [
        "status",
        "historical_evidence",
        "instruction_authority",
        "effective",
    ] {
        if let Some(value) = source.get(key) {
            result[key] = value.clone();
        }
    }
    result["remaining"] = json!(remaining);
    json!({"status":"completed","effect":"read","result":result}).to_string()
}

// Copy only the retained fields. In particular, don't clone then discard large
// command lines, encoded job chunks or the previews of already paged output.
fn without(value: &Value, omit: &[&str]) -> Option<Map<String, Value>> {
    let mut fields = Map::new();
    for (key, value) in value.as_object()? {
        if omit.contains(&key.as_str())
            || (matches!(key.as_str(), "artifacts" | "not_started")
                && value.as_array().is_some_and(Vec::is_empty))
        {
            continue;
        }
        fields.insert(key.clone(), value.clone());
    }
    Some(fields)
}

fn job(source: &Value) -> Option<Map<String, Value>> {
    let mut result = without(source, &["job", "output"])?;
    let job = &source["job"];
    let mut state = without(
        job,
        &[
            "request",
            "result",
            "session_id",
            "created_at",
            "updated_at",
            "finished_at",
        ],
    )?;
    if job["reason"].is_null() {
        state.remove("reason");
    }
    if !job["result"].is_null() {
        let terminal = &job["result"];
        // A failed log write may leave the process preview as the only copy.
        let page = source
            .get("output")
            .filter(|_| terminal["code"] != "output_persistence_failed");
        let mut outcome = command(terminal, page)?;
        // Successful observation of a finished job need not imply exit 0.
        for field in ["business_success", "diagnostic"] {
            if let Some(value) = outcome.remove(field) {
                result.insert(field.into(), value);
            }
        }
        state.insert("result".into(), Value::Object(outcome));
    }
    result.insert("job".into(), Value::Object(state));
    if let Some(page) = source.get("output") {
        // The job row and page are one snapshot. Keep the counters on job,
        // the cursor and the requested log range on output.
        let mut output = without(
            page,
            &[
                "session_id",
                "job_id",
                "output_bytes",
                "output_truncated",
                "chunks",
            ],
        )?;
        let chunks = page["chunks"].as_array()?;
        let mut shown = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            chunk["text"].as_str()?;
            shown.push(Value::Object(without(
                chunk,
                &["created_at", "data_base64"],
            )?));
        }
        output.insert("chunks".into(), Value::Array(shown));
        result.insert("output".into(), Value::Object(output));
    }
    Some(result)
}

// A Windows code page or a UTF-16 BOM may be identifiable only in the full
// capture. Keep that decoding on the last page if the log text disagrees.
fn needs_decoded_preview(page: &Value, key: &str, stream: &Value) -> bool {
    if stream["encoding"].as_str().is_none_or(|e| e == "utf-8") {
        return false;
    }
    let Some(mut preview) = stream["preview"].as_str().filter(|s| !s.is_empty()) else {
        return false;
    };
    let mut seen = false;
    for chunk in page["chunks"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter(|c| c["stream"] == key)
    {
        let Some(rest) = preview.strip_suffix(chunk["text"].as_str().unwrap_or_default()) else {
            return true;
        };
        preview = rest;
        seen = true;
        if chunk["offset"] == 0 {
            return !preview.is_empty();
        }
    }
    // An earlier poll may have stopped at an apparent incomplete character.
    !seen
}

fn command(source: &Value, page: Option<&Value>) -> Option<Map<String, Value>> {
    let mut result = without(source, &["scripts"])?;
    let Some(scripts) = source.get("scripts") else {
        return Some(result);
    };
    let scripts = scripts.as_array()?;
    // Job pages may omit process previews. Mention stderr only on pages
    // showing it, never on an empty poll or a merged SSH log.
    let page_stderr = page
        .and_then(|p| p["chunks"].as_array())
        .is_some_and(|chunks| {
            chunks.iter().any(|c| {
                c["stream"] == "stderr" && c["text"].as_str().is_some_and(|s| !s.is_empty())
            })
        });
    let mut review_stderr = false;
    let mut shown = Vec::with_capacity(scripts.len());
    for script in scripts {
        let mut row = without(script, &["stdout", "stderr"])?;
        row.retain(|key, value| match key.as_str() {
            "signal" | "code" => !value.is_null(),
            "timed_out" | "cancelled" | "stdout_truncated" | "stderr_truncated" => value != false,
            "timeout_ms" | "batch_timeout_ms" => script["timed_out"] == true,
            "business_success" => scripts.len() > 1,
            _ => true,
        });
        for (key, flag) in [
            ("stdout", "stdout_truncated"),
            ("stderr", "stderr_truncated"),
        ] {
            let Some(stream) = script.get(key) else {
                continue;
            };
            // Local logs are append-only. On capture overflow the final
            // preview also has a rolling tail that is absent from the log.
            let omit_preview = page.is_some_and(|p| {
                p["has_more"] == true
                    || (script[flag] != true && !needs_decoded_preview(p, key, stream))
            });
            if key == "stderr" && script["exit_code"] == 0 && (!omit_preview || page_stderr) {
                review_stderr |= stream
                    .as_str()
                    .or_else(|| stream["preview"].as_str())
                    .is_some_and(|text| !text.is_empty());
            }
            if let Some(text) = stream.as_str() {
                if !text.is_empty() && !omit_preview {
                    row.insert(key.into(), stream.clone());
                }
            } else if !omit_preview || stream.get("artifact").is_some() {
                let mut output = without(stream, &["sha256", "bytes", "preview"])?;
                if !omit_preview && stream["preview"] != "" {
                    output.insert("preview".into(), stream.get("preview")?.clone());
                }
                output.retain(|key, value| match key.as_str() {
                    "encoding" => value != "utf-8",
                    "preview_truncated" => !omit_preview && value != false,
                    "complete" => value != true || stream.get("artifact").is_some(),
                    _ => true,
                });
                if !output.is_empty() {
                    row.insert(key.into(), Value::Object(output));
                }
            }
        }
        shown.push(Value::Object(row));
    }
    if review_stderr {
        result.insert(
            "diagnostic".into(),
            "Review stderr on scripts that exited 0.".into(),
        );
    }
    result.insert("scripts".into(), Value::Array(shown));
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shown(name: &str, receipt: &Value) -> Value {
        let text = model_content(name, receipt).unwrap();
        assert!(text.len() < receipt.to_string().len());
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn foreground_keeps_local_previews_and_ssh_exit_evidence() {
        let local = json!({"status":"completed","effect":"confirmed","artifacts":[],
        "result":{"business_success":true,"output_complete":true,"scripts":[{
            "ordinal":0,"exit_code":0,"reaped":true,"business_success":true,
            "execution_boundary":"host_no_os_sandbox","timed_out":false,"timeout_ms":30000,
            "stdout":{"preview":"done","bytes":4,"sha256":"digest","complete":true,
                "encoding":"utf-8","preview_truncated":false},
            "stderr":{"preview":"","bytes":0,"complete":true,"encoding":"utf-8"}
        }]}});
        let model = shown("command.execute", &local);
        let row = &model["result"]["scripts"][0];
        assert_eq!(row["stdout"], json!({"preview":"done"}));
        assert!(row.get("stderr").is_none() && row.get("timeout_ms").is_none());
        assert_eq!(row["exit_code"], 0);
        assert_eq!(model["result"]["business_success"], true);
        assert!(model["result"].get("diagnostic").is_none());
        assert_eq!(model["effect"], "confirmed");

        let ssh = json!({"status":"completed","effect":"read","artifacts":[],
            "result":{"business_success":false,"output_complete":false,"scripts":[{
                "ordinal":0,"exit_code":7,"stdout":"","stderr":"compile failed",
                "stderr_truncated":true,"signal":null,"hint":"check cwd"
            }],"not_started":[{"ordinal":1,"code":"previous_business_failure"}]}});
        let model = shown("command.execute", &ssh);
        let row = &model["result"]["scripts"][0];
        assert_eq!(row["exit_code"], 7);
        assert_eq!(row["stderr"], "compile failed");
        assert_eq!(row["stderr_truncated"], true);
        assert_eq!(row["hint"], "check cwd");
        assert_eq!(model["result"]["not_started"], ssh["result"]["not_started"]);
        assert_eq!(model["result"]["business_success"], false);
        assert_eq!(model["result"]["output_complete"], false);
        assert!(model["result"].get("diagnostic").is_none());
    }

    #[test]
    fn successful_stderr_is_flagged_once_without_reclassifying_the_command() {
        let mut receipt = json!({"status":"completed","effect":"confirmed","artifacts":[],
        "result":{"business_success":true,"hint":"Check the complete artifact.","scripts":[
            {"ordinal":0,"exit_code":0,"timeout_ms":30000,"business_success":true,
             "stderr":{"preview":"compiler warning","bytes":16,"sha256":"digest","encoding":"utf-8","complete":true}},
            {"ordinal":1,"exit_code":0,"timeout_ms":30000,"business_success":true,
             "stderr":{"preview":"Git progress","bytes":12,"sha256":"digest","complete":true}}
        ]}});
        let model = shown("command.execute", &receipt);
        let result = &model["result"];
        assert!(result["diagnostic"].as_str().unwrap().contains("stderr"));
        assert_eq!(model.to_string().matches("diagnostic").count(), 1);
        assert_eq!(result["hint"], receipt["result"]["hint"]);
        assert_eq!(result["business_success"], true);
        assert_eq!(result["scripts"][1]["stderr"]["preview"], "Git progress");
        assert_eq!(result["scripts"][1]["exit_code"], 0);

        // SSH foreground scripts use plain text. An earlier failure inside one
        // shell need not change its final exit code.
        receipt["result"]["scripts"] = json!([
            {"ordinal":0,"exit_code":0,"stderr":"head: file not found","stdout":"done",
             "stderr_truncated":false,"stdout_truncated":false,"cancelled":false,"signal":null}
        ]);
        let model = shown("command.execute", &receipt);
        assert_eq!(model["result"]["diagnostic"], result["diagnostic"]);
        assert_eq!(model["result"]["business_success"], true);

        // The zero exit and stderr must belong to the same script.
        receipt["result"]["business_success"] = json!(false);
        receipt["result"]["scripts"] = json!([
            {"ordinal":0,"exit_code":0,"stderr":"","stdout":"done"},
            {"ordinal":1,"exit_code":7,"stderr":"failed"}
        ]);
        assert!(
            shown("command.execute", &receipt)["result"]
                .get("diagnostic")
                .is_none()
        );
    }

    #[test]
    fn job_diagnostic_follows_separate_stderr_on_the_delivered_page() {
        let mut receipt = json!({"status":"completed","effect":"read","artifacts":[],"result":{
        "job":{"id":"job","status":"completed","effect":"confirmed","request":{},
            "result":{"business_success":true,"scripts":[{"exit_code":0,
                "stderr":{"preview":"warning","encoding":"utf-8","complete":true}}]}},
        "output":{"next_seq":2,"has_more":false,"chunks":[
            {"stream":"stderr","text":"warning","data_base64":"d2FybmluZw=="}
        ]}}});
        let page = shown("job.read", &receipt);
        assert!(page["result"]["diagnostic"].is_string());
        assert_eq!(page["result"]["business_success"], true);
        assert_eq!(page.to_string().matches("warning").count(), 1);
        receipt["result"]["output"]["chunks"] = json!([]);
        assert!(
            shown("job.read", &receipt)["result"]
                .get("diagnostic")
                .is_none()
        );
        receipt["result"]["job"]["result"]["scripts"] = json!([{"exit_code":0}]);
        receipt["result"]["output"]["chunks"] =
            json!([{"stream":"stdout","text":"merged SSH log","data_base64":"..."}]);
        assert!(
            shown("job.read", &receipt)["result"]
                .get("diagnostic")
                .is_none()
        );
    }

    #[test]
    fn job_reads_do_not_repeat_earlier_pages_or_the_request() {
        let mut receipt = json!({"status":"completed","effect":"read","artifacts":[],"result":{
        "timed_out":false,"process_inspection":{"group_state":"unverifiable"},
        "job":{"id":"job","session_id":"session","status":"completed","effect":"confirmed",
            "reason":"nonzero_exit","request":{"arguments":{"command":"original command"}},
            "output_bytes":8,"output_truncated":false,
            "result":{"business_success":false,"reaped":true,"output_complete":true,
                "scripts":[{"exit_code":7,"stdout":{"preview":"old\nnew\n","complete":true}}]}},
        "output":{"next_seq":2,"has_more":false,"chunks":[
            {"seq":2,"offset":4,"stream":"stdout","text":"new\n","data_base64":"bmV3Cg=="}
        ]}}});
        let model = shown("job.read", &receipt);
        let result = &model["result"];
        assert_eq!(result["business_success"], false);
        assert_eq!(result["job"]["result"]["scripts"][0]["exit_code"], 7);
        assert_eq!(result["job"]["result"]["reaped"], true);
        assert_eq!(result["process_inspection"]["group_state"], "unverifiable");
        assert_eq!(result["output"]["next_seq"], 2);
        assert_eq!(result["output"]["has_more"], false);
        assert_eq!(result["output"]["chunks"][0]["text"], "new\n");
        assert!(result["output"]["chunks"][0].get("data_base64").is_none());
        assert!(result["job"].get("request").is_none());
        assert!(!model.to_string().contains("old"));
        receipt["result"]["output"]["chunks"] = json!([]);
        let empty = shown("job.read", &receipt);
        assert_eq!(empty["result"]["output"]["chunks"], json!([]));
        assert!(!empty.to_string().contains("new"));
    }

    #[test]
    fn truncated_job_keeps_rolling_tail_and_artifact_outside_the_append_only_log() {
        let mut receipt = json!({"status":"completed","effect":"read","artifacts":[],"result":{
            "timed_out":false,"hint":"verify before retry",
            "job":{"status":"failed","effect":"unknown","request":{},"output_truncated":true,
                "result":{"code":"timeout","output_complete":false,"reaped":true,"scripts":[{
                    "timed_out":true,"timeout_ms":2000,"signal":9,"stdout_truncated":true,
                    "stdout":{"preview":"head...tail","complete":false,
                        "preview_truncated":true,"artifact":{"sha256":"artifact"}}
                }]}},
            "output":{"next_seq":1,"has_more":false,"chunks":[]}}});
        let model = shown("job.read", &receipt);
        let result = &model["result"];
        let script = &result["job"]["result"]["scripts"][0];
        assert_eq!(result["timed_out"], false);
        assert_eq!(result["job"]["effect"], "unknown");
        assert_eq!(result["hint"], "verify before retry");
        assert_eq!(script["timed_out"], true);
        assert_eq!(script["signal"], 9);
        assert_eq!(script["stdout"]["preview"], "head...tail");
        assert_eq!(script["stdout"]["artifact"]["sha256"], "artifact");
        receipt["result"]["output"]["has_more"] = json!(true);
        let first = shown("job.read", &receipt);
        assert!(!first.to_string().contains("head...tail"));
        assert_eq!(first["result"]["job"]["output_truncated"], true);
    }

    #[test]
    fn job_text_keeps_a_non_utf8_preview_only_when_the_page_cannot_show_it() {
        let mut receipt = json!({"status":"completed","effect":"read","artifacts":[],"result":{
        "job":{"status":"completed","request":{},"output_truncated":false,
            "result":{"output_complete":true,"scripts":[{
                "stdout":{"encoding":"utf-16le","preview":"A中","complete":true,
                    "artifact":{"sha256":"raw"}}}]}},
        "output":{"next_seq":2,"has_more":false,"chunks":[
            {"seq":2,"offset":4,"stream":"stdout","text":"-N","data_base64":"LU4="}
        ]}}});
        let model = shown("job.read", &receipt);
        assert_eq!(
            model["result"]["job"]["result"]["scripts"][0]["stdout"]["preview"],
            "A中"
        );
        receipt["result"]["output"]["chunks"][0]["text"] = json!("中");
        let model = shown("job.read", &receipt);
        assert!(
            model["result"]["job"]["result"]["scripts"][0]["stdout"]
                .get("preview")
                .is_none()
        );
    }

    #[test]
    fn failed_job_log_write_keeps_the_only_process_preview() {
        let receipt = json!({"status":"completed","effect":"read","artifacts":[],"result":{
            "job":{"status":"failed","effect":"unknown","request":{},
                "result":{"code":"output_persistence_failed","business_success":false,
                    "output_complete":false,"scripts":[{"stderr":{"preview":"only evidence"}}]}},
            "output":{"next_seq":0,"has_more":false,"chunks":[]}}});
        let model = shown("job.read", &receipt);
        let outcome = &model["result"]["job"]["result"];
        assert_eq!(outcome["code"], "output_persistence_failed");
        assert_eq!(outcome["scripts"][0]["stderr"]["preview"], "only evidence");
        assert_eq!(outcome["output_complete"], false);
    }

    #[test]
    fn acceptance_and_handoff_are_not_process_success() {
        for name in ["command.execute", "job.start"] {
            let receipt = json!({"status":"completed","effect":"confirmed","artifacts":[],
                "result":{"code":"job_accepted","hint":"Do not rerun","business_success":null,
                    "promoted_from_foreground":name=="command.execute",
                    "job":{"id":"job","status":"starting","request":{"scripts":["large"]},"result":null}}});
            let model = shown(name, &receipt);
            let result = &model["result"];
            assert_eq!(result["code"], "job_accepted");
            assert_eq!(result["hint"], "Do not rerun");
            assert_eq!(result.get("business_success"), Some(&Value::Null));
            assert_eq!(result["job"], json!({"id":"job","status":"starting"}));
        }
    }

    #[test]
    fn unrelated_or_uncertain_results_stay_verbatim() {
        let receipt = json!({"status":"completed","effect":"unknown","result":{"scripts":[]}});
        assert!(model_content("command.execute", &receipt).is_none());
        let receipt = json!({"status":"failed","effect":"none","result":{"format_error":true}});
        assert!(model_content("job.start", &receipt).is_none());
        let receipt = json!({"status":"completed","effect":"read","result":{"scripts":[]}});
        assert!(model_content("file.read", &receipt).is_none());
        assert!(model_content("job.read", &receipt).is_none());
    }
}
