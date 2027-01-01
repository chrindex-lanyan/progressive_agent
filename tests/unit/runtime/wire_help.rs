use super::*;

fn result_for(
    history: &[JournalEvent],
    assets: &std::collections::BTreeMap<String, Vec<u8>>,
    provider_id: &str,
) -> Value {
    let event = history
        .iter()
        .find(|event| {
            event.kind == "tool.result" && event.payload["provider_tool_id"] == provider_id
        })
        .expect("missing test tool result");
    let message = event_message(event, assets);
    serde_json::from_str(message["content"].as_str().unwrap()).unwrap()
}

fn definition<'a>(tools: &'a Value, name: &str) -> &'a Value {
    tools
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == name)
        .expect("missing expected tool definition")
}

#[tokio::test]
async fn disconnected_read_only_ssh_help_omits_unavailable_file_tools() {
    let mut f = fixture(vec![], RuntimeSettings::default()).await;
    let (backend, opening) = crate::workspace_backend::tests::pending_ssh_fixture(&f._temp);
    backend.apply_ssh_open_outcome(None);
    drop(opening);
    Arc::get_mut(&mut f.runtime).unwrap().backend = backend;
    let (_, step) = admission_owner(&f).await;
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .team_read_only = true;
    let prefix = f.runtime.main_prefix(f.session, &step).await.unwrap();
    let tools = Value::Array(prefix.tools);
    let names = &definition(&tools, "help")["function"]["parameters"]["properties"]["names"];
    let keys = names["items"]["enum"].as_array().unwrap();
    assert_eq!(keys.len(), tools.as_array().unwrap().len());
    assert_eq!(names["maxItems"], keys.len());
    assert!(!keys.contains(&json!("file_read")));
    for key in keys {
        definition(&tools, key.as_str().unwrap());
    }
}

#[tokio::test]
async fn snapshot_help_lists_actual_tools_and_resolves_named_team_schema() {
    let f = fixture(
        vec![
            calls(&[
                ("index", "help", json!({})),
                ("file", "help", json!({"names":["file_read"]})),
                (
                    "team",
                    "help",
                    json!({"names":["team_spawn", "team.spawn", "file_read"]}),
                ),
                (
                    "unknown",
                    "help",
                    json!({"names":["team_spawn", "unknown_name"]}),
                ),
            ]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let enabled = f
        .runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    assert_eq!(enabled["changed"], true);
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let assets = journal_asset_map(&f).await;
    let index = result_for(&history, &assets, "index");
    let file = result_for(&history, &assets, "file");
    let team = result_for(&history, &assets, "team");
    let unknown = result_for(&history, &assets, "unknown");
    let requests = f.mock.requests.lock().unwrap();
    let frozen = &requests[0]["tools"];
    assert!(
        !requests[0]["messages"]
            .to_string()
            .contains("workspace_note_at_start")
    );
    assert!(
        definition(frozen, "file_write")["function"]["description"]
            .as_str()
            .unwrap()
            .contains("@workspace.md: shared notes (4 KiB), update only on explicit user request")
    );
    let visible = &index["result"]["tools"];
    let index_names = |tools: &Value| -> Vec<Value> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].clone())
            .collect()
    };
    let full_names = |tools: &Value| -> Vec<Value> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["function"]["name"].clone())
            .collect()
    };

    assert_eq!(index["status"], "completed");
    assert_eq!(index["result"]["index"], true);
    assert_eq!(index_names(visible), full_names(frozen));
    let names = &definition(frozen, "help")["function"]["parameters"]["properties"]["names"];
    assert_eq!(names["items"]["enum"], json!(full_names(frozen)));
    assert_eq!(names["maxItems"], frozen.as_array().unwrap().len());
    let offered = frozen.as_array().unwrap();
    let mapping = RuntimeService::tool_name_mapping(offered);
    for card in visible.as_array().unwrap() {
        assert!(card.get("function").is_none(), "index must stay a summary");
        let name = card["name"].as_str().unwrap();
        let params = &definition(frozen, name)["function"]["parameters"];
        assert_eq!(wire_tool_name(core_tool_name(name)), name);
        assert_eq!(
            card["required"],
            params.get("required").cloned().unwrap_or(json!([])),
            "{name}"
        );
        for key in card["required"].as_array().unwrap() {
            assert!(
                params["properties"].get(key.as_str().unwrap()).is_some(),
                "{name}: {key}"
            );
        }
        let help = plan_tools::select_frozen_help(
            offered.clone(),
            &mapping,
            &json!({"names":[name]}),
            &[],
        )
        .unwrap();
        let selected = &help.outcome.result["tools"];
        assert_eq!(
            definition(selected, name)["function"]["parameters"],
            *params,
            "{name}"
        );
        assert!(card["description"].as_str().is_some());
        assert!(card["required"].is_array());
    }
    let file_schema = definition(&file["result"]["tools"], "file_read");
    assert_eq!(file["result"]["tools"], json!([file_schema]));
    assert!(
        file_schema["function"]["description"]
            .as_str()
            .unwrap()
            .contains("offset=next_offset")
    );
    assert_eq!(team["status"], "completed");
    assert_eq!(team["effect"], "none");
    assert_eq!(
        team["result"]["tools"],
        json!([definition(frozen, "team_spawn"), file_schema])
    );
    assert_eq!(unknown["status"], "failed");
    assert_eq!(unknown["result"]["code"], "unknown_tool");
    assert_eq!(unknown["result"]["format_error"], true);
    assert!(
        unknown["result"]["hint"]
            .as_str()
            .unwrap()
            .contains("Omit names")
    );
}

#[tokio::test]
async fn snapshot_help_keeps_owning_tools_while_awaiting_manual_approval() {
    let f = fixture(
        vec![
            calls(&[("before-off", "help", json!({}))]),
            calls(&[("after-off", "help", json!({"names":["team_spawn"]}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    f.runtime
        .set_session_team_mode(f.session, true)
        .await
        .unwrap();
    f.runtime
        .lock()
        .sessions
        .get_mut(&f.session)
        .unwrap()
        .force_manual = true;
    submit(&f).await;
    let approval = waiting(&f, None).await;
    assert!(
        !events(&f)
            .await
            .iter()
            .any(|event| event.kind == "tool.result")
    );
    let disabled = f
        .runtime
        .set_session_team_mode(f.session, false)
        .await
        .unwrap();
    assert_eq!(disabled["changed"], true);
    assert_eq!(disabled["notice_queued"], false);
    f.runtime
        .approve(f.session, approval, true, "help only".into())
        .await
        .unwrap();
    done(&f).await;

    let history = events(&f).await;
    let assets = journal_asset_map(&f).await;
    let before = result_for(&history, &assets, "before-off");
    let after = result_for(&history, &assets, "after-off");
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(before["status"], "completed");
    assert_eq!(before["result"]["index"], true);
    assert!(
        before["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|card| card["name"] == "team_spawn")
    );
    assert!(
        before["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|card| card.get("function").is_none())
    );
    assert!(
        requests[1]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|tool| tool["function"]["name"] != "team_spawn")
    );
    assert_eq!(after["status"], "failed");
    assert_eq!(after["result"]["code"], "unknown_tool");
    assert!(f.runtime.lock().sessions[&f.session].force_manual);
}

#[tokio::test]
async fn snapshot_help_preserves_legacy_schemas_and_replay() {
    let f = fixture(
        vec![
            calls(&[(
                "legacy-help",
                "help",
                json!({"names":["help", "file_read", "command_execute"]}),
            )]),
            calls(&[("legacy-read", "file.read", json!({"path":"helper.txt"}))]),
            text("done"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let _legacy = turn::legacy_prefix_fixture::Guard::enter(f.session);
    std::fs::write(f.workspace.join("helper.txt"), "read from legacy file").unwrap();
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let assets = journal_asset_map(&f).await;
    let help = result_for(&history, &assets, "legacy-help");
    let read = result_for(&history, &assets, "legacy-read");
    assert_eq!(help["status"], "completed");
    assert_eq!(read["status"], "completed");
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    for name in ["help", "file_read", "command_execute"] {
        let actual = &definition(&help["result"]["tools"], name)["function"]["parameters"];
        let frozen = &definition(&requests[0]["tools"], name)["function"]["parameters"];
        assert_eq!(actual, frozen, "{name}");
        assert_eq!(
            actual["properties"].get("description").is_some(),
            name == "command_execute"
        );
    }
}
