//! Runtime Skills vertical: audit-only selection, frozen step views, body-first
//! resource gating, snapshot replay, and snapshot tamper rejection.
//!
//! This module deliberately owns only Runtime-facing assertions. It reuses the
//! parent runtime test fixture and its loopback Provider; it does not test the
//! independent loader again or shell-command parsing.

use super::*;
use crate::bundle::{ExportOptions, build_export, verify_bundle};
use crate::journal::{AssetRef, JournalEvent};
use crate::skills::MANIFEST_PATH;
use crate::wire::{CONFLICT, RpcError};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const BODY_V1: &str = "BODY_SENTINEL_V1: frozen body of the first step.\n";
const BODY_V2: &str = "BODY_SENTINEL_V2: updated body for the next step.\n";
const RESOURCE_V1: &str = "RESOURCE_SENTINEL_V1: first resource bytes.\n";
const RESOURCE_V2: &str = "RESOURCE_SENTINEL_V2: updated resource bytes.\n";

type Reply = (u16, Value);

fn skill_manifest(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: \"{description}\"\n---\n{body}")
}

fn add_skill(root: &Path, name: &str, description: &str, body: &str, resource: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(MANIFEST_PATH),
        skill_manifest(name, description, body),
    )
    .unwrap();
    std::fs::write(dir.join("notes.txt"), resource).unwrap();
    dir
}

fn project_skills(f: &Fixture) -> PathBuf {
    f.workspace.join(".agents").join("skills")
}

fn skill_settings(extra: Option<&Path>, disabled: &[&str]) -> RuntimeSettings {
    let mut settings = RuntimeSettings::default();
    if let Some(path) = extra {
        settings
            .skills
            .extra_dirs
            .insert("tools".to_owned(), path.to_path_buf());
    }
    for id in disabled {
        settings.skills.disabled.insert((*id).to_owned());
    }
    settings
}

fn reply_calls(calls: &[(&str, &str, Value)]) -> Reply {
    let calls = calls
        .iter()
        .map(|(id, wire, arguments)| {
            json!({"id":id,"type":"function","function":{
                "name":wire,"arguments":arguments.to_string()
            }})
        })
        .collect::<Vec<_>>();
    (
        200,
        json!({"role":"assistant","content":null,"tool_calls":calls}),
    )
}

fn skill_calls(calls: &[(&str, Value)]) -> Reply {
    let specs = calls
        .iter()
        .map(|(id, arguments)| (*id, "skill_read", arguments.clone()))
        .collect::<Vec<_>>();
    reply_calls(&specs)
}

fn system_text(request: &Value) -> String {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .and_then(|message| message["content"].as_str())
        .unwrap()
        .to_owned()
}

fn main_snapshots(history: &[JournalEvent]) -> Vec<&JournalEvent> {
    history
        .iter()
        .filter(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .collect()
}

fn selection_events(history: &[JournalEvent]) -> Vec<&JournalEvent> {
    history
        .iter()
        .filter(|event| event.kind == "skill.selection")
        .collect()
}

fn result_for<'a>(history: &'a [JournalEvent], call_id: &str) -> &'a JournalEvent {
    history
        .iter()
        .find(|event| {
            event.kind == "tool.result"
                && (event.payload["provider_tool_id"].as_str() == Some(call_id)
                    || event.payload["call_id"].as_str() == Some(call_id))
        })
        .unwrap_or_else(|| panic!("missing tool result for {call_id}"))
}

fn asset_bytes(f: &Fixture, reference: &Value) -> Vec<u8> {
    let reference: AssetRef = serde_json::from_value(reference.clone()).unwrap();
    f.runtime
        .store
        .lock()
        .unwrap()
        .read_asset(&reference)
        .unwrap()
}

fn message_value(f: &Fixture, event: &JournalEvent) -> Value {
    if let Some(message) = event.payload.get("message") {
        return message.clone();
    }
    let reference: AssetRef =
        serde_json::from_value(event.payload["message_asset"].clone()).unwrap();
    serde_json::from_slice(&asset_bytes(f, &serde_json::to_value(reference).unwrap())).unwrap()
}

fn tool_content(f: &Fixture, event: &JournalEvent) -> Value {
    let message = message_value(f, event);
    let content = message["content"].as_str().unwrap();
    serde_json::from_str(content).unwrap()
}

fn skill_content(f: &Fixture, event: &JournalEvent) -> Value {
    let content = tool_content(f, event);
    content["result"].clone()
}

async fn wait_for_requests(f: &Fixture, count: usize) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if f.mock.requests.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("mock did not receive {count} requests"));
}

fn assert_no_command_or_approval(history: &[JournalEvent]) {
    assert!(
        history.iter().all(|event| {
            !matches!(
                event.kind.as_str(),
                "approval.requested" | "approval.decided"
            )
        }),
        "skill discovery/selection/read must not request approval"
    );
    for event in history.iter().filter(|event| event.kind == "tool.intent") {
        assert_ne!(
            event.payload["plan"]["name"], "command.execute",
            "skill path must not execute a command"
        );
    }
    for event in history.iter().filter(|event| event.kind == "tool.result") {
        assert_eq!(
            event.payload["effect"], "none",
            "skill and ordinary file reads have no side effect"
        );
    }
}

#[tokio::test]
async fn selection_persists_clears_and_reports_ambiguous_and_disabled() {
    let extra = tempfile::tempdir().unwrap();
    let extra_root = extra.path().join("skills");
    add_skill(
        &extra_root,
        "same",
        "Extra shared name",
        "EXTRA BODY must never enter the index.\n",
        "extra resource\n",
    );
    let settings = skill_settings(Some(&extra_root), &["project:disabled"]);
    let f = fixture(vec![text("selection complete")], settings).await;
    let project = project_skills(&f);
    add_skill(
        &project,
        "same",
        "Project shared name",
        "PROJECT BODY must never enter the index.\n",
        "project resource\n",
    );
    add_skill(
        &project,
        "disabled",
        "Disabled project skill",
        "DISABLED BODY must stay out of the catalog.\n",
        "disabled resource\n",
    );

    f.runtime.activate();
    let before = f.runtime.skill_catalog(f.session).await.unwrap();
    assert_eq!(before["selected_id"], Value::Null);
    assert_eq!(before["catalog"]["entries"].as_array().unwrap().len(), 2);
    assert_eq!(before["catalog"]["disabled"], json!(["project:disabled"]));

    let selected = f
        .runtime
        .select_skill(f.session, Some("project:same".into()))
        .await
        .unwrap();
    assert_eq!(selected["selection_only"], true);
    assert_eq!(selected["effect"], "none");
    assert_eq!(selected["selected_id"], "project:same");
    assert_eq!(selected["applies"], "next_step");
    let catalog = f.runtime.skill_catalog(f.session).await.unwrap();
    assert_eq!(catalog["selected_id"], "project:same");
    assert_eq!(catalog["applies"], "next_step");

    let ambiguous = f
        .runtime
        .select_skill(f.session, Some("same".into()))
        .await
        .unwrap_err();
    assert_eq!(ambiguous.code, CONFLICT);
    assert_eq!(
        ambiguous.data.as_ref().unwrap()["code"],
        "ambiguous",
        "a bare duplicate is not a selection"
    );
    let candidates = ambiguous.data.as_ref().unwrap()["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| candidate.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(candidates.contains(&"extra.tools:same"));
    assert!(candidates.contains(&"project:same"));

    let disabled = f
        .runtime
        .select_skill(f.session, Some("project:disabled".into()))
        .await
        .unwrap_err();
    assert_eq!(disabled.code, CONFLICT);
    assert_eq!(disabled.data.as_ref().unwrap()["code"], "disabled");

    let cleared = f.runtime.select_skill(f.session, None).await.unwrap();
    assert_eq!(cleared["selected_id"], Value::Null);
    assert_eq!(
        f.runtime.skill_catalog(f.session).await.unwrap()["selected_id"],
        Value::Null
    );

    let selected_again = f
        .runtime
        .select_skill(f.session, Some("project:same".into()))
        .await
        .unwrap();
    assert_eq!(selected_again["selected_id"], "project:same");
    let selected_event_id = selected_again["selection_event_id"]
        .as_str()
        .unwrap()
        .to_owned();

    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let selections = selection_events(&history);
    assert_eq!(selections.len(), 3);
    assert_eq!(selections[0].payload["skill_id"], "project:same");
    assert_eq!(selections[1].payload["skill_id"], Value::Null);
    assert_eq!(selections[2].payload["skill_id"], "project:same");
    assert_eq!(
        crate::journal::event_impact("skill.selection"),
        Some("audit_only")
    );
    assert!(!crate::projection::is_history(selections[2]));

    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 1);
    let snapshot = snapshots[0];
    assert_eq!(
        snapshot.payload["skills"]["selection_event_id"],
        selected_event_id
    );
    let context_ids = snapshot.payload["context_event_ids"].as_array().unwrap();
    assert!(
        !context_ids
            .iter()
            .any(|event_id| event_id.as_str() == Some(selected_event_id.as_str()))
    );

    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["skills"]["available"], true);
    assert_eq!(
        state["skills"]["catalog"]["selection"]["id"],
        "project:same"
    );
    assert_eq!(state["skills"]["catalog"]["selection"]["name"], "same");

    let request = &f.mock.requests.lock().unwrap()[0];
    let system = system_text(request);
    assert!(system.contains("project:same"));
    assert!(system.contains("PROJECT BODY"));
    assert!(!system.contains("EXTRA BODY"));
    assert_no_command_or_approval(&history);
}

#[tokio::test]
async fn clearing_a_skill_during_request_build_keeps_the_only_snapshot_replayable() {
    let f = fixture(vec![text("selection changed")], RuntimeSettings::default()).await;
    add_skill(
        &project_skills(&f),
        "demo",
        "Project skill",
        BODY_V1,
        RESOURCE_V1,
    );
    f.runtime.activate();
    f.runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();

    // The normal command must be able to commit while this step is preparing
    // its input. There is no model request or snapshot yet.
    let gate = Arc::new(InputBatchGate {
        entered: Notify::new(),
        release: Notify::new(),
    });
    *f.runtime.input_batch_gate.lock().unwrap() = Some(gate.clone());
    submit(&f).await;
    tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
        .await
        .unwrap();
    let cleared = f.runtime.select_skill(f.session, None).await.unwrap();
    *f.runtime.input_batch_gate.lock().unwrap() = None;
    gate.release.notify_one();
    done(&f).await;

    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 1);
    assert_eq!(
        snapshots[0].payload["skills"]["selection_event_id"],
        cleared["selection_event_id"]
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.kind == "user.message")
            .count(),
        1
    );
    let state = f.runtime.state(f.session).await.unwrap();
    assert!(state["skills"]["catalog"]["selection"].is_null());
    assert_eq!(
        f.runtime.replay(f.session).await.unwrap()["replayable"],
        true
    );
    let requests = f.mock.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!system_text(&requests[0]).contains(BODY_V1));
}

#[tokio::test]
async fn main_snapshot_append_rejects_a_superseded_skill_selection_before_write() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.activate();
    let selected = f.runtime.select_skill(f.session, None).await.unwrap();
    let previous = serde_json::from_value(selected["selection_event_id"].clone()).unwrap();
    f.runtime.select_skill(f.session, None).await.unwrap();

    // Mimic a selection committed after all earlier reads but before the
    // snapshot append. Even selecting the same value has a new audit identity.
    let error = f
        .runtime
        .append_main_snapshot(f.session, json!({"purpose":"main"}), Some(previous))
        .await
        .unwrap_err();
    assert_eq!(error.code, CONFLICT);
    assert_eq!(error.data.unwrap()["reason"], "skill_selection_changed");
    let history = events(&f).await;
    assert_eq!(selection_events(&history).len(), 2);
    assert!(main_snapshots(&history).is_empty());
    assert!(!f.runtime.is_poisoned());
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn skill_precheck_conflicts_do_not_consume_a_queued_manual_compaction() {
    let f = fixture(
        vec![],
        RuntimeSettings {
            compaction: crate::compaction::CompactionSettings {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        },
    )
    .await;
    let (run, mut step) = admission_owner(&f).await;
    assert_eq!(
        f.runtime.request_compact(f.session).await.unwrap()["already_queued"],
        false
    );
    for _ in 0..2 {
        f.runtime.select_skill(f.session, None).await.unwrap();
        let mut manual_started = false;
        let Err(error) = f
            .runtime
            .prepare_main_request(f.session, run, &step, &[], &mut manual_started)
            .await
        else {
            panic!("request planning should reject a superseded selection");
        };
        assert!(skills::selection_changed(&error));
        assert!(!manual_started);
        let history = f.runtime.history(f.session).await.unwrap();
        step.skills = skills::load_for_step(&f.runtime, history, step.settings.skills.clone())
            .await
            .unwrap();
    }
    assert_eq!(
        f.runtime.request_compact(f.session).await.unwrap()["already_queued"],
        true
    );
    assert!(main_snapshots(&events(&f).await).is_empty());
    assert!(f.mock.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn short_index_freezes_body_and_gates_resources_without_execution() {
    let extra = tempfile::tempdir().unwrap();
    let extra_root = extra.path().join("skills");
    let outside = add_skill(
        &extra_root,
        "outside",
        "Outside root skill",
        "OUTSIDE BODY must never be indexed.\n",
        "OUTSIDE RESOURCE must be reachable only by skill.read.\n",
    );
    let outside_file = outside.join("notes.txt");
    let settings = skill_settings(Some(&extra_root), &[]);
    let f = fixture(
        vec![
            skill_calls(&[(
                "res-before",
                json!({"id":"project:demo","path":"notes.txt"}),
            )]),
            reply_calls(&[
                ("body-v1", "skill_read", json!({"id":"project:demo"})),
                (
                    "outside",
                    "file_read",
                    json!({"path":outside_file.to_string_lossy()}),
                ),
            ]),
            skill_calls(&[("res-v1", json!({"id":"project:demo","path":"notes.txt"}))]),
            skill_calls(&[("body-v2", json!({"id":"project:demo"}))]),
            skill_calls(&[("res-v2", json!({"id":"project:demo","path":"notes.txt"}))]),
            text("skills vertical complete"),
        ],
        settings,
    )
    .await;
    let project = project_skills(&f);
    add_skill(&project, "demo", "Project demo skill", BODY_V1, RESOURCE_V1);

    f.runtime.activate();
    *f.mock.delay.lock().unwrap() = Some(Duration::from_millis(250));
    submit(&f).await;
    wait_for_requests(&f, 2).await;
    // The first request and its response froze step one. The second request
    // started before the body tool call executes, so this write must not change
    // the body observed by that same step.
    add_skill(
        &project,
        "demo",
        "Project demo skill updated",
        BODY_V2,
        RESOURCE_V2,
    );
    *f.mock.delay.lock().unwrap() = None;
    done(&f).await;

    let history = events(&f).await;
    let first_system = {
        let requests = f.mock.requests.lock().unwrap();
        assert!(requests.len() >= 2);
        system_text(&requests[0])
    };
    assert!(first_system.contains("project:demo"));
    assert!(first_system.contains("Project demo skill"));
    assert!(!first_system.contains(BODY_V1));
    assert!(!first_system.contains(BODY_V2));
    assert!(!first_system.contains(RESOURCE_V1));
    assert!(!first_system.contains(RESOURCE_V2));

    let before = result_for(&history, "res-before");
    assert_eq!(before.payload["status"], "denied");
    assert_eq!(
        tool_content(&f, before)["result"]["code"],
        "skill_body_required"
    );

    let body = result_for(&history, "body-v1");
    assert_eq!(body.payload["status"], "completed");
    let body_content = skill_content(&f, body);
    assert_eq!(body_content["id"], "project:demo");
    assert_eq!(body_content["path"], MANIFEST_PATH);
    let body_text = body_content["content"].as_str().unwrap();
    assert!(body_text.contains(BODY_V1));
    assert!(!body_text.contains(BODY_V2));

    let outside_read = result_for(&history, "outside");
    assert_ne!(outside_read.payload["status"], "completed");
    assert!(
        !tool_content(&f, outside_read)
            .to_string()
            .contains("OUTSIDE RESOURCE"),
        "ordinary file.read must not expose an extra skill root"
    );

    let mismatch = result_for(&history, "res-v1");
    assert_eq!(mismatch.payload["status"], "denied");
    assert_eq!(
        tool_content(&f, mismatch)["result"]["code"],
        "skill_body_required"
    );

    let updated_body = result_for(&history, "body-v2");
    assert_eq!(updated_body.payload["status"], "completed");
    let updated = skill_content(&f, updated_body);
    let updated_text = updated["content"].as_str().unwrap();
    assert!(updated_text.contains(BODY_V2));
    assert!(!updated_text.contains(BODY_V1));

    let resource = result_for(&history, "res-v2");
    assert_eq!(resource.payload["status"], "completed");
    assert_eq!(skill_content(&f, resource)["content"], RESOURCE_V2);

    assert_no_command_or_approval(&history);
    assert!(
        history
            .iter()
            .filter(|event| event.kind == "tool.started")
            .count()
            >= 2,
        "body and resource reads should have exercised admitted tool calls"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn extra_skill_roots_do_not_authorize_ordinary_reads_through_symlinks() {
    use std::os::unix::fs::symlink;

    let extra = tempfile::tempdir().unwrap();
    let extra_root = extra.path().join("skills");
    let skill = add_skill(
        &extra_root,
        "outside",
        "Outside root skill",
        "SYMLINK BODY must never be an ordinary read.\n",
        "INSIDE RESOURCE must stay behind skill.read.\n",
    );
    let outside_secret = extra.path().join("outside-secret.txt");
    std::fs::write(&outside_secret, "OUTSIDE SECRET must not cross inward.\n").unwrap();
    let inside_to_outside = skill.join("inside-to-outside.txt");
    symlink(&outside_secret, &inside_to_outside).unwrap();
    let outside_to_inside = extra.path().join("outside-to-inside.txt");
    symlink(skill.join("notes.txt"), &outside_to_inside).unwrap();

    let settings = skill_settings(Some(&extra_root), &[]);
    let f = fixture(
        vec![
            reply_calls(&[
                (
                    "inside-link",
                    "file_read",
                    json!({"path": inside_to_outside.to_string_lossy()}),
                ),
                (
                    "outside-link",
                    "file_read",
                    json!({"path": outside_to_inside.to_string_lossy()}),
                ),
            ]),
            text("symlink boundary complete"),
        ],
        settings,
    )
    .await;
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    for (call, sentinel) in [
        ("inside-link", "OUTSIDE SECRET"),
        ("outside-link", "INSIDE RESOURCE"),
    ] {
        let result = result_for(&history, call);
        assert_ne!(result.payload["status"], "completed");
        let content = tool_content(&f, result);
        assert_eq!(content["result"]["code"], "sensitive_path_denied");
        assert!(
            !content.to_string().contains(sentinel),
            "ordinary file.read must not expose an extra skill root through a symlink"
        );
    }
}

#[tokio::test]
async fn snapshot_skills_freeze_replay_and_reject_tampering() {
    let f = fixture(
        vec![text("first frozen request"), text("second request")],
        RuntimeSettings::default(),
    )
    .await;
    let project = project_skills(&f);
    add_skill(&project, "demo", "Snapshot demo v1", BODY_V1, RESOURCE_V1);
    f.runtime.activate();
    f.runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;

    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 1);
    let snapshot = snapshots[0];
    let payload = snapshot.payload.clone();
    for field in ["skills_version", "skills_asset", "skills_sha256", "skills"] {
        assert!(
            payload.get(field).is_some(),
            "missing snapshot field {field}"
        );
    }
    assert_eq!(payload["skills_version"], 1);
    assert_eq!(payload["projection_version"], 2);
    assert_eq!(
        payload["skills"]["catalog"]["selection"]["id"],
        "project:demo"
    );
    let selection_event_id = payload["skills"]["selection_event_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        selection_events(&history)
            .iter()
            .any(|event| event.event_id.to_string() == selection_event_id)
    );
    let old_sha = payload["skills_sha256"].as_str().unwrap().to_owned();
    let old_asset_ref = payload["skills_asset"].clone();
    let old_rendered = String::from_utf8(asset_bytes(&f, &old_asset_ref)).unwrap();
    assert!(old_rendered.contains(BODY_V1));
    assert!(!old_rendered.contains(BODY_V2));

    let assets = journal_asset_map(&f).await;
    let before_change = replay_with_assets(f.session, &history, assets.clone()).unwrap();
    assert_eq!(before_change["replayable"], true);
    let old_body_sha = payload["skills"]["catalog"]["entries"][0]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();

    add_skill(&project, "demo", "Snapshot demo v2", BODY_V2, RESOURCE_V2);
    // The old snapshot must still replay from its assets after live files change.
    let after_change = replay_with_assets(f.session, &history, assets.clone()).unwrap();
    assert_eq!(after_change["replayable"], true);

    submit(&f).await;
    done(&f).await;
    let history_after = events(&f).await;
    let snapshots_after = main_snapshots(&history_after);
    assert_eq!(snapshots_after.len(), 2);
    let new_snapshot = snapshots_after[1];
    let new_sha = new_snapshot.payload["skills_sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(
        new_sha, old_sha,
        "a new step must freeze a new skills asset"
    );
    let new_rendered =
        String::from_utf8(asset_bytes(&f, &new_snapshot.payload["skills_asset"])).unwrap();
    assert!(new_rendered.contains(BODY_V2));
    assert!(!new_rendered.contains(BODY_V1));
    assert_eq!(
        String::from_utf8(asset_bytes(&f, &old_asset_ref)).unwrap(),
        old_rendered,
        "the old snapshot asset must remain byte-identical"
    );
    let new_body_sha = new_snapshot.payload["skills"]["catalog"]["entries"][0]["sha256"]
        .as_str()
        .unwrap();
    assert_ne!(new_body_sha, old_body_sha);

    // Tamper the four snapshot fields one at a time and verify the replay
    // validator rejects each incomplete or dishonest form.
    let system = String::from_utf8(asset_bytes(&f, &payload["system_asset"])).unwrap();
    let assets_for_read = assets.clone();
    let read = |reference: &AssetRef| -> Result<Vec<u8>, RpcError> {
        assets_for_read
            .get(&reference.sha256)
            .filter(|bytes| bytes.len() as u64 == reference.bytes)
            .cloned()
            .ok_or_else(|| RpcError::new(CONFLICT, "missing test asset"))
    };
    assert!(
        crate::projection::validate_skills(&read, &payload, &system, &history, snapshot).is_ok()
    );
    for field in ["skills_version", "skills_asset", "skills_sha256", "skills"] {
        let mut missing = payload.clone();
        missing.as_object_mut().unwrap().remove(field);
        assert!(
            crate::projection::validate_skills(&read, &missing, &system, &history, snapshot)
                .is_err(),
            "partial skills snapshot must reject missing {field}"
        );
    }

    let mut bad_hash = payload.clone();
    bad_hash["skills_sha256"] = json!("0".repeat(64));
    assert!(
        crate::projection::validate_skills(&read, &bad_hash, &system, &history, snapshot).is_err(),
        "skills asset digest must be verified"
    );

    let mut bad_offset = payload.clone();
    let offset = bad_offset["skills"]["system_offset"].as_u64().unwrap();
    bad_offset["skills"]["system_offset"] = json!(offset + 1);
    assert!(
        crate::projection::validate_skills(&read, &bad_offset, &system, &history, snapshot)
            .is_err(),
        "skills system offset must identify the rendered suffix"
    );

    let mut bad_selection_reference = payload.clone();
    bad_selection_reference["skills"]["selection_event_id"] = json!(Uuid::new_v4().to_string());
    assert!(
        crate::projection::validate_skills(
            &read,
            &bad_selection_reference,
            &system,
            &history,
            snapshot
        )
        .is_err(),
        "selection reference must resolve to an earlier audit event"
    );

    let mut bad_catalog_selection = payload.clone();
    bad_catalog_selection["skills"]["catalog"]["selection"]["id"] = json!("project:tampered");
    assert!(
        crate::projection::validate_skills(
            &read,
            &bad_catalog_selection,
            &system,
            &history,
            snapshot
        )
        .is_err(),
        "snapshot catalog and selection event must agree"
    );

    let mut legacy = payload.clone();
    for field in ["skills_version", "skills_asset", "skills_sha256", "skills"] {
        legacy.as_object_mut().unwrap().remove(field);
    }
    assert!(
        crate::projection::validate_skills(&read, &legacy, &system, &history, snapshot).is_ok(),
        "old snapshots without Skills fields remain valid"
    );

    // Also exercise the public replay entry point, not only the field validator:
    // a dishonest snapshot must make replay fail rather than fall back to live files.
    let mut tampered_history = history.clone();
    let snapshot_index = tampered_history
        .iter()
        .position(|event| event.event_id == snapshot.event_id)
        .unwrap();
    tampered_history[snapshot_index].payload["skills_sha256"] = json!("0".repeat(64));
    assert!(
        replay_with_assets(f.session, &tampered_history, assets.clone()).is_err(),
        "a tampered snapshot must be rejected by replay"
    );
}

#[tokio::test]
async fn old_snapshot_without_skills_fields_replays_like_before_skills() {
    let f = fixture(
        vec![text("legacy no-skills request")],
        RuntimeSettings::default(),
    )
    .await;
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshots = main_snapshots(&history);
    assert_eq!(snapshots.len(), 1);
    let snapshot = snapshots[0];
    for field in ["skills_version", "skills_asset", "skills_sha256", "skills"] {
        assert!(snapshot.payload.get(field).is_none());
    }
    let assets = journal_asset_map(&f).await;
    let replay = replay_with_assets(f.session, &history, assets.clone()).unwrap();
    assert_eq!(replay["replayable"], true);
    let assets_for_read = assets;
    let read = |reference: &AssetRef| -> Result<Vec<u8>, RpcError> {
        assets_for_read
            .get(&reference.sha256)
            .filter(|bytes| bytes.len() as u64 == reference.bytes)
            .cloned()
            .ok_or_else(|| RpcError::new(CONFLICT, "missing test asset"))
    };
    let system = String::from_utf8(asset_bytes(&f, &snapshot.payload["system_asset"])).unwrap();
    assert!(
        crate::projection::validate_skills(&read, &snapshot.payload, &system, &history, snapshot)
            .is_ok()
    );
    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["skills"]["available"], false);
    assert_eq!(state["skills"]["reason"], "not_recorded");
    assert_no_command_or_approval(&history);
}

fn bundle_hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn bundle_encode<T: serde::Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

fn bundle_decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> T {
    serde_json::from_slice(bytes).unwrap()
}

fn bundle_unzip(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut files = BTreeMap::new();
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).unwrap();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).unwrap();
        files.insert(entry.name().to_owned(), bytes);
    }
    files
}

fn bundle_events(files: &BTreeMap<String, Vec<u8>>) -> Vec<JournalEvent> {
    files["events.jsonl"]
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(bundle_decode)
        .collect()
}

fn bundle_canonical(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<_> = object.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), bundle_canonical(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.iter().map(bundle_canonical).collect()),
        _ => value.clone(),
    }
}

fn bundle_event_hash(event: &JournalEvent) -> String {
    let mut unsigned = event.clone();
    unsigned.checksum = None;
    bundle_hash(&bundle_encode(&bundle_canonical(
        &serde_json::to_value(unsigned).unwrap(),
    )))
}

fn bundle_remanifest(files: &mut BTreeMap<String, Vec<u8>>) {
    let mut manifest: Value = bundle_decode(&files["manifest.json"]);
    for entry in manifest["entries"].as_array_mut().unwrap() {
        let name = entry["name"].as_str().unwrap();
        let bytes = files.get(name).unwrap();
        entry["bytes"] = json!(bytes.len() as u64);
        entry["sha256"] = json!(bundle_hash(bytes));
    }
    files.insert("manifest.json".into(), bundle_encode(&manifest));
}

fn bundle_reseal(files: &mut BTreeMap<String, Vec<u8>>, events: &mut [JournalEvent]) {
    let mut bytes = Vec::new();
    for event in events {
        if event.schema_version == 2 {
            event.checksum = Some(bundle_event_hash(event));
        }
        bytes.extend(bundle_encode(event));
        bytes.push(b'\n');
    }
    files.insert("events.jsonl".into(), bytes);
    bundle_remanifest(files);
}

fn bundle_write_zip(files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o600);
    for (name, bytes) in files {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn mutate_skill_result(
    files: &mut BTreeMap<String, Vec<u8>>,
    provider_tool_id: &str,
    mutate: impl FnOnce(&mut Value),
) {
    let mut events = bundle_events(files);
    let event = events
        .iter_mut()
        .find(|event| {
            event.kind == "tool.result"
                && event.payload["provider_tool_id"].as_str() == Some(provider_tool_id)
        })
        .unwrap_or_else(|| panic!("missing tool result for {provider_tool_id}"));
    let content = event.payload["message"]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut envelope: Value = serde_json::from_str(&content).unwrap();
    mutate(&mut envelope["result"]);
    event.payload["message"]["content"] = json!(serde_json::to_string(&envelope).unwrap());
    bundle_reseal(files, &mut events);
}

#[tokio::test]
async fn latest_selection_reference_is_required_and_post_snapshot_selection_is_ignored() {
    let f = fixture(vec![text("latest selection")], RuntimeSettings::default()).await;
    let project = project_skills(&f);
    add_skill(&project, "demo", "Selection demo", BODY_V1, RESOURCE_V1);
    f.runtime.activate();
    let first = f
        .runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();
    let first_id = first["selection_event_id"].as_str().unwrap().to_owned();
    let second = f
        .runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();
    let second_id = second["selection_event_id"].as_str().unwrap().to_owned();
    assert_ne!(first_id, second_id);
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshot = main_snapshots(&history)[0].clone();
    assert_eq!(
        snapshot.payload["skills"]["selection_event_id"], second_id,
        "the snapshot must reference the latest selection before it"
    );
    let system = String::from_utf8(asset_bytes(&f, &snapshot.payload["system_asset"])).unwrap();
    let assets = journal_asset_map(&f).await;
    let read = |reference: &AssetRef| -> Result<Vec<u8>, RpcError> {
        assets
            .get(&reference.sha256)
            .filter(|bytes| bytes.len() as u64 == reference.bytes)
            .cloned()
            .ok_or_else(|| RpcError::new(CONFLICT, "missing test asset"))
    };
    assert!(
        crate::projection::validate_skills(&read, &snapshot.payload, &system, &history, &snapshot)
            .is_ok()
    );

    let mut older = snapshot.payload.clone();
    older["skills"]["selection_event_id"] = json!(first_id);
    assert!(
        crate::projection::validate_skills(&read, &older, &system, &history, &snapshot).is_err(),
        "an older selection event must not satisfy a snapshot made after a newer selection"
    );

    // A selection after the snapshot is future evidence and must not rewrite
    // the old snapshot's replay result.
    f.runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();
    let history_after = events(&f).await;
    let replay = replay_with_assets(f.session, &history_after, assets.clone()).unwrap();
    assert_eq!(replay["replayable"], true);
}

#[tokio::test]
async fn no_selection_reference_is_rejected_when_a_prior_selection_exists() {
    let f = fixture(
        vec![text("no selection snapshot")],
        RuntimeSettings::default(),
    )
    .await;
    let project = project_skills(&f);
    add_skill(&project, "demo", "Unselected demo", BODY_V1, RESOURCE_V1);
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshot = main_snapshots(&history)[0].clone();
    assert_eq!(
        snapshot.payload["skills"]["selection_event_id"],
        Value::Null
    );
    assert_eq!(
        snapshot.payload["skills"]["catalog"]["selection"],
        Value::Null
    );

    // Append a legal selection after the snapshot, then place it before that
    // snapshot synthetically. A null reference is only valid when there was no
    // prior selection event at all.
    f.runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();
    let history_after = events(&f).await;
    let mut selection = history_after
        .iter()
        .find(|event| event.kind == "skill.selection")
        .unwrap()
        .clone();
    selection.seq = snapshot
        .seq
        .parse::<u64>()
        .unwrap()
        .saturating_sub(1)
        .to_string();
    let mut history_with_prior = history_after.clone();
    let snapshot_index = history_with_prior
        .iter()
        .position(|event| event.event_id == snapshot.event_id)
        .unwrap();
    history_with_prior.insert(snapshot_index, selection);

    let system = String::from_utf8(asset_bytes(&f, &snapshot.payload["system_asset"])).unwrap();
    let assets = journal_asset_map(&f).await;
    let read = |reference: &AssetRef| -> Result<Vec<u8>, RpcError> {
        assets
            .get(&reference.sha256)
            .filter(|bytes| bytes.len() as u64 == reference.bytes)
            .cloned()
            .ok_or_else(|| RpcError::new(CONFLICT, "missing test asset"))
    };
    assert!(
        crate::projection::validate_skills(
            &read,
            &snapshot.payload,
            &system,
            &history_with_prior,
            &snapshot
        )
        .is_err(),
        "a snapshot with no selection reference must not hide an earlier selection"
    );
}

#[tokio::test]
async fn malformed_selection_does_not_wedge_live_or_step_and_recovers() {
    let f = fixture(
        vec![text("after malformed selection")],
        RuntimeSettings::default(),
    )
    .await;
    let project = project_skills(&f);
    add_skill(
        &project,
        "demo",
        "Malformed selection demo",
        BODY_V1,
        RESOURCE_V1,
    );
    f.runtime.activate();
    f.runtime
        .append(
            f.session,
            "skill.selection",
            json!({"skill_id":"project:demo"}),
        )
        .await
        .unwrap();

    let live = f.runtime.skill_catalog(f.session).await.unwrap();
    assert_eq!(live["selected_id"], Value::Null);
    let codes: Vec<&str> = live["catalog"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(
        codes.contains(&"invalid_skill_selection"),
        "malformed latest selection must become a bounded diagnostic, got {codes:?}"
    );

    let recovered = f
        .runtime
        .select_skill(f.session, Some("project:demo".into()))
        .await
        .unwrap();
    let recovered_id = recovered["selection_event_id"].as_str().unwrap().to_owned();
    let live = f.runtime.skill_catalog(f.session).await.unwrap();
    assert_eq!(live["selected_id"], "project:demo");

    // A Step must still start and freeze a selection after the malformed audit
    // event; it must not wedge on the historical bad event.
    submit(&f).await;
    done(&f).await;
    let history = events(&f).await;
    let snapshot = main_snapshots(&history)[0].clone();
    assert_eq!(
        snapshot.payload["skills"]["selection_event_id"],
        recovered_id
    );
}

#[tokio::test]
async fn malformed_completed_body_result_is_ignored_and_resource_needs_a_valid_body() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    let project = project_skills(&f);
    add_skill(
        &project,
        "demo",
        "Malformed body demo",
        BODY_V1,
        RESOURCE_V1,
    );
    f.runtime.activate();

    let call_id = Uuid::new_v4();
    let run_id = Uuid::new_v4();
    let step_id = Uuid::new_v4();
    let invalid_envelope = json!({
        "status":"completed",
        "effect":"none",
        "result":{"id":"project:demo"},
        "artifacts":[]
    });
    f.runtime
        .append(
            f.session,
            "tool.intent",
            json!({
                "run_id":run_id,
                "step_id":step_id,
                "call_id":call_id,
                "plan":{"name":"skill.read","arguments":{"id":"project:demo"}},
                "plan_hash":"0".repeat(64)
            }),
        )
        .await
        .unwrap();
    f.runtime
        .append(
            f.session,
            "tool.result",
            json!({
                "run_id":run_id,
                "step_id":step_id,
                "call_id":call_id,
                "status":"completed",
                "effect":"none",
                "provider_tool_id":"bad-body",
                "tool_call_id":"bad-body",
                "tool_layer_failure":false,
                "format_error":false,
                "message":{"role":"tool","tool_call_id":"bad-body",
                    "content":serde_json::to_string(&invalid_envelope).unwrap()}
            }),
        )
        .await
        .unwrap();

    let settings = crate::skills::SkillSettings::default();
    let history = f.runtime.history(f.session).await.unwrap();
    let step = crate::runtime::skills::load_for_step(&f.runtime, history, settings.clone())
        .await
        .unwrap();
    let codes: Vec<&str> = step.metadata["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|diagnostic| diagnostic["code"].as_str().unwrap())
        .collect();
    assert!(
        codes.contains(&"invalid_skill_read_result"),
        "malformed completed body result must be ignored with a diagnostic, got {codes:?}"
    );
    let body = step.catalog.body("project:demo").unwrap();
    assert_eq!(body.id, "project:demo");
    // The body-first permission map and permits_resource are private Runtime
    // internals. This test observes the public load_for_step contract: a
    // malformed completed body result is ignored (diagnostic) rather than
    // wedging the Step, while a later genuine body result is accepted.

    // A later, genuine body result for the same intent is the only thing that
    // restores resource eligibility.
    let valid_envelope = json!({
        "status":"completed",
        "effect":"none",
        "result":serde_json::to_value(&body).unwrap(),
        "artifacts":[]
    });
    f.runtime
        .append(
            f.session,
            "tool.result",
            json!({
                "run_id":run_id,
                "step_id":step_id,
                "call_id":call_id,
                "status":"completed",
                "effect":"none",
                "provider_tool_id":"good-body",
                "tool_call_id":"good-body",
                "tool_layer_failure":false,
                "format_error":false,
                "message":{"role":"tool","tool_call_id":"good-body",
                    "content":serde_json::to_string(&valid_envelope).unwrap()}
            }),
        )
        .await
        .unwrap();
    let session = f.session;
    let skill_events = f
        .runtime
        .db(move |store| skills::step_evidence(store, session, None))
        .await
        .unwrap();
    let step = crate::runtime::skills::load_for_step(&f.runtime, skill_events, settings)
        .await
        .unwrap();
    // The public load_for_step contract remains healthy after the malformed
    // event and the later valid body result; the private manifest gate is
    // exercised by the real Step vertical in short_index_*.
    assert_eq!(
        step.catalog.body("project:demo").unwrap().id,
        "project:demo"
    );
    assert_eq!(
        step.catalog
            .resource("project:demo", "notes.txt")
            .unwrap()
            .content,
        RESOURCE_V1
    );
}

#[tokio::test]
async fn frozen_skill_resource_replays_after_its_name_becomes_protected() {
    const ID: &str = "project:demo";
    const PATH: &str = "manual.KEY";
    let f = fixture(Vec::new(), RuntimeSettings::default()).await;
    let dir = add_skill(
        &project_skills(&f),
        "demo",
        "Archive fixture",
        BODY_V1,
        RESOURCE_V1,
    );
    f.runtime.activate();
    f.runtime
        .select_skill(f.session, Some(ID.into()))
        .await
        .unwrap();
    let (run, step) = admission_owner(&f).await;

    // Record a pre-policy success from fixed fixture bytes, never from PATH.
    let frozen = crate::skills::SkillContent {
        path: PATH.into(),
        bytes: RESOURCE_V1.len(),
        content: RESOURCE_V1.into(),
        sha256: bundle_hash(RESOURCE_V1.as_bytes()),
        ..step.skills.catalog.body(ID).unwrap()
    };
    let arguments = json!({"id":ID,"path":PATH});
    let slot = CallSlot {
        index: 0,
        provider_tool_id: "archived-resource".into(),
        call_id: Uuid::new_v4(),
        primary_result_event_id: Uuid::new_v4(),
        name: "skill.read".into(),
        provider_tool_name: "skill_read".into(),
        raw_arguments: arguments.to_string(),
    };
    super::history_access_tests::record_artifact_call(&f, run, &step, &slot).await;
    let plan_hash = bundle_hash(arguments.to_string().as_bytes());
    f.runtime
        .append(
            f.session,
            "tool.intent",
            json!({"run_id":run,"step_id":step.id,
        "call_id":slot.call_id,"plan_hash":plan_hash,"plan":{"call_id":slot.call_id,
        "name":"skill.read","arguments":arguments,"risk":"allow","plan_hash":plan_hash}}),
        )
        .await
        .unwrap();
    f.runtime
        .settle(
            f.session,
            &slot,
            crate::tools::ToolOutcome {
                status: "completed".into(),
                effect: "none".into(),
                result: json!(frozen),
                artifacts: Vec::new(),
            },
            false,
            false,
        )
        .await
        .unwrap();

    let next = f.runtime.begin_step(f.session, run).await.unwrap();
    let (_, request) = f
        .runtime
        .snapshot(f.session, run, &next, "main", Vec::new(), None)
        .await
        .unwrap();
    let message = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == slot.provider_tool_id)
        .unwrap();
    let outcome: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
    assert_eq!(outcome["result"], json!(frozen));

    std::fs::remove_dir_all(dir).unwrap();
    let built = build_export(
        &f.runtime.store.lock().unwrap(),
        f.session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert_eq!(report["replay"]["replayable"], true);
}

#[tokio::test]
async fn bundle_rejects_skill_reads_without_catalog_manifest_or_intent() {
    let f = fixture(
        vec![
            skill_calls(&[("body", json!({"id":"project:demo"}))]),
            skill_calls(&[("resource", json!({"id":"project:demo","path":"notes.txt"}))]),
            text("bundle skill reads"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let project = project_skills(&f);
    add_skill(&project, "demo", "Bundle demo", BODY_V1, RESOURCE_V1);
    submit(&f).await;
    done(&f).await;

    let built = {
        let store = f.runtime.store.lock().unwrap();
        build_export(
            &store,
            f.session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
    let files = bundle_unzip(&built.bytes);

    let mut missing_catalog_manifest = files.clone();
    mutate_skill_result(&mut missing_catalog_manifest, "body", |result| {
        result["manifest_sha256"] = json!("a".repeat(64));
    });
    assert!(
        verify_bundle(&bundle_write_zip(&missing_catalog_manifest)).is_err(),
        "body result manifest must be present in the same Step catalog"
    );

    let mut wrong_body_bytes = files.clone();
    mutate_skill_result(&mut wrong_body_bytes, "body", |result| {
        let forged = "FORGED_BODY_WITH_MATCHING_HASH\n";
        result["content"] = json!(forged);
        result["sha256"] = json!(bundle_hash(forged.as_bytes()));
        result["bytes"] = json!(forged.len());
    });
    assert!(
        verify_bundle(&bundle_write_zip(&wrong_body_bytes)).is_err(),
        "body result sha/bytes must match the frozen catalog entry"
    );

    let mut result_without_intent = files.clone();
    let mut events = bundle_events(&result_without_intent);
    events
        .iter_mut()
        .find(|event| {
            event.kind == "tool.result"
                && event.payload["provider_tool_id"].as_str() == Some("body")
        })
        .unwrap()
        .payload["call_id"] = json!(Uuid::new_v4());
    bundle_reseal(&mut result_without_intent, &mut events);
    assert!(
        verify_bundle(&bundle_write_zip(&result_without_intent)).is_err(),
        "a completed SkillContent result without its intent must be rejected"
    );

    let mut resource_without_body = files.clone();
    let mut events = bundle_events(&resource_without_body);
    let body = events
        .iter_mut()
        .find(|event| {
            event.kind == "tool.result"
                && event.payload["provider_tool_id"].as_str() == Some("body")
        })
        .unwrap();
    body.payload["status"] = json!("failed");
    body.payload["tool_layer_failure"] = json!(true);
    let content = body.payload["message"]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut envelope: Value = serde_json::from_str(&content).unwrap();
    envelope["status"] = json!("failed");
    envelope["result"] = json!({"code":"skill_changed","format_error":false,"retryable":true});
    body.payload["message"]["content"] = json!(serde_json::to_string(&envelope).unwrap());
    bundle_reseal(&mut resource_without_body, &mut events);
    assert!(
        verify_bundle(&bundle_write_zip(&resource_without_body)).is_err(),
        "a resource result without an eligible completed body must be rejected"
    );
}

fn bundle_move_before(events: &mut Vec<JournalEvent>, moved: Uuid, before: Uuid) {
    let index = events
        .iter()
        .position(|event| event.event_id == moved)
        .unwrap();
    let event = events.remove(index);
    let before_index = events
        .iter()
        .position(|candidate| candidate.event_id == before)
        .unwrap();
    events.insert(before_index, event);
}

fn bundle_resequence_and_reseal(
    files: &mut BTreeMap<String, Vec<u8>>,
    events: &mut [JournalEvent],
) {
    for (index, event) in events.iter_mut().enumerate() {
        event.seq = (index + 1).to_string();
    }
    bundle_reseal(files, events);
}

#[tokio::test]
async fn bundle_rejects_skill_results_reordered_before_their_intent_or_snapshot() {
    let f = fixture(
        vec![
            skill_calls(&[("body", json!({"id":"project:demo"}))]),
            skill_calls(&[("resource", json!({"id":"project:demo","path":"notes.txt"}))]),
            text("ordered bundle skill reads"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let project = project_skills(&f);
    add_skill(
        &project,
        "demo",
        "Ordered bundle demo",
        BODY_V1,
        RESOURCE_V1,
    );
    submit(&f).await;
    done(&f).await;

    let built = {
        let store = f.runtime.store.lock().unwrap();
        build_export(
            &store,
            f.session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
    let files = bundle_unzip(&built.bytes);
    let original = bundle_events(&files);
    let body_result = original
        .iter()
        .find(|event| {
            event.kind == "tool.result"
                && event.payload["provider_tool_id"].as_str() == Some("body")
        })
        .unwrap()
        .event_id;
    let body_intent = original
        .iter()
        .find(|event| {
            event.kind == "tool.intent"
                && event.payload["plan"]["name"] == "skill.read"
                && event.payload["plan"]["arguments"]["path"] == "SKILL.md"
        })
        .unwrap()
        .event_id;
    let resource_result = original
        .iter()
        .find(|event| {
            event.kind == "tool.result"
                && event.payload["provider_tool_id"].as_str() == Some("resource")
        })
        .unwrap()
        .event_id;
    let resource_intent = original
        .iter()
        .find(|event| {
            event.kind == "tool.intent"
                && event.payload["plan"]["name"] == "skill.read"
                && event.payload["plan"]["arguments"]["path"] == "notes.txt"
        })
        .unwrap()
        .event_id;
    let snapshot = original
        .iter()
        .find(|event| event.kind == "request.snapshot" && event.payload["purpose"] == "main")
        .unwrap()
        .event_id;

    for (label, moved, before) in [
        ("body before intent", body_result, body_intent),
        ("body before snapshot", body_result, snapshot),
        ("resource before intent", resource_result, resource_intent),
    ] {
        let mut changed = files.clone();
        let mut events = original.clone();
        bundle_move_before(&mut events, moved, before);
        bundle_resequence_and_reseal(&mut changed, &mut events);
        let error = verify_bundle(&bundle_write_zip(&changed)).unwrap_err();
        assert!(
            error.message.to_lowercase().contains("order"),
            "{label} must reach an order/identity validation, got {error:?}"
        );
    }
}

#[tokio::test]
async fn full_diagnostics_and_malformed_selection_still_replay_and_export() {
    let f = fixture(
        vec![text("diagnostics text step")],
        RuntimeSettings::default(),
    )
    .await;
    let root = project_skills(&f);
    for index in 0..crate::skills::MAX_ENTRIES_PER_ROOT {
        let dir = root.join(format!("bad{index:03}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MANIFEST_PATH),
            format!("---\nname: bad{index:03}\n"),
        )
        .unwrap();
    }
    f.runtime.activate();
    f.runtime
        .append(
            f.session,
            "skill.selection",
            json!({"skill_id":"project:missing"}),
        )
        .await
        .unwrap();
    submit(&f).await;
    done(&f).await;

    let state = f.runtime.state(f.session).await.unwrap();
    assert_eq!(state["skills"]["available"], true);
    let diagnostics = state["skills"]["catalog"]["diagnostics"]
        .as_array()
        .unwrap();
    assert!(diagnostics.len() <= crate::skills::MAX_FROZEN_DIAGNOSTICS);
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "invalid_skill_selection")
    );
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic["code"] == "too_many_diagnostics")
    );

    let replay = f.runtime.replay(f.session).await.unwrap();
    assert_eq!(replay["replayable"], true);

    let built = {
        let store = f.runtime.store.lock().unwrap();
        build_export(
            &store,
            f.session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
}

#[tokio::test]
async fn bundle_denied_skill_result_cannot_forge_effect_or_primary_identity() {
    let f = fixture(
        vec![
            skill_calls(&[("denied", json!({"id":"project:missing"}))]),
            text("missing skill was denied"),
        ],
        RuntimeSettings::default(),
    )
    .await;
    let project = project_skills(&f);
    add_skill(&project, "demo", "Present demo", BODY_V1, RESOURCE_V1);
    submit(&f).await;
    done(&f).await;
    let built = {
        let store = f.runtime.store.lock().unwrap();
        build_export(
            &store,
            f.session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap()
    };
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
    let files = bundle_unzip(&built.bytes);

    for effect_tamper in [true, false] {
        let mut tampered = files.clone();
        let mut events = bundle_events(&tampered);
        let event = events
            .iter_mut()
            .find(|event| {
                event.kind == "tool.result"
                    && event.payload["provider_tool_id"].as_str() == Some("denied")
            })
            .unwrap();
        if effect_tamper {
            event.payload["effect"] = json!("confirmed");
            let content = event.payload["message"]["content"].as_str().unwrap();
            let mut envelope: Value = serde_json::from_str(content).unwrap();
            envelope["effect"] = json!("confirmed");
            event.payload["message"]["content"] = json!(serde_json::to_string(&envelope).unwrap());
        } else {
            event.payload["primary_result_event_id"] = json!(Uuid::new_v4());
        }
        bundle_reseal(&mut tampered, &mut events);
        assert!(
            verify_bundle(&bundle_write_zip(&tampered)).is_err(),
            "denied skill result must keep none effect and primary identity (effect_tamper={effect_tamper})"
        );
    }
}

#[tokio::test]
async fn live_catalog_reports_source_states_and_reads_frozen_body() {
    let user = tempfile::tempdir().unwrap();
    let user_root = user.path().join("skills");
    let extra = tempfile::tempdir().unwrap();
    let extra_root = extra.path().join("skills");
    let missing_extra = extra.path().join("missing-skills");
    let mut settings = RuntimeSettings::default();
    settings
        .skills
        .extra_dirs
        .insert("tools".to_owned(), extra_root.clone());
    settings
        .skills
        .extra_dirs
        .insert("missing".to_owned(), missing_extra.clone());
    let f = fixture(vec![], settings).await;
    f.runtime
        .set_skill_user_dir_for_test(Some(user_root.clone()));
    add_skill(
        &user_root,
        "user-demo",
        "User demo",
        "USER BODY\n",
        "user resource\n",
    );
    let project = project_skills(&f);
    add_skill(&project, "demo", "Project demo", BODY_V1, RESOURCE_V1);
    add_skill(
        &extra_root,
        "tool-demo",
        "Extra demo",
        "EXTRA BODY\n",
        "extra resource\n",
    );
    f.runtime.activate();

    let live = f.runtime.skill_catalog(f.session).await.unwrap();
    assert_eq!(live["source"], "live_catalog");
    assert!(live["catalog"]["entries"].is_array());
    let sources = live["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 4);
    let expected_user = std::fs::canonicalize(&user_root).unwrap();
    let expected_project = std::fs::canonicalize(&project).unwrap();
    let expected_extra = std::fs::canonicalize(&extra_root).unwrap();
    assert_eq!(
        sources[0],
        json!({
            "source":"user",
            "label":"user",
            "path":expected_user.to_string_lossy(),
            "state":"available",
        })
    );
    assert_eq!(sources[1]["source"], "project");
    assert_eq!(sources[1]["label"], "project");
    assert_eq!(
        sources[1]["path"],
        json!(expected_project.to_string_lossy())
    );
    assert_eq!(sources[1]["state"], "available");
    assert_eq!(sources[2]["source"], "extra.missing");
    assert_eq!(sources[2]["label"], "extra.missing");
    assert_eq!(
        sources[2]["path"],
        json!(missing_extra.to_string_lossy().into_owned())
    );
    assert_eq!(sources[2]["state"], "missing");
    assert_eq!(sources[3]["source"], "extra.tools");
    assert_eq!(sources[3]["label"], "extra.tools");
    assert_eq!(sources[3]["path"], json!(expected_extra.to_string_lossy()));
    assert_eq!(sources[3]["state"], "available");
    let root_missing = live["catalog"]["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|diagnostic| {
            diagnostic["code"] == "root_missing" && diagnostic["source"] == "extra.missing"
        });
    assert!(
        root_missing,
        "missing extra root keeps its bounded diagnostic"
    );

    let read = f
        .runtime
        .skill_read(f.session, "project:demo".into())
        .await
        .unwrap();
    assert_eq!(read["content"]["id"], "project:demo");
    assert_eq!(read["content"]["source"], "project");
    assert_eq!(read["content"]["name"], "demo");
    assert_eq!(read["content"]["path"], MANIFEST_PATH);
    assert_eq!(
        read["content"]["content"],
        skill_manifest("demo", "Project demo", BODY_V1)
    );
    assert_eq!(
        read["content"]["bytes"],
        skill_manifest("demo", "Project demo", BODY_V1).len()
    );

    let bare = f
        .runtime
        .skill_read(f.session, "user-demo".into())
        .await
        .unwrap();
    assert_eq!(bare["content"]["id"], "user:user-demo");

    let absent = f
        .runtime
        .skill_read(f.session, "project:absent".into())
        .await
        .unwrap_err();
    assert_eq!(absent.code, CONFLICT);
    assert_eq!(absent.data.as_ref().unwrap()["code"], "not_found");
}

#[tokio::test]
async fn absent_project_root_is_reported_as_missing_without_a_user_root() {
    let f = fixture(vec![], RuntimeSettings::default()).await;
    f.runtime.activate();
    let live = f.runtime.skill_catalog(f.session).await.unwrap();
    let sources = live["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 1);
    let expected_project = std::fs::canonicalize(&f.workspace)
        .unwrap()
        .join(".agents/skills");
    assert_eq!(
        sources[0],
        json!({
            "source":"project",
            "label":"project",
            "path":expected_project.to_string_lossy(),
            "state":"missing",
        })
    );
}
