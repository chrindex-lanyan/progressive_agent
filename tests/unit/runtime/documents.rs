use super::*;

#[test]
fn document_wire_names_are_portable_injective_and_reversible() {
    let temp = tempfile::tempdir().unwrap();
    let host = ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let names: Vec<String> = wire_definitions(host.definitions())
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    let unique: std::collections::BTreeSet<_> = names.iter().collect();
    assert_eq!(unique.len(), names.len());
    assert!(names.iter().all(|name| {
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
    }));
    for name in [
        "document.capabilities",
        "document.inspect",
        "document.write",
    ] {
        assert!(names.iter().any(|wire| wire == wire_tool_name(name)));
        assert_eq!(core_tool_name(wire_tool_name(name)), name);
        assert_eq!(
            decode_wire_arguments("help", json!({"names":[wire_tool_name(name)]})).unwrap(),
            json!({"names":[name]})
        );
    }
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES; run with --include-ignored in the plugin environment"]
async fn document_tools_preserve_four_originals_in_runtime_replay_reopen_and_export() {
    let python = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_PYTHON").expect("document Python"),
    );
    let fixtures = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixtures"),
    );
    let formats = ["docx", "xlsx", "pptx", "pdf"];
    let specs: Vec<_> = formats
        .iter()
        .map(|format| {
            (
                *format,
                "document.inspect",
                json!({"path":format!("sample.{format}"),"format":format,"limit":1}),
            )
        })
        .collect();
    let mut f = fixture(
        vec![
            calls(&specs),
            text("Four original documents inspected locally"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let mut originals = Vec::new();
    for format in formats {
        let name = format!("sample.{format}");
        let bytes = std::fs::read(fixtures.join(&name)).unwrap();
        std::fs::write(f.workspace.join(name), &bytes).unwrap();
        use sha2::{Digest, Sha256};
        let asset = crate::journal::AssetRef {
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            bytes: bytes.len() as u64,
        };
        originals.push((asset, bytes));
    }
    use_document_python(&mut f, python).await;
    submit(&f).await;
    done(&f).await;
    let requests = f.mock.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    let results: Vec<Value> = messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
        .collect();
    assert_eq!(results.len(), 4);
    for result in results {
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(result["effect"], "none");
        assert_eq!(result["result"]["next_start"], 2);
        assert_eq!(result["artifacts"].as_array().unwrap().len(), 1);
    }
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let displayed: Vec<Value> = transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row.get("artifact_display").cloned())
        .collect();
    assert_eq!(displayed.len(), 4);
    for (index, format) in formats.iter().enumerate() {
        assert_eq!(displayed[index]["tool"], "document.inspect");
        assert_eq!(displayed[index]["version"], 1);
        assert_eq!(
            displayed[index]["items"][0]["asset"],
            json!(originals[index].0)
        );
        assert_eq!(
            displayed[index]["items"][0]["source_path"],
            format!("sample.{format}")
        );
        assert!(
            displayed[index]["items"][0]["filename"]
                .as_str()
                .unwrap()
                .ends_with(&format!(".{format}"))
        );
        std::fs::write(
            f.workspace.join(format!("sample.{format}")),
            b"changed after inspection",
        )
        .unwrap();
    }
    // Operator delivery does not grant the model document artifact access.
    let model_list = f
        .runtime
        .store
        .lock()
        .unwrap()
        .session_artifact_list(
            serde_json::from_value(json!({"session_id":f.session,"limit":5})).unwrap(),
            &|| Ok(()),
        )
        .unwrap();
    assert!(model_list["artifacts"].as_array().unwrap().is_empty());
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    {
        let store = f.runtime.store.lock().unwrap();
        let export = crate::bundle::build_export(
            &store,
            f.session,
            Default::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(
            crate::bundle::verify_bundle(&export.bytes).unwrap()["verified"],
            true
        );
        for (asset, bytes) in &originals {
            assert_eq!(store.read_asset(asset).unwrap(), *bytes);
        }
    }
    f.runtime.shutdown();
    done(&f).await;
    assert_eq!(f.runtime.leaders.load(Ordering::SeqCst), 0);
    let data = f._temp.path().join("data");
    let scratch = f._temp.path().join("document-reopen-scratch");
    let store = f.runtime.store.clone();
    let workspace = f.workspace.clone();
    tokio::task::spawn_blocking(move || {
        let replacement = Storage::open(&scratch, &workspace).unwrap();
        let mut guard = store.lock().unwrap();
        drop(std::mem::replace(&mut *guard, replacement));
        *guard = Storage::open(&data, &workspace).unwrap();
    })
    .await
    .unwrap();
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let after_reopen: Vec<Value> = transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row.get("artifact_display").cloned())
        .collect();
    assert_eq!(after_reopen, displayed);
    let reopened = f.runtime.store.lock().unwrap();
    for (asset, bytes) in &originals {
        assert_eq!(reopened.read_asset(asset).unwrap(), *bytes);
    }
    let export = crate::bundle::build_export(
        &reopened,
        f.session,
        Default::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(
        crate::bundle::verify_bundle(&export.bytes).unwrap()["verified"],
        true
    );
}

async fn use_document_python(f: &mut Fixture, python: std::path::PathBuf) {
    f.runtime.shutdown();
    let tools = Arc::new(
        ToolHost::new(
            &f.workspace,
            ToolSettings {
                document_python: Some(python),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let (events, _) = broadcast::channel(256);
    f.runtime = RuntimeService::new(
        f.runtime.store.clone(),
        tools,
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
        events,
    );
    f.runtime.recover().await.unwrap();
}

fn write_document(path: &str, content: &str) -> Value {
    json!({
        "path":path,
        "format":"docx",
        "operations":[{"op":"append_paragraph","text":content}]
    })
}

fn tool_result_row<'a>(transcript: &'a Value, provider_id: &str) -> &'a Value {
    transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["type"] == "tool.result" && row["message"]["tool_call_id"] == provider_id)
        .unwrap()
}

fn tool_result_content(row: &Value) -> Value {
    serde_json::from_str(row["message"]["content"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn document_write_instruction_gate_precedes_intent_and_approval() {
    let path = "reports/blocked.docx";
    let mut f = fixture(
        vec![
            calls(&[(
                "document-blocked",
                "document.write",
                write_document(path, "blocked"),
            )]),
            text("Document instructions received"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    std::fs::create_dir(f.workspace.join("reports")).unwrap();
    std::fs::write(
        f.workspace.join("reports/AGENTS.md"),
        "Use the reporting team template.\n",
    )
    .unwrap();
    // Preparation can freeze an executable without Python packages.
    // The instruction gate prevents the subprocess from starting.
    use_document_python(&mut f, "/usr/bin/python3".into()).await;
    set_fixture_read_only(&f).await;
    submit(&f).await;
    done(&f).await;

    assert!(!f.workspace.join(path).exists());
    let history = events(&f).await;
    assert!(!history.iter().any(|event| {
        matches!(
            event.kind.as_str(),
            "tool.intent" | "approval.requested" | "tool.started"
        )
    }));
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let row = tool_result_row(&transcript, "document-blocked");
    let result = tool_result_content(row);
    assert_eq!(result["status"], "denied");
    assert_eq!(result["effect"], "none");
    assert_eq!(result["result"]["code"], "project_instructions_required");
    assert_eq!(
        result["result"]["scope_dirs"],
        json!([{"kind":"write","dir":"reports"}])
    );
    assert_eq!(result["artifacts"], json!([]));
    assert!(row.get("artifact_display").is_none());
}

fn zip_entry(bytes: &[u8], name: &str) -> Vec<u8> {
    use std::io::Read as _;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let mut member = archive.by_name(name).unwrap();
    let mut contents = Vec::new();
    member.read_to_end(&mut contents).unwrap();
    contents
}

#[tokio::test]
async fn confined_document_creation_uses_workspace_policy_but_escape_is_rejected() {
    let mut f = fixture_with_ai_review(
        vec![
            calls(&[
                (
                    "inside",
                    "document.write",
                    write_document("report.docx", "local"),
                ),
                (
                    "outside",
                    "document.write",
                    write_document("../escape.docx", "never"),
                ),
            ]),
            text("Document requests returned"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    use_document_python(&mut f, "/usr/bin/python3".into()).await;
    submit(&f).await;
    done(&f).await;

    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
    let history = events(&f).await;
    assert!(history.iter().all(|e| e.kind != "approval.requested"));
    assert_eq!(
        history.iter().filter(|e| e.kind == "tool.intent").count(),
        1
    );
    assert!(history.iter().any(|e| e.kind == "audit.note"
        && e.payload["source"] == "policy"
        && e.payload["category"] == "workspace_builtin_policy"
        && e.payload["reason"] == "confined_workspace_document_creation"));
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    assert_eq!(
        tool_result_content(tool_result_row(&transcript, "outside"))["effect"],
        "none"
    );
    assert!(!f._temp.path().join("escape.docx").exists());
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON with the Python document plugin dependencies"]
async fn document_write_approval_output_and_download_survive_reopen_and_export() {
    let python = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_PYTHON").expect("document Python"),
    );
    let rejected = "rejected.docx";
    let output = "approved.docx";
    let paragraph = "Durable approved Office output";
    let mut f = fixture(
        vec![
            calls(&[(
                "write-rejected",
                "document.write",
                write_document(rejected, "never"),
            )]),
            calls(&[(
                "write-approved",
                "document.write",
                write_document(output, paragraph),
            )]),
            text("Document generated after approval"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    use_document_python(&mut f, python).await;
    set_fixture_read_only(&f).await;
    submit(&f).await;

    let denied = waiting(&f, None).await;
    assert!(!f.workspace.join(rejected).exists());
    f.runtime
        .approve(f.session, denied, false, "Reject the first output".into())
        .await
        .unwrap();

    let allowed = waiting(&f, Some(denied)).await;
    assert!(!f.workspace.join(rejected).exists());
    assert!(!f.workspace.join(output).exists());
    f.runtime
        .approve(f.session, allowed, true, "Approve the shown DOCX".into())
        .await
        .unwrap();
    done(&f).await;

    assert!(!f.workspace.join(rejected).exists());
    let bytes = std::fs::read(f.workspace.join(output)).unwrap();
    let xml = String::from_utf8(zip_entry(&bytes, "word/document.xml")).unwrap();
    assert!(xml.contains(&format!("<w:t>{paragraph}</w:t>")));
    let asset = crate::journal::AssetRef {
        sha256: crate::compaction::digest(&bytes),
        bytes: bytes.len() as u64,
    };
    let mime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let rejected_row = tool_result_row(&transcript, "write-rejected");
    let rejected_result = tool_result_content(rejected_row);
    assert_eq!(rejected_result["effect"], "none");
    assert_eq!(rejected_result["result"]["code"], "approval_denied");
    assert_eq!(rejected_result["artifacts"], json!([]));
    assert!(rejected_row.get("artifact_display").is_none());

    let row = tool_result_row(&transcript, "write-approved");
    let result = tool_result_content(row);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "confirmed");
    assert_eq!(result["result"]["path"], output);
    assert_eq!(result["result"]["format"], "docx");
    assert_eq!(result["result"]["size"], asset.bytes);
    assert_eq!(result["result"]["sha256"], asset.sha256);
    assert_eq!(result["result"]["created"], true);
    assert_eq!(result["result"]["operation_count"], 1);
    assert!(
        result["result"]["limitations"]
            .as_array()
            .is_some_and(|limitations| !limitations.is_empty())
    );
    assert!(result["result"].get("source").is_none());
    assert_eq!(
        result["result"]["condition_scope"],
        "coordinated_harness_writers"
    );
    assert_eq!(result["result"]["permission_policy"], "owner_only");
    assert_eq!(result["result"]["durability"], "file_and_parent_synced");
    assert_eq!(
        result["artifacts"],
        json!([{"asset":asset,"media_type":mime}])
    );
    let display = row["artifact_display"].clone();
    assert_eq!(
        display,
        json!({
            "version":1,"tool":"document.write",
            "items":[{
                "artifact_index":0,
                "asset":asset,
                "media_type":mime,
                "filename":format!("document-write-{}-1.docx", &asset.sha256[..12]),
                "source_path":output
            }]
        })
    );

    let history = events(&f).await;
    let primary = history
        .iter()
        .find(|event| {
            event.kind == "tool.result" && event.payload["provider_tool_id"] == "write-approved"
        })
        .unwrap();
    assert_eq!(
        primary.payload["primary_result_event_id"],
        json!(primary.event_id)
    );
    assert_eq!(row["event_id"], json!(primary.event_id));
    let call = &primary.payload["call_id"];
    let intent = history
        .iter()
        .find(|event| event.kind == "tool.intent" && event.payload["call_id"] == *call)
        .unwrap();
    assert_eq!(intent.payload["plan"]["name"], "document.write");
    assert_eq!(intent.payload["plan"]["risk"], "ask");
    let evaluations = approval::approval_evaluations(&history);
    assert_eq!(evaluations.len(), 2);
    assert!(evaluations.iter().all(
        |row| row["source"] == "human" && row["fallback_reason"] == "session_permission_policy"
    ));
    let starts: Vec<_> = history
        .iter()
        .filter(|event| event.kind == "tool.started")
        .collect();
    assert_eq!(starts.len(), 1);
    for key in ["call_id", "run_id", "step_id", "plan_hash"] {
        assert_eq!(starts[0].payload[key], intent.payload[key]);
    }

    assert_saved_document_download(&mut f, output, "write-approved", &display, &bytes).await;
}

async fn assert_saved_document_download(
    f: &mut Fixture,
    output: &str,
    provider_id: &str,
    display: &Value,
    bytes: &[u8],
) {
    use base64::Engine as _;

    let asset: crate::journal::AssetRef =
        serde_json::from_value(display["items"][0]["asset"].clone()).unwrap();
    std::fs::remove_file(f.workspace.join(output)).unwrap();
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    reopen_fixture(f).await;
    let after_reopen = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    assert_eq!(
        &tool_result_row(&after_reopen, provider_id)["artifact_display"],
        display
    );
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    assert!(!f.workspace.join(output).exists());

    let export = {
        let store = f.runtime.store.lock().unwrap();
        crate::bundle::build_export(
            &store,
            f.session,
            Default::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert_eq!(
        crate::bundle::verify_bundle(&export.bytes).unwrap()["verified"],
        true
    );
    assert_eq!(
        zip_entry(&export.bytes, &format!("assets/{}", asset.sha256)).as_slice(),
        bytes
    );

    // Transfer the reopened storage to Core to exercise the operator RPC.
    f.runtime.shutdown();
    let scratch = Storage::open(&f._temp.path().join("download-scratch"), &f.workspace).unwrap();
    let storage = std::mem::replace(&mut *f.runtime.store.lock().unwrap(), scratch);
    let core = crate::core::Core::new(storage, 4);
    core.initialized();
    let operator = Uuid::new_v4();
    let client = core
        .handle(
            operator,
            "client.open",
            json!({"key":"document-write-test"}),
        )
        .await
        .unwrap();
    let response = core
        .handle(
            operator,
            "rpc.dispatch",
            json!({"client_ref":client["client_ref"],"request":crate::wire::request(
                1, "session.asset", json!({"session_id":f.session,"reference":display["items"][0]["asset"]})
            )}),
        )
        .await
        .unwrap();
    assert!(response["response"].get("error").is_none(), "{response}");
    let page = &response["response"]["result"];
    assert_eq!(page["eof"], true);
    assert_eq!(page["bytes"], asset.bytes);
    assert_eq!(page["next_offset"], asset.bytes);
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(page["data_base64"].as_str().unwrap())
            .unwrap()
            .as_slice(),
        bytes
    );
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES; run in the pinned plugin environment"]
async fn document_write_pdf_approval_keeps_original_and_delivers_the_edited_copy() {
    let python = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_PYTHON").expect("document Python"),
    );
    let fixtures = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixture directory"),
    );
    let source = "sample.pdf";
    let output = "selected.pdf";
    let mime = "application/pdf";
    let original = std::fs::read(fixtures.join(source)).unwrap();
    let source_sha = crate::compaction::digest(&original);
    let args = json!({
        "path":output,"format":"pdf","source":source,"expected_sha256":source_sha,
        "operations":[{"op":"select_pages","pages":[2]}]
    });
    let mut f = fixture(
        vec![
            calls(&[("pdf-write", "document.write", args.clone())]),
            text("Selected PDF pages saved after approval"),
        ],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    std::fs::write(f.workspace.join(source), &original).unwrap();
    use_document_python(&mut f, python).await;
    set_fixture_read_only(&f).await;
    submit(&f).await;

    let pending_id = waiting(&f, None).await;
    let approvals = f.runtime.approvals(f.session).await.unwrap();
    let pending = approvals["approvals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|approval| approval["id"] == json!(pending_id) && approval["status"] == "pending")
        .unwrap();
    assert_eq!(pending["request"]["plan"]["name"], "document.write");
    assert_eq!(pending["request"]["plan"]["risk"], "ask");
    assert_eq!(pending["request"]["plan"]["arguments"], args);
    assert!(!f.workspace.join(output).exists());
    f.runtime
        .approve(
            f.session,
            pending_id,
            true,
            "Approve the selected PDF pages".into(),
        )
        .await
        .unwrap();
    done(&f).await;

    let bytes = std::fs::read(f.workspace.join(output)).unwrap();
    assert_ne!(bytes, original);
    assert_eq!(std::fs::read(f.workspace.join(source)).unwrap(), original);
    let asset = crate::journal::AssetRef {
        sha256: crate::compaction::digest(&bytes),
        bytes: bytes.len() as u64,
    };
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let row = tool_result_row(&transcript, "pdf-write");
    let result = tool_result_content(row);
    assert_eq!(result["status"], "completed");
    assert_eq!(result["effect"], "confirmed");
    assert_eq!(result["result"]["path"], output);
    assert_eq!(result["result"]["format"], "pdf");
    assert_eq!(result["result"]["sha256"], asset.sha256);
    assert_eq!(
        result["result"]["source"],
        json!({
            "path":source,"sha256":source_sha,"bytes":original.len(),"media_type":mime
        })
    );
    assert_eq!(
        result["artifacts"],
        json!([{"asset":asset,"media_type":mime}])
    );
    let display = &row["artifact_display"];
    assert_eq!(
        display,
        &json!({
            "version":1,"tool":"document.write",
            "items":[{
                "artifact_index":0,"asset":asset,"media_type":mime,
                "filename":format!("document-write-{}-1.pdf", &asset.sha256[..12]),
                "source_path":output
            }]
        })
    );
    assert_saved_document_download(&mut f, output, "pdf-write", display, &bytes).await;
    assert_eq!(std::fs::read(f.workspace.join(source)).unwrap(), original);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
#[ignore = "requires pinned Office/PDF renderers, PA_OFFICE_PREVIEW_HOME, PA_OFFICE_PREVIEW_FIXTURES and PA_DOCUMENT_TEST_PYTHON"]
async fn office_preview_real_rpc_renders_three_saved_formats_without_persisting_png() {
    use base64::Engine as _;
    use std::collections::BTreeMap;

    let fixtures = std::path::PathBuf::from(
        std::env::var_os("PA_OFFICE_PREVIEW_FIXTURES").expect("Office preview fixtures"),
    );
    let python = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_PYTHON").expect("document Python"),
    );
    let formats = ["docx", "xlsx", "pptx"];
    let specs: Vec<_> = formats
        .into_iter()
        .map(|format| {
            (
                format,
                "document.inspect",
                json!({"path":format!("edited.{format}"),"format":format,"limit":1}),
            )
        })
        .collect();
    let mut f = fixture(
        vec![calls(&specs), text("Three Office documents inspected")],
        RuntimeSettings {
            context_budget_tokens: Some(1_048_576),
            ..Default::default()
        },
    )
    .await;
    let originals: Vec<_> = formats
        .into_iter()
        .map(|format| {
            let name = format!("edited.{format}");
            let bytes = std::fs::read(fixtures.join(&name)).unwrap();
            std::fs::write(f.workspace.join(&name), &bytes).unwrap();
            (format, name, bytes)
        })
        .collect();
    let original_assets = originals
        .iter()
        .map(|(_, _, bytes)| {
            (
                std::ffi::OsString::from(crate::compaction::digest(bytes)),
                bytes.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    assert_eq!(original_assets.len(), formats.len());
    use_document_python(&mut f, python).await;
    submit(&f).await;
    done(&f).await;
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let mut requests = Vec::new();
    for (format, name, bytes) in originals {
        let row = tool_result_row(&transcript, format);
        let result = tool_result_content(row);
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(result["effect"], "none");
        let item = &row["artifact_display"]["items"][0];
        let sha256 = crate::compaction::digest(&bytes);
        assert_eq!(item["artifact_index"], 0);
        assert_eq!(item["asset"]["sha256"], sha256);
        assert_eq!(item["asset"]["bytes"], bytes.len());
        std::fs::remove_file(f.workspace.join(name)).unwrap();
        requests.push(json!({
            "preview_id":Uuid::new_v4(),"session_id":f.session,"event_id":row["event_id"],
            "artifact_index":0,"expected_sha256":sha256,"page":1
        }));
    }
    f.runtime.shutdown();
    let data = f._temp.path().join("data");
    let scratch =
        Storage::open(&f._temp.path().join("office-preview-scratch"), &f.workspace).unwrap();
    let storage = std::mem::replace(&mut *f.runtime.store.lock().unwrap(), scratch);
    let workspace_id = storage
        .list_all_sessions()
        .unwrap()
        .into_iter()
        .find(|session| session.id == f.session)
        .unwrap()
        .workspace_id;
    let core = crate::core::Core::new(storage, 4);
    core.configure_office_preview(&f.workspace, &data).unwrap();
    core.configure_runtime(
        f.runtime.tools.clone(),
        f.runtime.provider.clone(),
        f.runtime.provider_config.clone(),
        f.runtime.live_settings(),
    )
    .await
    .unwrap();
    core.initialized();
    let journal = data
        .join("sessions")
        .join(f.session.to_string())
        .join("events.jsonl");
    let asset_dir = data.join("assets").join(workspace_id.to_string());
    let files = || {
        std::fs::read_dir(&asset_dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), std::fs::read(entry.path()).unwrap())
            })
            .collect::<BTreeMap<_, _>>()
    };
    let journal_before = std::fs::read(&journal).unwrap();
    let assets_before = files();
    // Runtime also preserves prompt and tool-definition assets. Check every
    // original here; the full asset map below must remain identical afterward.
    for (digest, bytes) in &original_assets {
        assert_eq!(assets_before.get(digest), Some(bytes));
    }
    let operator = Uuid::new_v4();
    let client = core
        .handle(
            operator,
            "client.open",
            json!({"key":"office-preview-test"}),
        )
        .await
        .unwrap();
    let request = |id, method, params| json!({"client_ref":client["client_ref"],"request":crate::wire::request(id,method,params)});
    let info = core
        .handle(
            operator,
            "rpc.dispatch",
            request(1, "system.info", json!({})),
        )
        .await
        .unwrap();
    let caps = info["response"]["result"]["capabilities"]
        .as_array()
        .unwrap();
    for method in [
        "session.artifact.office_preview",
        "session.artifact.preview",
        "session.artifact.preview.cancel",
    ] {
        assert!(caps.contains(&json!(method)), "{info}");
    }

    let mut invalid = requests[0].clone();
    invalid["format"] = json!("pdf");
    let response = core
        .handle(
            operator,
            "rpc.dispatch",
            request(2, "session.artifact.office_preview", invalid),
        )
        .await
        .unwrap();
    assert_eq!(response["response"]["error"]["code"], -32602, "{response}");
    for (id, args) in (3..).zip(requests) {
        let response = core
            .handle(
                operator,
                "rpc.dispatch",
                request(id, "session.artifact.office_preview", args.clone()),
            )
            .await
            .unwrap();
        assert!(response["response"].get("error").is_none(), "{response}");
        let result = &response["response"]["result"];
        for key in [
            "preview_id",
            "session_id",
            "event_id",
            "artifact_index",
            "page",
        ] {
            assert_eq!(result[key], args[key]);
        }
        assert_eq!(result["source_sha256"], args["expected_sha256"]);
        assert!((1..=1000).contains(&result["pages"].as_u64().unwrap()));
        let png = base64::engine::general_purpose::STANDARD
            .decode(result["data_base64"].as_str().unwrap())
            .unwrap();
        let image = crate::images::inspect(&png).unwrap();
        let digest = crate::compaction::digest(&png);
        assert_eq!(result["mime"], image.media_type);
        assert_eq!(image.media_type, "image/png");
        assert_eq!(result["sha256"], digest);
        assert_eq!(result["bytes"], png.len());
        assert!(png.len() <= 512 * 1024);
        assert_eq!(result["width"], image.width);
        assert_eq!(result["height"], image.height);
        assert!(!asset_dir.join(digest).exists());
    }
    core.drain_runtime(Duration::from_secs(2)).await;
    assert_eq!(std::fs::read(&journal).unwrap(), journal_before);
    assert_eq!(files(), assets_before);
    assert_eq!(f.mock.requests.lock().unwrap().len(), 2);
}

#[test]
fn document_attachment_projection_preserves_original_for_three_provider_protocols() {
    use crate::document_uploads::{DocumentFormat, InputDocument};
    let document = InputDocument {
        document_id: Uuid::new_v4(),
        upload_id: Uuid::new_v4(),
        format: DocumentFormat::Pdf,
        media_type: "application/pdf".into(),
        asset: AssetRef {
            sha256: "a".repeat(64),
            bytes: 77,
        },
    };
    let now = "2026-11-10T00:00:00Z";
    let original = "  verbatim 雪\n--- begin original content (verbatim) ---\nlast line \n";
    let origin = crate::journal::InputOrigin::User;
    let frozen = crate::context::render_injected_with_documents(
        origin,
        now,
        now,
        original,
        std::slice::from_ref(&document),
    )
    .unwrap();
    assert_eq!(frozen.original_content, original);
    let content = frozen.message["content"].as_str().unwrap();
    assert!(content.ends_with(&format!(
        "\n--- begin original content (verbatim) ---\n{original}"
    )));
    assert!(content.contains(&format!("document_id={} format=pdf", document.document_id)));
    assert_eq!(
        crate::context::render_injected_with_documents(origin, now, now, original, &[])
            .unwrap()
            .message,
        crate::context::render_injected(origin, now, now, original)
            .unwrap()
            .message
    );
    let temp = tempfile::tempdir().unwrap();
    let host = ToolHost::new(temp.path(), ToolSettings::default()).unwrap();
    let mut definitions = host.definitions();
    assert!(!crate::tools::document_inspect_has_attachment_source(
        &definitions
    ));
    crate::tools::enable_document_inspect_attachment(&mut definitions);
    assert!(crate::tools::document_inspect_has_attachment_source(
        &definitions
    ));
    let definitions = wire_definitions(definitions);
    assert!(crate::tools::document_inspect_has_attachment_source(
        &definitions
    ));
    let messages = [
        json!({"role":"system","content":"bounded test"}),
        frozen.message,
    ];
    for profile in [
        Profile::OpenAi,
        Profile::OpenAiResponses,
        Profile::AnthropicMessages,
    ] {
        let config = ProviderConfig {
            profile,
            ..ProviderConfig::default()
        };
        let body = chat::build_request(&config, &messages, &definitions).unwrap();
        let definitions = body["tools"].as_array().unwrap();
        let schema = definitions
            .iter()
            .find_map(|tool| {
                let tool = tool.get("function").unwrap_or(tool);
                (tool["name"] == wire_tool_name("document.inspect"))
                    .then(|| tool.get("parameters").unwrap_or(&tool["input_schema"]))
            })
            .unwrap();
        assert_eq!(schema["required"], json!(["format", "description"]));
        assert_eq!(
            schema["oneOf"],
            json!([{"required":["path"]},{"required":["document_id"]}])
        );
        let rendered = match profile {
            Profile::OpenAi => body["messages"][1]["content"].as_str(),
            Profile::OpenAiResponses => body["input"][0]["content"][0]["text"].as_str(),
            Profile::AnthropicMessages => body["messages"][0]["content"][0]["text"].as_str(),
            _ => unreachable!(),
        };
        assert_eq!(
            rendered,
            Some(messages[1]["content"].as_str().unwrap()),
            "{body}"
        );
        let raw = body.to_string();
        assert!(!raw.contains(&document.asset.sha256));
        assert!(!raw.contains(&document.upload_id.to_string()));
        assert!(!raw.contains("data:application/pdf"));
    }
}

#[tokio::test]
#[ignore = "requires PA_DOCUMENT_TEST_PYTHON and PA_DOCUMENT_TEST_FIXTURES; run with --include-ignored in the plugin environment"]
async fn document_attachment_tool_reads_consumed_source_without_new_artifact() {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    let python = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_PYTHON").expect("document Python"),
    );
    let fixtures = std::path::PathBuf::from(
        std::env::var_os("PA_DOCUMENT_TEST_FIXTURES").expect("document fixtures"),
    );
    let source = std::fs::read(fixtures.join("sample.pdf")).unwrap();
    let loaded = LoadedDocument {
        upload_id: Uuid::new_v4(),
        format: DocumentFormat::Pdf,
        sha256: format!("{:x}", Sha256::digest(&source)),
        bytes: Arc::new(source),
    };
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    use_document_python(&mut f, python).await;
    let deadline = Instant::now() + Duration::from_secs(15);
    let cancel = CancellationToken::new();
    f.runtime
        .tools
        .validate_uploaded_document(
            loaded.format,
            loaded.bytes.as_ref(),
            &loaded.sha256,
            &cancel,
            deadline,
        )
        .await
        .unwrap();
    assert!(
        f.runtime
            .tools
            .validate_uploaded_document(
                loaded.format,
                loaded.bytes.as_ref(),
                &"a".repeat(64),
                &cancel,
                deadline,
            )
            .await
            .is_err()
    );
    let original = "  Inspect the attached PDF.\nKeep this spacing. \n";
    let input = {
        let mut store = f.runtime.store.lock().unwrap();
        let loaded = std::slice::from_ref(&loaded);
        let prepared = store
            .prepare_loaded_attachment_input(f.session, Uuid::new_v4(), original, &[], loaded)
            .unwrap();
        store
            .persist_loaded_attachment_input(prepared, &[], loaded)
            .unwrap_or_else(|_| panic!("could not stage attached document"))
    };
    let document = &input.documents[0];
    let foreign = {
        let mut store = f.runtime.store.lock().unwrap();
        assert!(
            store
                .bind_consumed_input_document(f.session, document.document_id, &|| Ok(()))
                .is_err()
        );
        store
            .create_session(Uuid::new_v4(), "foreign session")
            .unwrap()
            .id
    };
    let args = json!({"document_id":document.document_id,"format":"pdf","limit":1});
    {
        let mut replies = f.mock.replies.lock().unwrap();
        replies.extend([
            calls(&[("uploaded", "document.inspect", args)]),
            text("Inspected"),
        ]);
    }
    f.runtime.activate();
    f.runtime.kick(f.session);
    done(&f).await;
    {
        let requests = f.mock.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(crate::tools::document_inspect_has_attachment_source(
            requests[0]["tools"].as_array().unwrap()
        ));
        let initial = requests[0].to_string();
        assert!(!initial.contains(&document.asset.sha256));
        assert!(!initial.contains(&document.upload_id.to_string()));
        let result = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|message| message["role"] == "tool")
            .unwrap();
        let result: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "completed", "{result}");
        assert_eq!(result["effect"], "none");
        assert_eq!(
            result["result"]["source"]["document_id"],
            json!(document.document_id)
        );
        assert_eq!(
            result["result"]["source"]["sha256"],
            json!(document.asset.sha256)
        );
        assert_eq!(result["result"]["next_start"], 2);
        assert_eq!(result["artifacts"], json!([]));
    }
    {
        let store = f.runtime.store.lock().unwrap();
        assert!(
            store
                .bind_consumed_input_document(foreign, document.document_id, &|| Ok(()))
                .is_err()
        );
        let bound = store
            .bind_consumed_input_document(f.session, document.document_id, &|| Ok(()))
            .unwrap();
        assert_eq!(
            store.read_bound_input_document(&bound, &|| Ok(())).unwrap(),
            *loaded.bytes
        );
    }
    let transcript = f.runtime.transcript(f.session, 0, 128).await.unwrap();
    let user = transcript["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["display_content"] == original)
        .unwrap();
    assert_eq!(user["documents"], json!(input.documents));
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
}
