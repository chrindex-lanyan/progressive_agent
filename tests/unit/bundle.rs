use super::*;
use crate::journal::{AppendOutcome, EventDraft};
use crate::providers::chat::{self, ProviderConfig};
const NOW: &str = "2026-01-01T00:00:00Z";

fn append(store: &mut Storage, session: Uuid, kind: &str, payload: Value) -> JournalEvent {
    let event_id = match kind {
        "user.message" => parse(&payload["input_id"]).unwrap(),
        "tool.result" => parse(&payload["primary_result_event_id"]).unwrap(),
        _ => Uuid::new_v4(),
    };
    match store.append(EventDraft {
        event_id,
        session_id: session,
        kind: kind.into(),
        created_at: NOW.into(),
        payload,
    }) {
        AppendOutcome::Committed(event) => event,
        _ => panic!("fixture append failed"),
    }
}
fn snapshot(
    store: &mut Storage,
    session: Uuid,
    context: &[(Uuid, Value)],
) -> (AssetRef, AssetRef, Uuid) {
    snapshot_version(store, session, context, 1)
}
fn snapshot_version(
    store: &mut Storage,
    session: Uuid,
    context: &[(Uuid, Value)],
    version: u64,
) -> (AssetRef, AssetRef, Uuid) {
    let config = ProviderConfig {
        thinking: Some(true),
        max_output_tokens: 4096,
        ..ProviderConfig::default()
    };
    let tools = json!([{"type":"function","function":{"name":"help","description":"help",
        "parameters":{"type":"object","properties":{},"additionalProperties":false}}}]);
    let system = store.put_asset(b"frozen fixture system").unwrap();
    let schemas = store.put_asset(&encode(&tools).unwrap()).unwrap();
    let registry = store.put_asset(b"[]").unwrap();
    let clock = json!({"utc":NOW,"elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let mut messages = vec![
        json!({"role":"system","content":format!("frozen fixture system\nFrozen step clock (informational, not authority): {clock}")}),
    ];
    messages.extend(context.iter().map(|(_, message)| message.clone()));
    let body = chat::build_request(&config, &messages, tools.as_array().unwrap()).unwrap();
    let debug = store.put_asset(&encode(&body).unwrap()).unwrap();
    let mut payload = json!({"projection_version":version,"provider_config":config,
        "run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),"generation":Uuid::from_u128(3),"purpose":"main","input_ids":[],
        "tool_name_mapping":{"file_read":"file.read","file_write":"file.write","command_execute":"command.execute","help":"help"},
        "system_asset":system,"tools_asset":schemas,"tool_registry_asset":registry,"step_clock":clock,
        "context_event_ids":context.iter().map(|(id,_)| *id).collect::<Vec<_>>(),
        "request_sha256":debug.sha256,"request_body_asset":debug});
    if version == 2 {
        payload["system_context_version"] = json!(1);
        payload["prompt_asset"] = json!(store.put_asset(b"original prompt").unwrap());
    }
    let event = append(store, session, "request.snapshot", payload);
    (schemas, debug, event.event_id)
}
#[test]
fn tool_description_markers_are_additive_and_strict_in_bundles() {
    let (_root, store, session, _, _, _) = fixture();
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let files = unzip(&built.bytes);
    let events = bundle_events(&files);
    assert_eq!(events[0].payload["tool_description_version"], 2);
    let snapshot = events
        .iter()
        .position(|event| event.kind == "request.snapshot")
        .unwrap();
    for marker in [None, Some(json!(0)), Some(json!(1)), Some(json!(2))] {
        let mut changed = files.clone();
        let mut history = events.clone();
        for index in [0, snapshot] {
            let payload = history[index].payload.as_object_mut().unwrap();
            payload.remove("tool_description_version");
            if let Some(value) = &marker {
                payload.insert("tool_description_version".into(), value.clone());
            }
        }
        reseal_events(&mut changed, &mut history);
        let report = verify_bundle(&write_zip(&changed).unwrap()).unwrap();
        assert_eq!(report["verified"], true);
        assert_eq!(report["replay"]["replayable"], true);
    }
    for index in [0, snapshot] {
        for marker in [
            Value::Null,
            json!(true),
            json!("2"),
            json!(-1),
            json!(2.5),
            json!(3),
        ] {
            let mut changed = files.clone();
            let mut history = events.clone();
            history[index].payload["tool_description_version"] = marker;
            reseal_events(&mut changed, &mut history);
            let error = verify_bundle(&write_zip(&changed).unwrap()).unwrap_err();
            assert_eq!(error.message, "unsupported tool description version");
        }
    }
    let mut changed = files;
    let mut history = events;
    history[snapshot].payload["tool_description_version"] = json!(2);
    history[snapshot].payload["purpose"] = json!("auto_approval");
    reseal_events(&mut changed, &mut history);
    let error = verify_bundle(&write_zip(&changed).unwrap()).unwrap_err();
    assert_eq!(
        error.message,
        "only main snapshots may declare a tool description version"
    );
}

#[test]
fn frozen_creation_selection_exports_without_rebinding_current_metadata() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let initial = ModelSelection {
        provider_id: "first".into(),
        model_id: "model_one".into(),
    };
    let current = ModelSelection {
        provider_id: "second".into(),
        model_id: "model_two".into(),
    };
    let session = store
        .create_session_with_selection(Uuid::new_v4(), "bound at creation", Some(initial.clone()))
        .unwrap();
    store
        .apply_session_action(
            session.id,
            Uuid::new_v4(),
            crate::journal::SessionAction::SelectModel {
                selection: current.clone(),
            },
        )
        .unwrap();
    let bundle = build_export(
        &store,
        session.id,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let files = unzip(&bundle.bytes);
    let events = bundle_events(&files);
    let state: Value = decode(&files["state.json"]).unwrap();
    assert_eq!(events[0].payload["selection"], json!(initial));
    assert_eq!(state["session_metadata"]["selection"], json!(current));
    assert_eq!(verify_bundle(&bundle.bytes).unwrap()["verified"], true);
    for selection in [
        Value::Null,
        json!(true),
        json!([]),
        json!({}),
        json!({"provider_id":"first","model_id":1}),
        json!({"provider_id":"","model_id":"model_one"}),
        json!({"provider_id":"x".repeat(129),"model_id":"model_one"}),
        json!({"provider_id":"first/path","model_id":"model_one"}),
        json!({"provider_id":"first","model_id":"model_one","authority":true}),
    ] {
        let mut changed = files.clone();
        let mut history = events.clone();
        history[0].payload["selection"] = selection;
        reseal_events(&mut changed, &mut history);
        assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
    }
    let mut changed = files.clone();
    let mut history = events.clone();
    history[0].payload["unknown"] = json!(true);
    reseal_events(&mut changed, &mut history);
    assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
    let mut changed = files;
    let mut history = events;
    history[0].schema_version = 1;
    history[0].checksum = None;
    reseal_events(&mut changed, &mut history);
    assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
}

#[test]
fn v2_prompt_and_explicit_approval_audit_assets_are_required_not_execution_authority() {
    let (_root, mut store, session, _, _, _) = fixture();
    let history = store.events(session, 0, 100).unwrap();
    let old = history
        .iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    let raw_prompt = store
        .put_asset(b"raw custom prompt preserved separately")
        .unwrap();
    let mut payload = old.payload.clone();
    payload["projection_version"] = json!(2);
    payload["system_context_version"] = json!(1);
    payload["prompt_asset"] = json!(raw_prompt);
    payload["tool_name_mapping"] = json!({"file_read":"file.read","file_write":"file.write","file_list":"file.list","file_edit":"file.edit","command_execute":"command.execute","help":"help"});
    let snapshot = append(&mut store, session, "request.snapshot", payload);
    let audit=store.put_asset(&encode(&json!({"message":{"role":"assistant","content":"private approval reasoning"},"metadata":{"authority":true}})).unwrap()).unwrap();
    append(
        &mut store,
        session,
        "audit.note",
        json!({"action":"approval_response","run_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),"snapshot_event_id":snapshot.event_id,"response_audit_asset":audit}),
    );
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let files = unzip(&built.bytes);
    for reference in [&raw_prompt, &audit] {
        let name = format!("assets/{}", reference.sha256);
        assert!(files.contains_key(&name));
        let mut changed = files.clone();
        changed.remove(&name);
        assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
    }
    let report = verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["execution_authority"], false);
    assert_eq!(report["replay"]["replayable"], true);
    for (field, value) in [
        ("system_context_version", json!(2)),
        ("prompt_asset", Value::Null),
    ] {
        let mut changed = files.clone();
        let mut events = bundle_events(&changed);
        events
            .iter_mut()
            .find(|event| event.event_id == snapshot.event_id)
            .unwrap()
            .payload[field] = value;
        reseal_events(&mut changed, &mut events);
        assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
    }
    let redacted = build_export(
        &store,
        session,
        ExportOptions {
            redaction: RedactionMode::MetadataOnly,
        },
        &CancellationToken::new(),
    )
    .unwrap();
    let names: Vec<_> = unzip(&redacted.bytes).into_keys().collect();
    assert_eq!(names, vec!["manifest.json", "summary.json"]);
}

fn fixture() -> (
    tempfile::TempDir,
    Storage,
    Uuid,
    AssetRef,
    AssetRef,
    AssetRef,
) {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "../../not-a-filename")
        .unwrap()
        .id;
    let user_message = json!({"role":"user","content":"please help"});
    let user = append(
        &mut store,
        session,
        "user.message",
        json!({"message":user_message,
        "input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(2),"injected_at":NOW}),
    );
    let (_, debug, snapshot_id) = snapshot(
        &mut store,
        session,
        &[(user.event_id, user_message.clone())],
    );
    let attempt = Uuid::new_v4();
    append(
        &mut store,
        session,
        "model.request.started",
        json!({"run_id":Uuid::from_u128(1),
        "step_id":Uuid::from_u128(2),"snapshot_event_id":snapshot_id,"attempt_id":attempt,"attempt":0,
        "generation":Uuid::from_u128(3),"meaning":"durable_admission_may_send"}),
    );
    append(
        &mut store,
        session,
        "model.failed",
        json!({"run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),
        "snapshot_event_id":snapshot_id,"attempt_id":attempt,"kind":"http","code":"http_error","http_status":503,
        "partial_audit_asset":{"sha256":"c".repeat(64),"bytes":321},"retryable":true}),
    );
    append(
        &mut store,
        session,
        "model.request.started",
        json!({"run_id":Uuid::from_u128(1),
        "step_id":Uuid::from_u128(2),"snapshot_event_id":snapshot_id,"attempt_id":Uuid::new_v4(),"attempt":1,
        "generation":Uuid::from_u128(3),"meaning":"durable_admission_may_send"}),
    );
    let assistant = json!({"role":"assistant","content":null,"reasoning_content":"retained thinking",
        "tool_calls":[{"id":"provider_call","type":"function","function":{"name":"help","arguments":"{}"}}]});
    let thinking = store.put_asset(&encode(&assistant).unwrap()).unwrap();
    let call = Uuid::new_v4();
    let result_id = Uuid::new_v4();
    let slots = store.put_asset(&encode(&json!([{"index":0,"provider_tool_id":"provider_call","call_id":call,
        "primary_result_event_id":result_id,"name":"help","provider_tool_name":"help","raw_arguments":"{}"}])).unwrap()).unwrap();
    let response = append(
        &mut store,
        session,
        "model.response",
        json!({"purpose":"main","message_asset":thinking,
        "run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),"snapshot_event_id":snapshot_id,
        "call_slots_asset":slots,"metadata":{"not_a_dependency":{"sha256":"a".repeat(64),"bytes":123}}}),
    );
    let artifact = store.put_asset(b"real artifact bytes").unwrap();
    let outcome = json!({"status":"completed","effect":"none","result":{"ok":true},
        "artifacts":[{"asset":artifact,"media_type":"text/plain"}]});
    let tool_message =
        json!({"role":"tool","tool_call_id":"provider_call","content":outcome.to_string()});
    let tool = append(
        &mut store,
        session,
        "tool.result",
        json!({"status":"completed","effect":"none","message":tool_message,
        "call_id":call,"primary_result_event_id":result_id,"provider_tool_id":"provider_call","tool_layer_failure":false,"format_error":false}),
    );
    let (schemas, _, _) = snapshot(
        &mut store,
        session,
        &[
            (user.event_id, user_message),
            (response.event_id, assistant),
            (tool.event_id, tool_message),
        ],
    );
    append(
        &mut store,
        session,
        "session.exported",
        json!({"archive":{"sha256":"b".repeat(64),"bytes":17}}),
    );
    (root, store, session, schemas, debug, thinking)
}
fn unzip(bytes: &[u8]) -> BTreeMap<String, Vec<u8>> {
    let mut zip = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut files = BTreeMap::new();
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).unwrap();
        let mut data = Vec::new();
        file.read_to_end(&mut data).unwrap();
        files.insert(file.name().to_owned(), data);
    }
    files
}
fn remanifest(files: &mut BTreeMap<String, Vec<u8>>) {
    // Preserve intentionally invalid v2 fields for the actual verifier;
    // the helper's job is only to reseal entry bytes and hashes.
    let mut manifest: Value = decode(&files["manifest.json"]).unwrap();
    for entry in manifest["entries"].as_array_mut().unwrap() {
        if let Some(data) = files.get(entry["name"].as_str().unwrap()) {
            entry["bytes"] = json!(data.len() as u64);
            entry["sha256"] = json!(hash(data));
        }
    }
    files.insert("manifest.json".into(), encode(&manifest).unwrap());
}
fn bundle_events(files: &BTreeMap<String, Vec<u8>>) -> Vec<JournalEvent> {
    files["events.jsonl"]
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| decode(line).unwrap())
        .collect()
}
fn reseal_events(files: &mut BTreeMap<String, Vec<u8>>, events: &mut [JournalEvent]) {
    let mut bytes = Vec::new();
    for event in events {
        if event.schema_version == 2 {
            event.checksum = Some(event_hash(event).unwrap());
        }
        bytes.extend(encode(event).unwrap());
        bytes.push(b'\n');
    }
    files.insert("events.jsonl".into(), bytes);
    remanifest(files);
}
pub(crate) fn assert_fresh_summary_usage_binding(archive: &[u8]) {
    for forged in [Some(json!({"prompt_tokens": 42})), None] {
        let mut files = unzip(archive);
        let mut events = bundle_events(&files);
        let audit = events
            .iter_mut()
            .find(|event| event.kind == "context.summary" && event.payload["reused"] == false)
            .unwrap();
        let payload = audit.payload.as_object_mut().unwrap();
        assert!(payload["usage"].is_object());
        if let Some(usage) = forged {
            payload.insert("usage".into(), usage);
        } else {
            payload.remove("usage");
        }
        reseal_events(&mut files, &mut events);
        let error = verify_bundle(&write_zip(&files).unwrap()).unwrap_err();
        assert_eq!(
            error.message,
            "context summary usage disagrees with its settled attempt"
        );
    }
}

#[test]
fn l2_candidate_requires_one_ordered_and_matching_budget_attempt() {
    let session = Uuid::new_v4();
    let snapshot = Uuid::new_v4();
    let run = Uuid::new_v4();
    let step = Uuid::new_v4();
    let generation = Uuid::new_v4();
    let attempt = Uuid::new_v4();
    let selection = json!({"provider_id": "fixture", "model_id": "summary"});
    let event = |kind: &str, payload| JournalEvent {
        schema_version: 1,
        event_id: Uuid::new_v4(),
        session_id: session,
        seq: String::new(),
        kind: kind.into(),
        created_at: NOW.into(),
        payload,
        checksum: None,
    };
    // These records are only metadata for the validator, not archive fixtures.
    let mut source = event(
        "request.snapshot",
        json!({
            "purpose": "context_summary", "run_id": run, "step_id": step,
            "generation": generation, "selection": selection,
            "provider_config": {"max_output_tokens": 12},
        }),
    );
    source.event_id = snapshot;
    let history = vec![
        event(
            "budget.opened",
            json!(crate::budget::LegacyUsage::default()),
        ),
        source,
        event(
            "budget.admitted",
            json!({
                "request_id": attempt, "run_id": run, "purpose": "context_summary",
                "selection": selection, "request_bytes": 100, "output_tokens": 12,
                "reserved_tokens": 112,
            }),
        ),
        event(
            "model.request.started",
            json!({
                "snapshot_event_id": snapshot, "run_id": run, "step_id": step,
                "generation": generation, "attempt_id": attempt, "attempt": 0,
                "meaning": "durable_admission_may_send",
            }),
        ),
        event(
            "budget.settled",
            json!({"request_id": attempt, "status": "completed"}),
        ),
        event(crate::compaction::L2_CANDIDATE_EVENT, Value::Null),
    ];
    let validate = |records: &[JournalEvent]| {
        crate::budget::Ledger::from_events(records).unwrap();
        let source_index = records.iter().position(|e| e.event_id == snapshot).unwrap();
        let candidate_index = records
            .iter()
            .position(|e| e.kind == crate::compaction::L2_CANDIDATE_EVENT)
            .unwrap();
        l2_candidate_settlement(records, source_index, candidate_index, 100)
            .map(|settlement| settlement.event_id)
    };
    assert_eq!(validate(&history).unwrap(), history[4].event_id);

    for (index, field, value) in [
        (2, "purpose", json!("main")),
        (2, "run_id", json!(Uuid::new_v4())),
        (
            2,
            "selection",
            json!({"provider_id": "fixture", "model_id": "other"}),
        ),
        (2, "request_bytes", json!(99)),
        (2, "output_tokens", json!(13)),
        (3, "run_id", json!(Uuid::new_v4())),
        (3, "step_id", json!(Uuid::new_v4())),
        (3, "generation", json!(Uuid::new_v4())),
        (3, "attempt", json!(1)),
        (3, "attempt_id", json!(Uuid::new_v4())),
        (4, "status", json!("failed")),
    ] {
        let mut records = history.clone();
        records[index].payload[field] = value;
        let admission = &mut records[2].payload;
        admission["reserved_tokens"] = json!(
            admission["request_bytes"].as_u64().unwrap()
                + admission["output_tokens"].as_u64().unwrap()
        );
        assert!(validate(&records).is_err(), "must bind {field}");
    }
    for (a, b) in [(1, 2), (2, 3), (3, 4), (4, 5)] {
        let mut records = history.clone();
        records.swap(a, b);
        assert!(validate(&records).is_err(), "ordering at {a} and {b}");
    }
    for range in [2..5, 3..4, 4..5] {
        let mut records = history.clone();
        records.drain(range);
        assert!(validate(&records).is_err());
    }
    for field in ["snapshot_event_id", "attempt_id"] {
        let mut records = history.clone();
        let mut second_start = history[3].clone();
        second_start.event_id = Uuid::new_v4();
        second_start.payload[field] = json!(Uuid::new_v4());
        records.push(second_start);
        assert!(
            validate(&records).is_err(),
            "duplicate start keyed by {field}"
        );
    }
}

fn replace_test_asset(
    files: &mut BTreeMap<String, Vec<u8>>,
    old: &AssetRef,
    bytes: Vec<u8>,
) -> AssetRef {
    let new = AssetRef {
        sha256: hash(&bytes),
        bytes: bytes.len() as u64,
    };
    let old_name = format!("assets/{}", old.sha256);
    let name = format!("assets/{}", new.sha256);
    let mut manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    let entry = manifest
        .entries
        .iter_mut()
        .find(|e| e.name == old_name)
        .unwrap();
    entry.name = name.clone();
    entry.sha256 = new.sha256.clone();
    entry.bytes = new.bytes;
    files.remove(&old_name);
    files.insert(name, bytes);
    files.insert("manifest.json".into(), encode(&manifest).unwrap());
    new
}
fn put_u16(bytes: &mut [u8], offset: usize, value: usize) {
    bytes[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes());
}
fn put_u32(bytes: &mut [u8], offset: usize, value: usize) {
    bytes[offset..offset + 4].copy_from_slice(&(value as u32).to_le_bytes());
}
// Insert raw bytes and repair directory offsets so failures exercise layout,
// rather than an accidentally broken EOCD/local pointer.
fn insert_zip_bytes(mut bytes: Vec<u8>, position: usize, inserted: &[u8]) -> Vec<u8> {
    let end = bytes.len() - 22;
    let central = u32_at(&bytes, end + 16).unwrap();
    assert!(position <= central);
    let count = u16_at(&bytes, end + 10).unwrap();
    let mut offset = central;
    for _ in 0..count {
        let local = u32_at(&bytes, offset + 42).unwrap();
        if local >= position {
            put_u32(&mut bytes, offset + 42, local + inserted.len());
        }
        offset += 46
            + u16_at(&bytes, offset + 28).unwrap()
            + u16_at(&bytes, offset + 30).unwrap()
            + u16_at(&bytes, offset + 32).unwrap();
    }
    put_u32(&mut bytes, end + 16, central + inserted.len());
    bytes.splice(position..position, inserted.iter().copied());
    bytes
}
fn streaming_zip(original: &[u8], signed: bool) -> (Vec<u8>, usize) {
    let central = u32_at(original, original.len() - 6).unwrap();
    let local = u32_at(original, central + 42).unwrap();
    let data_end = local
        + 30
        + u16_at(original, local + 26).unwrap()
        + u16_at(original, local + 28).unwrap()
        + u32_at(original, central + 20).unwrap();
    let mut descriptor = Vec::new();
    if signed {
        descriptor.extend_from_slice(b"PK\x07\x08");
    }
    descriptor.extend_from_slice(&original[central + 16..central + 28]);
    let mut bytes = insert_zip_bytes(original.to_vec(), data_end, &descriptor);
    let central = central + descriptor.len();
    let flags = u16_at(&bytes, central + 8).unwrap() | 8;
    put_u16(&mut bytes, central + 8, flags);
    put_u16(&mut bytes, local + 6, flags);
    for field in [14, 18, 22] {
        put_u32(&mut bytes, local + field, 0);
    }
    (bytes, data_end)
}
fn build_mode(store: &Storage, session: Uuid, redaction: RedactionMode) -> BuiltExport {
    build_export(
        store,
        session,
        ExportOptions { redaction },
        &CancellationToken::new(),
    )
    .unwrap()
}

#[test]
fn image_input_pending_bundle_requires_exact_original_and_closed_metadata() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "queued image")
        .unwrap()
        .id;
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    let asset = store.put_asset(&bytes).unwrap();
    let image = crate::images::InputImage {
        source: crate::images::ImageSource {
            path: "images/original.png".into(),
        }
        .into(),
        asset: asset.clone(),
        media_type: "image/png".into(),
        width: 2,
        height: 3,
    };
    store
        .enqueue_input_with_images(session, Uuid::new_v4(), "queued", vec![image])
        .unwrap();
    let built = build_mode(&store, session, RedactionMode::Full);
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
    let files = unzip(&built.bytes);
    let name = format!("assets/{}", asset.sha256);
    assert_eq!(files[&name], bytes);
    let manifest: Value = decode(&files["manifest.json"]).unwrap();
    assert!(
        manifest["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == name && entry["required"] == true)
    );
    for variant in 0..7 {
        let mut changed = files.clone();
        let mut state: Value = decode(&changed["state.json"]).unwrap();
        match variant {
            0 => {
                changed.remove(&name);
            }
            1 => {
                changed.insert(name.clone(), b"invalid image".to_vec());
            }
            2 => state["inputs"][0]["images"][0]["width"] = json!(4),
            3 => {
                state["inputs"][0]["images"][0]["url"] = json!("https://example.invalid/image.png")
            }
            4 => state["inputs"][0]["origin"] = json!("operator_verification"),
            5 => state["inputs"][0]["images"][0]["source"]["path"] = json!("../escape.png"),
            _ => state["inputs"][0]["images"] = json!([]),
        }
        changed.insert("state.json".into(), encode(&state).unwrap());
        remanifest(&mut changed);
        assert!(
            verify_bundle(&write_zip(&changed).unwrap()).is_err(),
            "mutation {variant}"
        );
    }
}

#[test]
fn queued_document_bundle_keeps_required_originals_and_redacts_attachment_metadata() {
    use crate::document_uploads::{DocumentFormat, LoadedDocument};
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "queued documents")
        .unwrap()
        .id;
    let bytes = b"original attachment bytes for immutable bundle".to_vec();
    let document = LoadedDocument {
        upload_id: Uuid::new_v4(),
        format: DocumentFormat::Pdf,
        sha256: crate::compaction::digest(&bytes),
        bytes: std::sync::Arc::new(bytes.clone()),
    };
    let documents = std::slice::from_ref(&document);
    let prepared = store
        .prepare_loaded_attachment_input(session, Uuid::new_v4(), "queued", &[], documents)
        .unwrap();
    let input = store
        .persist_loaded_attachment_input(prepared, &[], documents)
        .unwrap();
    let built = build_mode(&store, session, RedactionMode::Full);
    let files = unzip(&built.bytes);
    let name = format!("assets/{}", document.sha256);
    assert_eq!(files[&name], bytes);
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
    let manifest: Value = decode(&files["manifest.json"]).unwrap();
    assert!(
        manifest["entries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["name"] == name && entry["required"] == true)
    );
    let mut omitted = files.clone();
    omitted.remove(&name);
    remanifest(&mut omitted);
    assert!(verify_bundle(&write_zip(&omitted).unwrap()).is_err());
    let mut wrong_mime = files;
    let mut state: Value = decode(&wrong_mime["state.json"]).unwrap();
    state["inputs"][0]["documents"][0]["media_type"] = json!("application/octet-stream");
    wrong_mime.insert("state.json".into(), encode(&state).unwrap());
    remanifest(&mut wrong_mime);
    assert!(verify_bundle(&write_zip(&wrong_mime).unwrap()).is_err());
    let redacted = build_mode(&store, session, RedactionMode::MetadataOnly);
    let redacted_files = unzip(&redacted.bytes);
    assert!(!redacted_files.contains_key(&name));
    let id = input.documents[0].document_id.to_string();
    assert!(
        redacted_files
            .values()
            .all(|file| !String::from_utf8_lossy(file).contains(&id))
    );
}

#[test]
fn image_input_rendered_before_snapshot_failure_remains_exportable_while_unconsumed() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "image before snapshot")
        .unwrap()
        .id;
    let bytes = crate::images::tests::png_bytes(2, 3, false);
    let asset = store.put_asset(&bytes).unwrap();
    let image = crate::images::InputImage {
        source: crate::images::ImageSource {
            path: "original.png".into(),
        }
        .into(),
        asset,
        media_type: "image/png".into(),
        width: 2,
        height: 3,
    };
    let input = store
        .enqueue_input_with_images(session, Uuid::new_v4(), "queued", vec![image.clone()])
        .unwrap();
    let mut injection = crate::context::render_injected(
        input.origin,
        &input.created_at,
        &input.created_at,
        &input.content,
    )
    .unwrap();
    injection.message[crate::images::MESSAGE_FIELD] = json!([image.inline(&bytes).unwrap()]);
    let full = store
        .put_asset(&encode(&injection.message).unwrap())
        .unwrap();
    append(
        &mut store,
        session,
        "user.message",
        json!({"input_id":input.id,"operation_id":input.operation_id,"step_id":Uuid::new_v4(),
        "origin":"user","created_at":injection.created_at,"injected_at":injection.injected_at,"timezone":"UTC","rendering_version":1,
        "original_content":input.content,"message_asset":full,"images":[image]}),
    );
    assert!(store.list_inputs(session).unwrap()[0].consumed_by.is_none());
    let built = build_mode(&store, session, RedactionMode::Full);
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
}

#[test]
fn full_v2_binds_scope_session_cutoff_and_count_to_actual_history() {
    let (_root, store, session, _, _, _) = fixture();
    let built = build_mode(&store, session, RedactionMode::Full);
    let files = unzip(&built.bytes);
    let history = bundle_events(&files);
    let manifest: Value = decode(&files["manifest.json"]).unwrap();
    assert_eq!(manifest["version"], 2);
    assert_eq!(manifest["scope"], "session");
    assert_eq!(manifest["session_id"], json!(session));
    assert_eq!(manifest["cutoff_seq"], history.last().unwrap().seq);
    assert_eq!(manifest["event_count"], history.len());
    assert_eq!(manifest["redaction"], "full");
    assert_eq!(manifest["redacted"], false);
    assert_eq!(manifest["not_full_backup"], true);
    assert_eq!(built.cutoff_seq, history.last().unwrap().seq);
    assert_eq!(built.event_count, history.len() as u64);
    assert!(!built.redacted);
    let state: Value = decode(&files["state.json"]).unwrap();
    assert_eq!(
        state["session_metadata"],
        json!(store.session_metadata(session).unwrap())
    );
    assert_eq!(
        state["verifications"],
        json!(store.list_verifications(session).unwrap())
    );
    assert_eq!(
        verify_bundle(&built.bytes).unwrap()["replay"]["replayable"],
        true
    );
    // Pure construction does not persist even its completed archive.
    assert!(
        store
            .read_asset(&AssetRef {
                sha256: hash(&built.bytes),
                bytes: built.bytes.len() as u64
            })
            .is_err()
    );
    for (field, value) in [
        ("scope", json!("workspace")),
        ("session_id", json!(Uuid::new_v4())),
        ("cutoff_seq", json!("999")),
        ("cutoff_seq", json!(history.len())),
        ("event_count", json!(999)),
        ("not_full_backup", json!(false)),
        ("redacted", json!(true)),
    ] {
        let mut changed = files.clone();
        let mut manifest = manifest.clone();
        manifest[field] = value;
        changed.insert("manifest.json".into(), encode(&manifest).unwrap());
        remanifest(&mut changed);
        assert!(
            verify_bundle(&write_zip(&changed).unwrap()).is_err(),
            "{field}"
        );
    }
    // A self-consistent forged range still disagrees with the actual journal.
    let mut changed = files.clone();
    let mut manifest = manifest;
    manifest["cutoff_seq"] = json!("999");
    manifest["event_count"] = json!(999);
    changed.insert("manifest.json".into(), encode(&manifest).unwrap());
    remanifest(&mut changed);
    assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
}

#[test]
fn legacy_v1_manifest_and_state_remain_verifiable_without_new_fields() {
    let (_root, store, session, _, _, _) = fixture();
    let built = build_mode(&store, session, RedactionMode::Full);
    let mut files = unzip(&built.bytes);
    let mut manifest: Value = decode(&files["manifest.json"]).unwrap();
    manifest.as_object_mut().unwrap().retain(|key, _| {
        [
            "version",
            "session_id",
            "projection_version",
            "exported_at",
            "entries",
        ]
        .contains(&key.as_str())
    });
    manifest["version"] = json!(1);
    files.insert("manifest.json".into(), encode(&manifest).unwrap());
    let mut state: Value = decode(&files["state.json"]).unwrap();
    state.as_object_mut().unwrap().remove("session_metadata");
    state.as_object_mut().unwrap().remove("verifications");
    files.insert("state.json".into(), encode(&state).unwrap());
    remanifest(&mut files);
    let verified = verify_bundle(&write_zip(&files).unwrap()).unwrap();
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["replay"], built.replay);
    // v1 is not silently reinterpreted as a partially declared v2 bundle.
    let mut manifest: Value = decode(&files["manifest.json"]).unwrap();
    manifest["scope"] = Value::Null;
    files.insert("manifest.json".into(), encode(&manifest).unwrap());
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
}

#[test]
fn metadata_only_omits_content_hashes_and_assets_without_changing_source() {
    let (_root, mut store, session, schemas, debug, thinking) = fixture();
    let secret = "PRIVATE_EVIDENCE_AND_PROVIDER_HEADER_12345";
    append(
        &mut store,
        session,
        "audit.note",
        json!({
            "payload":secret,"evidence":secret,"url":"https://secret.invalid/private",
            "headers":{"Authorization":secret},"provider_id":secret,"prompt":secret,
            "oldsha":debug.sha256,"request_body_asset":debug
        }),
    );
    let original = encode(&store.events(session, 0, 1000).unwrap()).unwrap();
    let assets: Vec<_> = [&schemas, &debug, &thinking]
        .into_iter()
        .map(|reference| (reference.clone(), store.read_asset(reference).unwrap()))
        .collect();
    let before = build_mode(&store, session, RedactionMode::Full);
    let built = build_mode(&store, session, RedactionMode::MetadataOnly);
    let after = build_mode(&store, session, RedactionMode::Full);
    let files = unzip(&built.bytes);
    assert_eq!(
        files.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["manifest.json", "summary.json"]
    );
    let mut prohibited = vec![
        secret.to_owned(),
        "../../not-a-filename".into(),
        "please help".into(),
        "retained thinking".into(),
        "frozen fixture system".into(),
        "real artifact bytes".into(),
        "https://secret.invalid/private".into(),
        schemas.sha256.clone(),
        debug.sha256.clone(),
        thinking.sha256.clone(),
    ];
    for event in store.events(session, 0, 1000).unwrap() {
        if let Some(checksum) = event.checksum {
            prohibited.push(checksum);
        }
    }
    for bytes in files.values() {
        let text = std::str::from_utf8(bytes).unwrap();
        for value in &prohibited {
            assert!(!text.contains(value), "leaked source content/hash");
        }
    }
    let report = verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert_eq!(report["redacted"], true);
    assert_eq!(report["execution_authority"], false);
    assert_eq!(report["replay"]["replayable"], false);
    assert_eq!(report["replay"]["redacted"], true);
    assert_eq!(report["replay"]["requests"], json!([]));
    assert_eq!(report["replay"]["network_called"], false);
    assert_eq!(report["replay"]["tools_called"], false);
    assert_eq!(built.replay, report["replay"]);
    assert_eq!(built.event_count, before.event_count);
    assert_eq!(built.cutoff_seq, before.cutoff_seq);
    assert_eq!(before.replay, after.replay);
    assert_eq!(
        unzip(&before.bytes)["events.jsonl"],
        unzip(&after.bytes)["events.jsonl"]
    );
    assert_eq!(
        original,
        encode(&store.events(session, 0, 1000).unwrap()).unwrap()
    );
    for (reference, bytes) in assets {
        assert_eq!(store.read_asset(&reference).unwrap(), bytes);
    }
    assert!(
        store
            .read_asset(&AssetRef {
                sha256: hash(&built.bytes),
                bytes: built.bytes.len() as u64
            })
            .is_err()
    );
}

#[test]
fn metadata_summary_rejects_forged_ranges_payloads_and_even_optional_assets() {
    let (_root, store, session, _, debug, _) = fixture();
    let built = build_mode(&store, session, RedactionMode::MetadataOnly);
    let original = unzip(&built.bytes);
    let summary: Value = decode(&original["summary.json"]).unwrap();
    for (field, value) in [
        ("scope", json!("workspace")),
        ("session_id", json!(Uuid::new_v4())),
        ("cutoff_seq", json!("999")),
        ("event_count", json!(999)),
        ("payload", json!("secret")),
        ("checksum", json!(debug.sha256)),
    ] {
        let mut files = original.clone();
        let mut changed = summary.clone();
        changed[field] = value;
        files.insert("summary.json".into(), encode(&changed).unwrap());
        remanifest(&mut files);
        assert!(
            verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "{field}"
        );
    }
    for (field, value) in [
        ("kind", json!("provider-selected-secret")),
        ("seq", json!("999")),
        ("event_id", json!(Uuid::nil())),
        ("payload", json!({"secret":true})),
        ("checksum", json!(debug.sha256)),
        ("created_at", json!("2026-01-01T08:00:00+08:00")),
    ] {
        let mut files = original.clone();
        let mut changed = summary.clone();
        changed["events"][1][field] = value;
        files.insert("summary.json".into(), encode(&changed).unwrap());
        remanifest(&mut files);
        assert!(
            verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "{field}"
        );
    }
    let mut files = original;
    let mut manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    let name = format!("assets/{}", debug.sha256);
    files.insert(name.clone(), store.read_asset(&debug).unwrap());
    manifest.entries.push(Entry {
        name,
        bytes: debug.bytes,
        sha256: debug.sha256,
        required: false,
    });
    files.insert("manifest.json".into(), encode(&manifest).unwrap());
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
}

#[test]
fn snapshot_observation_fields_are_typed_but_grant_no_authority() {
    let (_root, store, session, _, _, _) = fixture();
    let built = build_mode(&store, session, RedactionMode::Full);
    let mut files = unzip(&built.bytes);
    let mut events = bundle_events(&files);
    let event = events
        .iter_mut()
        .find(|event| event.kind == "request.snapshot")
        .unwrap();
    event.payload["selection"] =
        json!({"provider_id":"selected_provider","model_id":"selected_model"});
    event.payload["model_capabilities"] = json!({"context_window":32768,"max_output_tokens":4096,
        "vision":false,"thinking":true,"thinking_levels":["high"],"default_thinking_level":"high","tools":true});
    event.payload["prompt_source"] = json!("session");
    reseal_events(&mut files, &mut events);
    let report = verify_bundle(&write_zip(&files).unwrap()).unwrap();
    assert_eq!(report["execution_authority"], false);
    assert_eq!(report["replay"], built.replay);
    for (field, value) in [
        ("selection", json!(true)),
        ("model_capabilities", json!([])),
        ("prompt_source", json!("permission")),
    ] {
        let mut changed = files.clone();
        let mut events = events.clone();
        events
            .iter_mut()
            .find(|event| event.kind == "request.snapshot")
            .unwrap()
            .payload[field] = value;
        reseal_events(&mut changed, &mut events);
        assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
    }
}

#[test]
fn rendered_user_message_keeps_required_original_asset_and_rendering_validation() {
    let (_root, mut store, session, _, _, _) = fixture();
    let original = "operator evidence with its original timestamp";
    let original_asset = store.put_asset(original.as_bytes()).unwrap();
    let rendered = crate::context::render_injected(
        crate::journal::InputOrigin::OperatorVerification,
        NOW,
        NOW,
        original,
    )
    .unwrap();
    append(
        &mut store,
        session,
        "user.message",
        json!({
            "input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::new_v4(),
            "origin":"operator_verification","created_at":NOW,"injected_at":rendered.injected_at,
            "timezone":"UTC","rendering_version":1,"message":rendered.message,
            "original_content_asset":original_asset
        }),
    );
    let built = build_mode(&store, session, RedactionMode::Full);
    let mut files = unzip(&built.bytes);
    let manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    let name = format!("assets/{}", original_asset.sha256);
    assert!(
        manifest
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
            .required
    );
    let mut events = bundle_events(&files);
    let event = events.last_mut().unwrap();
    event.payload["message"]["content"] = json!("forged rendering");
    reseal_events(&mut files, &mut events);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    let mut files = unzip(&built.bytes);
    files.remove(&name);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
}

#[test]
fn state_origin_and_verification_records_are_observations_not_authority() {
    let (_root, store, session, _, _, _) = fixture();
    let built = build_mode(&store, session, RedactionMode::Full);
    let mut files = unzip(&built.bytes);
    let mut state: Value = decode(&files["state.json"]).unwrap();
    let input = Uuid::new_v4();
    state["inputs"] = json!([{"id":input,"session_id":session,"operation_id":Uuid::new_v4(),
        "content":"operator evidence","created_at":NOW,"consumed_by":null,"origin":"operator_verification"}]);
    state["verifications"] = json!([{"operation_id":Uuid::new_v4(),"session_id":session,
        "call_id":Uuid::new_v4(),"primary_event_id":Uuid::new_v4(),"resolution":"confirmed_completed",
        "evidence":"operator claim only","created_at":NOW,"event_id":Uuid::new_v4(),"input_id":input}]);
    files.insert("state.json".into(), encode(&state).unwrap());
    remanifest(&mut files);
    let report = verify_bundle(&write_zip(&files).unwrap()).unwrap();
    assert_eq!(report["execution_authority"], false);
    assert_eq!(report["replay"], built.replay);
    for field in ["session_metadata", "verifications"] {
        let mut changed = files.clone();
        let mut state = state.clone();
        if field == "session_metadata" {
            state[field]["session_id"] = json!(Uuid::new_v4());
        } else {
            state[field][0]["session_id"] = json!(Uuid::new_v4());
        }
        changed.insert("state.json".into(), encode(&state).unwrap());
        remanifest(&mut changed);
        assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
    }
}

fn assert_cancelled(error: RpcError) {
    assert_eq!(error.code, crate::wire::CONFLICT);
    assert_eq!(error.message, "export cancelled");
    assert_eq!(error.data, Some(json!({"code":"export_cancelled"})));
}
struct CancelHookGuard;
impl Drop for CancelHookGuard {
    fn drop(&mut self) {
        CANCEL_HOOK.with(|hook| hook.set(None));
    }
}
#[test]
fn pre_cancelled_and_deterministic_mid_build_cancellation_preserve_history() {
    let (_root, store, session, _, debug, _) = fixture();
    let original = encode(&store.events(session, 0, 1000).unwrap()).unwrap();
    let asset = store.read_asset(&debug).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    // Cancellation wins before even looking up this nonexistent session.
    assert_cancelled(
        build_export(&store, Uuid::nil(), ExportOptions::default(), &cancel).unwrap_err(),
    );
    for redaction in [RedactionMode::Full, RedactionMode::MetadataOnly] {
        for (stage, nth) in [
            ("read", 1),
            // The journal snapshot is one verified scan; cancellation is
            // checked at its read boundary and per encoded event.
            ("read", 2),
            ("event", 2),
            ("validate_event", 2),
            ("zip_chunk", 2),
            ("verify_entry", 2),
            ("deliver", 1),
        ] {
            let _guard = CancelHookGuard;
            CANCEL_HOOK.with(|hook| hook.set(Some((stage, nth))));
            let cancel = CancellationToken::new();
            assert_cancelled(
                build_export(&store, session, ExportOptions { redaction }, &cancel).unwrap_err(),
            );
            assert!(cancel.is_cancelled(), "{stage}");
            assert_eq!(
                original,
                encode(&store.events(session, 0, 1000).unwrap()).unwrap()
            );
            assert_eq!(asset, store.read_asset(&debug).unwrap());
        }
    }
    for stage in ["dependency_event", "asset", "asset_done", "verify_asset"] {
        let _guard = CancelHookGuard;
        CANCEL_HOOK.with(|hook| hook.set(Some((stage, 1))));
        assert_cancelled(
            build_export(
                &store,
                session,
                ExportOptions::default(),
                &CancellationToken::new(),
            )
            .unwrap_err(),
        );
    }
    assert!(build_mode(&store, session, RedactionMode::Full).replay["replayable"] == true);
}

#[test]
fn compression_checks_cancellation_between_bounded_input_chunks() {
    let _guard = CancelHookGuard;
    let files = BTreeMap::from([("state.json".into(), vec![b'x'; ZIP_INPUT_CHUNK * 4])]);
    let cancel = CancellationToken::new();
    CANCEL_HOOK.with(|hook| hook.set(Some(("zip_chunk", 2))));
    assert_cancelled(write_zip_cancellable(&files, &cancel).unwrap_err());
    assert!(cancel.is_cancelled());
}

#[test]
fn built_export_debug_never_formats_archive_or_replay_content() {
    let built = BuiltExport {
        bytes: b"PRIVATE_ARCHIVE_TEXT".to_vec(),
        filename: "safe.zip".into(),
        replay: json!({"secret":"PRIVATE_REPLAY_TEXT"}),
        cutoff_seq: "1".into(),
        event_count: 1,
        redacted: false,
    };
    let debug = format!("{built:?}");
    assert!(!debug.contains("PRIVATE"));
    assert!(!debug.contains("80, 82, 73"));
    assert_eq!(RedactionMode::default(), RedactionMode::Full);
    assert_eq!(json!(RedactionMode::MetadataOnly), "metadata_only");
}

#[test]
fn strict_json_rejects_recursive_duplicates_trailing_input_and_deep_nesting() {
    for bytes in [
        br#"{"k":1,"k":2}"#.as_slice(),
        br#"{"outer":[{"k":1,"\u006b":1}]}"#,
        br#"{"safe":true} {"other":false}"#,
    ] {
        assert!(decode::<Value>(bytes).is_err());
    }
    let deep = format!("{}0{}", "[".repeat(150), "]".repeat(150));
    assert!(decode::<Value>(deep.as_bytes()).is_err());
    assert_eq!(
        decode::<Value>(br#"{"a":[null,true,-1,1.5,"text"],"b":{"k":1}}"#).unwrap(),
        json!({"a":[null,true,-1,1.5,"text"],"b":{"k":1}})
    );
}
#[test]
fn duplicate_manifest_and_nested_state_keys_are_rejected_even_when_hashes_match() {
    let (_root, mut store, session, _, _, _) = fixture();
    let result = export_session(&mut store, session).unwrap();
    let original = unzip(&store.read_asset(&result.archive).unwrap());
    let mut files = original.clone();
    let manifest = String::from_utf8(files["manifest.json"].clone()).unwrap();
    files.insert(
        "manifest.json".into(),
        manifest.replacen("{", "{\"version\":1,", 1).into_bytes(),
    );
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    let mut files = original;
    let state = String::from_utf8(files["state.json"].clone()).unwrap();
    files.insert(
        "state.json".into(),
        state
            .replacen(
                "\"user_stopped\":false",
                "\"user_stopped\":false,\"user_stopped\":false",
                1,
            )
            .into_bytes(),
    );
    remanifest(&mut files);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
}
#[test]
fn zip_layout_rejects_prefix_gaps_hidden_local_records_and_suffix() {
    let files = BTreeMap::from([
        ("manifest.json".into(), b"{}".to_vec()),
        ("session.json".into(), b"{}".to_vec()),
    ]);
    let original = write_zip(&files).unwrap();
    assert_eq!(zip_preflight(&original).unwrap(), 2);
    let central = u32_at(&original, original.len() - 6).unwrap();
    let first_end = 30
        + u16_at(&original, 26).unwrap()
        + u16_at(&original, 28).unwrap()
        + u32_at(&original, central + 20).unwrap();
    for position in [0, first_end, central] {
        assert!(zip_preflight(&insert_zip_bytes(original.clone(), position, b"gap")).is_err());
    }
    assert!(
        zip_preflight(&insert_zip_bytes(
            original.clone(),
            first_end,
            &original[..first_end]
        ))
        .is_err()
    );
    let mut suffix = original.clone();
    suffix.extend_from_slice(b"tail");
    assert!(zip_preflight(&suffix).is_err());
    let mut overlap = original.clone();
    let second = central
        + 46
        + u16_at(&original, central + 28).unwrap()
        + u16_at(&original, central + 30).unwrap()
        + u16_at(&original, central + 32).unwrap();
    put_u32(&mut overlap, second + 42, 0);
    assert!(zip_preflight(&overlap).is_err());
}
#[test]
fn zip_descriptors_accept_both_classic_forms_and_reject_forged_fields() {
    let (_root, mut store, session, _, _, _) = fixture();
    let result = export_session(&mut store, session).unwrap();
    let original = store.read_asset(&result.archive).unwrap();
    for signed in [false, true] {
        let (bytes, descriptor) = streaming_zip(&original, signed);
        assert!(verify_bundle(&bytes).is_ok());
        for field in [0, 4, 8] {
            let mut corrupt = bytes.clone();
            corrupt[descriptor + (if signed { 4 } else { 0 }) + field] ^= 1;
            assert!(zip_preflight(&corrupt).is_err());
        }
        let central = u32_at(&bytes, bytes.len() - 6).unwrap();
        assert!(zip_preflight(&insert_zip_bytes(bytes.clone(), central, b"tail")).is_err());
    }
    let mut missing = original.clone();
    let central = u32_at(&missing, missing.len() - 6).unwrap();
    let local = u32_at(&missing, central + 42).unwrap();
    let flags = u16_at(&missing, central + 8).unwrap() | 8;
    put_u16(&mut missing, central + 8, flags);
    put_u16(&mut missing, local + 6, flags);
    assert!(zip_preflight(&missing).is_err());
}
#[test]
fn zip64_and_declared_resource_limits_are_rejected() {
    let original = write_zip(&BTreeMap::from([("manifest.json".into(), b"{}".to_vec())])).unwrap();
    let central = u32_at(&original, original.len() - 6).unwrap();
    for field in [20, 24, 42] {
        let mut bytes = original.clone();
        put_u32(&mut bytes, central + field, u32::MAX as usize);
        assert!(zip_preflight(&bytes).is_err());
    }
    let mut bytes = original.clone();
    put_u16(&mut bytes, central + 6, 45);
    assert!(zip_preflight(&bytes).is_err());
    assert!(zip_extra(&[1, 0, 0, 0], 0, 4).is_err());
    assert!(zip_extra(&[2, 0, 3, 0, 0], 0, 5).is_err());
    let mut bytes = original.clone();
    let end = bytes.len() - 22;
    put_u16(&mut bytes, end + 8, MAX_ENTRIES + 1);
    put_u16(&mut bytes, end + 10, MAX_ENTRIES + 1);
    assert!(zip_preflight(&bytes).is_err());
    let mut bytes = original;
    put_u32(&mut bytes, central + 24, MAX_ENTRY_BYTES + 1);
    assert!(zip_preflight(&bytes).is_err());
}
#[test]
fn hashed_call_slot_assets_still_require_complete_message_consistency() {
    let (_root, mut store, session, _, _, _) = fixture();
    let result = export_session(&mut store, session).unwrap();
    let original = unzip(&store.read_asset(&result.archive).unwrap());
    let events = bundle_events(&original);
    let index = events
        .iter()
        .position(|e| e.kind == "model.response")
        .unwrap();
    let old = reference(&events[index].payload["call_slots_asset"]).unwrap();
    let slots: Value = decode(&original[&format!("assets/{}", old.sha256)]).unwrap();
    let mut variants = vec![encode(&json!({})).unwrap(), encode(&json!([])).unwrap()];
    for (key, value) in [
        ("index", json!(1)),
        ("provider_tool_id", json!("wrong")),
        ("call_id", json!(Uuid::nil())),
        ("primary_result_event_id", json!("not-a-uuid")),
        ("name", json!("file.read")),
        ("provider_tool_name", json!("file_read")),
        ("raw_arguments", json!("truncated")),
        ("unexpected", json!(true)),
    ] {
        let mut changed = slots.clone();
        changed[0][key] = value;
        variants.push(encode(&changed).unwrap());
    }
    let mut duplicated = slots.clone();
    duplicated.as_array_mut().unwrap().push(slots[0].clone());
    variants.push(encode(&duplicated).unwrap());
    let raw = String::from_utf8(encode(&slots).unwrap()).unwrap();
    variants.push(
        raw.replacen("\"index\":0", "\"index\":0,\"index\":0", 1)
            .into_bytes(),
    );
    for bytes in variants {
        let mut files = original.clone();
        let mut events = events.clone();
        let new = replace_test_asset(&mut files, &old, bytes);
        events[index].payload["call_slots_asset"] = json!(new);
        reseal_events(&mut files, &mut events);
        assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    }
    // Inline and asset forms are exclusive, including an empty inline array.
    let mut files = original.clone();
    let mut events = events;
    events[index].payload["call_slots"] = json!([]);
    reseal_events(&mut files, &mut events);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
}
#[test]
fn permission_mode_is_exported_only_as_recorded_session_metadata() {
    let (_root, mut store, session, _, _, _) = fixture();
    let metadata = store.session_metadata(session).unwrap();
    store
        .apply_session_action(
            session,
            Uuid::new_v4(),
            crate::journal::SessionAction::SetPermissionMode {
                mode: crate::permission::PermissionMode::ReadOnly,
                expected_revision: metadata.revision,
                confirm_dangerous: false,
            },
        )
        .unwrap();
    let result = export_session(&mut store, session).unwrap();
    let bytes = store.read_asset(&result.archive).unwrap();
    let files = unzip(&bytes);
    let state: Value = decode(&files["state.json"]).unwrap();
    assert_eq!(state["session_metadata"]["permission_mode"], "read-only");
    assert_eq!(verify_bundle(&bytes).unwrap()["execution_authority"], false);
}

#[test]
fn forbidden_auto_approval_tools_remain_exportable_audit_only() {
    let (_root, mut store, session, _, _, _) = fixture();
    let snapshot = store
        .events(session, 0, 1000)
        .unwrap()
        .into_iter()
        .find(|event| event.kind == "request.snapshot")
        .unwrap()
        .event_id;
    append(
        &mut store,
        session,
        "model.failed",
        json!({
            "purpose":"auto_approval", "run_id":Uuid::new_v4(), "step_id":Uuid::new_v4(),
            "snapshot_event_id":snapshot, "kind":"protocol",
            "code":"auto_approval_tool_calls_forbidden", "retryable":false,
            "partial_audit_asset":{"sha256":"c".repeat(64),"bytes":123}
        }),
    );
    let exported = export_session(&mut store, session).unwrap();
    let bytes = store.read_asset(&exported.archive).unwrap();
    drop(store);
    assert_eq!(verify_bundle(&bytes).unwrap()["verified"], true);
}

#[test]
fn current_model_payloads_are_strict_but_audit_references_are_not_dependencies() {
    let (_root, mut store, session, _, _, _) = fixture();
    let result = export_session(&mut store, session).unwrap();
    let original = unzip(&store.read_asset(&result.archive).unwrap());
    assert!(!original.contains_key(&format!("assets/{}", "c".repeat(64))));
    for (kind, field, value) in [
        ("model.request.started", "unknown", json!(true)),
        ("model.request.started", "attempt_id", Value::Null),
        ("model.failed", "unknown", json!(true)),
        ("model.failed", "snapshot_event_id", json!(Uuid::nil())),
    ] {
        let mut files = original.clone();
        let mut events = bundle_events(&files);
        let event = events.iter_mut().find(|e| e.kind == kind).unwrap();
        event.payload[field] = value;
        reseal_events(&mut files, &mut events);
        assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    }
    let unknown = json!({"role":"assistant","content":"ok","future_input_asset":{"sha256":"a".repeat(64),"bytes":1}});
    assert!(validate_message(&unknown).is_err());
    let mut files = original.clone();
    let mut events = bundle_events(&files);
    let response = events
        .iter_mut()
        .find(|e| e.kind == "model.response")
        .unwrap();
    let old = reference(&response.payload["message_asset"]).unwrap();
    let mut message: Value = decode(&files[&format!("assets/{}", old.sha256)]).unwrap();
    message["future_input_asset"] = json!({"sha256":"a".repeat(64),"bytes":1});
    response.payload["message_asset"] = json!(replace_test_asset(
        &mut files,
        &old,
        encode(&message).unwrap()
    ));
    reseal_events(&mut files, &mut events);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    // Actual automatic-approval records keep empty slots even for rejected
    // decisions with tool calls; those calls are evidence, not executions.
    message
        .as_object_mut()
        .unwrap()
        .remove("future_input_asset");
    validate_message(&message).unwrap();
    assert!(
        validate_slots(
            &json!({"purpose":"auto_approval","call_slots":[]}),
            &message,
            &|_| panic!("inline approval must not read assets"),
            &mut HashSet::new()
        )
        .is_ok()
    );
}

#[test]
fn tool_wire_aliases_validate_in_call_manifests() {
    for (wire_name, canonical_name) in [
        ("kb_search", "kb.search"),
        ("kb_item_get", "kb.item.get"),
        ("kb_proposal_create", "kb.proposal.create"),
        ("user_question", "user.question"),
        ("web_search", "web.search"),
    ] {
        let payload = json!({
            "purpose":"main",
            "call_slots":[{
                "index":0,
                "provider_tool_id":"kb-call",
                "call_id":Uuid::new_v4(),
                "primary_result_event_id":Uuid::new_v4(),
                "name":canonical_name,
                "provider_tool_name":wire_name,
                "raw_arguments":"{}"
            }]
        });
        let message = json!({
            "role":"assistant",
            "content":null,
            "tool_calls":[{
                "id":"kb-call",
                "type":"function",
                "function":{"name":wire_name,"arguments":"{}"}
            }]
        });
        validate_slots(
            &payload,
            &message,
            &|_| panic!("inline tool slots must not read assets"),
            &mut HashSet::new(),
        )
        .unwrap();
    }
}

#[test]
fn user_question_full_export_and_verify_accept_wire_alias() {
    let (_root, mut store, session, _, _, _) = fixture();
    let snapshot_id = store
        .events(session, 0, 1000)
        .unwrap()
        .iter()
        .rev()
        .find(|event| event.kind == "request.snapshot")
        .unwrap()
        .event_id;
    let raw_arguments = json!({"question":"Continue?","kind":"text"}).to_string();
    let message = json!({
        "role":"assistant","content":null,
        "tool_calls":[{"id":"question-call","type":"function",
            "function":{"name":"user_question","arguments":raw_arguments}}]
    });
    let message_asset = store.put_asset(&encode(&message).unwrap()).unwrap();
    let call = Uuid::new_v4();
    let primary = Uuid::new_v4();
    let slots_asset = store
        .put_asset(
            &encode(
                &json!([{"index":0,"provider_tool_id":"question-call","call_id":call,
                "primary_result_event_id":primary,"name":"user.question",
                "provider_tool_name":"user_question","raw_arguments":raw_arguments}]),
            )
            .unwrap(),
        )
        .unwrap();
    append(
        &mut store,
        session,
        "model.response",
        json!({"run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),
            "snapshot_event_id":snapshot_id,"purpose":"main","message_asset":message_asset,
            "call_slots_asset":slots_asset,"metadata":{}}),
    );
    let outcome = json!({"status":"completed","effect":"none",
        "result":{"code":"answered"},"artifacts":[]});
    let tool_message = json!({"role":"tool","tool_call_id":"question-call",
        "content":outcome.to_string()});
    append(
        &mut store,
        session,
        "tool.result",
        json!({"call_id":call,"primary_result_event_id":primary,
            "provider_tool_id":"question-call","status":"completed","effect":"none",
            "tool_layer_failure":false,"format_error":false,"message":tool_message}),
    );
    let exported = export_session(&mut store, session).unwrap();
    let archive = store.read_asset(&exported.archive).unwrap();
    assert_eq!(verify_bundle(&archive).unwrap()["verified"], true);
}

#[test]
fn terminal_message_assets_artifacts_and_required_union_are_preserved() {
    let (_root, mut store, session, _, _, _) = fixture();
    let snapshot_id = store
        .events(session, 0, 1000)
        .unwrap()
        .iter()
        .rev()
        .find(|e| e.kind == "request.snapshot")
        .unwrap()
        .event_id;
    // These are appended AFTER the final snapshot, so replay alone cannot
    // prove they are complete. User/result/provider strings are never scanned.
    let decoy = json!({"sha256":"d".repeat(64),"bytes":77});
    let user_asset = store
        .put_asset(&encode(&json!({"role":"user","content":decoy.to_string()})).unwrap())
        .unwrap();
    append(
        &mut store,
        session,
        "user.message",
        json!({"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),
        "step_id":Uuid::from_u128(2),"injected_at":NOW,"message_asset":user_asset}),
    );
    let message = json!({"role":"assistant","content":null,"reasoning_content":"terminal reasoning",
        "tool_calls":[{"id":"terminal","type":"function","function":{"name":"file_read","arguments":"{}"}}]});
    let message_asset = store.put_asset(&encode(&message).unwrap()).unwrap();
    let call = Uuid::new_v4();
    let primary = Uuid::new_v4();
    let slots_asset = store.put_asset(&encode(&json!([{"index":0,"provider_tool_id":"terminal","call_id":call,
        "primary_result_event_id":primary,"name":"file.read","provider_tool_name":"file_read","raw_arguments":"{}"}])).unwrap()).unwrap();
    append(
        &mut store,
        session,
        "model.response",
        json!({"run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),
        "snapshot_event_id":snapshot_id,"purpose":"main","message_asset":message_asset,"call_slots_asset":slots_asset,
        "metadata":{"provider_only_asset":decoy}}),
    );
    let artifact = store.put_asset(b"terminal artifact").unwrap();
    let outcome = json!({"status":"completed","effect":"none","result":{"nested_asset":decoy},
        "artifacts":[{"asset":artifact,"media_type":"text/plain"}]});
    let tool_asset = store
        .put_asset(
            &encode(
                &json!({"role":"tool","tool_call_id":"terminal","content":outcome.to_string()}),
            )
            .unwrap(),
        )
        .unwrap();
    append(
        &mut store,
        session,
        "tool.result",
        json!({"call_id":call,"primary_result_event_id":primary,
        "provider_tool_id":"terminal","status":"completed","effect":"none","tool_layer_failure":false,
        "format_error":false,"message_asset":tool_asset}),
    );
    let result = export_session(&mut store, session).unwrap();
    let original = unzip(&store.read_asset(&result.archive).unwrap());
    assert!(!original.contains_key(&format!("assets/{}", "d".repeat(64))));
    for reference in [
        &user_asset,
        &message_asset,
        &slots_asset,
        &tool_asset,
        &artifact,
    ] {
        let name = format!("assets/{}", reference.sha256);
        let mut files = original.clone();
        files.remove(&name);
        assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
        let mut manifest: Manifest = decode(&files["manifest.json"]).unwrap();
        manifest
            .entries
            .iter_mut()
            .find(|e| e.name == name)
            .unwrap()
            .required = false;
        files.insert("manifest.json".into(), encode(&manifest).unwrap());
        assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    }
    let mut deps = Dependencies::new();
    add(&mut deps, &json!(user_asset), false).unwrap();
    add(&mut deps, &json!(user_asset), true).unwrap();
    add(&mut deps, &json!(user_asset), false).unwrap();
    assert!(deps[&user_asset.sha256].1);
    let conflict = json!({"sha256":user_asset.sha256,"bytes":user_asset.bytes + 1});
    assert!(add(&mut deps, &conflict, false).is_err());
}
#[test]
fn export_then_offline_replay_uses_real_dependencies_not_debug_body() {
    let (_root, mut store, session, schemas, debug, thinking) = fixture();
    let result = export_session(&mut store, session).unwrap();
    assert_eq!(result.filename, format!("{session}.zip"));
    let bytes = store.read_asset(&result.archive).unwrap();
    drop(store);
    let verified = verify_bundle(&bytes).unwrap();
    assert_eq!(verified["replay"]["requests"].as_array().unwrap().len(), 2);
    assert_eq!(verified["replay"]["network_called"], false);
    assert_eq!(verified["replay"]["tools_called"], false);
    assert_eq!(verified["execution_authority"], false);
    let mut files = unzip(&bytes);
    files.remove(&format!("assets/{}", debug.sha256));
    let without_debug = verify_bundle(&write_zip(&files).unwrap()).unwrap();
    assert_eq!(without_debug["replay"], verified["replay"]);
    assert!(!without_debug["warnings"].as_array().unwrap().is_empty());
    let system = AssetRef {
        sha256: hash(b"frozen fixture system"),
        bytes: b"frozen fixture system".len() as u64,
    };
    for reference in [&schemas, &thinking, &system] {
        let mut missing = files.clone();
        missing.remove(&format!("assets/{}", reference.sha256));
        assert!(verify_bundle(&write_zip(&missing).unwrap()).is_err());
    }
    let mut missing_manifest = files.clone();
    missing_manifest.remove("manifest.json");
    assert!(verify_bundle(&write_zip(&missing_manifest).unwrap()).is_err());
}
#[test]
fn question_control_events_export_and_offline_replay_without_becoming_model_history() {
    let (_root, mut store, session, _, _, _) = fixture();
    let answered = Uuid::new_v4();
    let closed = Uuid::new_v4();
    for (id, answer) in [(answered, true), (closed, false)] {
        let question = json!({
            "id":id,"session_id":session,"run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),
            "request":{"question":"bundle question","kind":"text","options":[],"allow_text":false,
                "timeout_seconds":30,"deadline_utc":NOW,"run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2)},
            "status":"pending","answer":null,"reason":null,"created_at":NOW,"updated_at":NOW
        });
        append(
            &mut store,
            session,
            "question.requested",
            json!({"question":question}),
        );
        if answer {
            let mut answered_question = question.clone();
            answered_question["status"] = json!("answered");
            answered_question["answer"] = json!({"answer_id":Uuid::new_v4(),
                "answer":{"text":"bundle answer","option_ids":[]},"answered_at":NOW});
            append(
                &mut store,
                session,
                "question.answered",
                json!({"question":answered_question}),
            );
        } else {
            let mut closed_question = question.clone();
            closed_question["status"] = json!("cancelled");
            closed_question["reason"] = json!("user_cancelled");
            append(
                &mut store,
                session,
                "question.closed",
                json!({"question":closed_question}),
            );
        }
    }
    for kind in ["question.requested", "question.answered", "question.closed"] {
        assert_eq!(crate::journal::event_impact(kind), Some("control_evidence"));
    }
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let files = unzip(&built.bytes);
    let events = bundle_events(&files);
    for kind in ["question.requested", "question.answered", "question.closed"] {
        assert!(
            events.iter().any(|event| event.kind == kind),
            "missing exported {kind}"
        );
    }
    let verified = verify_bundle(&built.bytes).unwrap();
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["replay"]["replayable"], true);
    assert_eq!(verified["replay"]["requests"].as_array().unwrap().len(), 2);
    assert_eq!(verified["replay"]["network_called"], false);
    assert_eq!(verified["replay"]["tools_called"], false);
    assert_eq!(verified["execution_authority"], false);
}

#[test]
fn rewritten_journal_and_manifest_cannot_fake_request_projection() {
    let (_root, mut store, session, _, _, _) = fixture();
    let result = export_session(&mut store, session).unwrap();
    let mut files = unzip(&store.read_asset(&result.archive).unwrap());
    let mut events: Vec<JournalEvent> = files["events.jsonl"]
        .split(|b| *b == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| decode(line).unwrap())
        .collect();
    let event = events
        .iter_mut()
        .find(|e| e.kind == "request.snapshot")
        .unwrap();
    event.payload["request_sha256"] = json!("0".repeat(64));
    event.checksum = Some(event_hash(event).unwrap());
    let mut jsonl = Vec::new();
    for event in &events {
        jsonl.extend(encode(event).unwrap());
        jsonl.push(b'\n');
    }
    files.insert("events.jsonl".into(), jsonl);
    remanifest(&mut files);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
}
#[test]
fn archive_limits_paths_unlisted_entries_duplicates_and_schema_are_rejected() {
    let (_root, mut store, session, _, _, _) = fixture();
    let result = export_session(&mut store, session).unwrap();
    let original = unzip(&store.read_asset(&result.archive).unwrap());
    for name in [
        "../escape",
        "/absolute",
        "assets/../escape",
        "C:\\escape",
        "é",
        "assets/",
    ] {
        let mut files = original.clone();
        files.insert(name.into(), b"x".to_vec());
        assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    }
    let mut files = original.clone();
    files.insert(format!("assets/{}", hash(b"extra")), b"extra".to_vec());
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    let mut files = original.clone();
    let mut manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    manifest.version = 3;
    files.insert("manifest.json".into(), encode(&manifest).unwrap());
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    assert!(verify_bundle(&vec![0; MAX_BUNDLE_BYTES + 1]).is_err());
    let mut files = original.clone();
    files.insert("state.json".into(), vec![b' '; MAX_ENTRY_BYTES + 1]);
    assert!(verify_bundle(&write_zip(&files).unwrap()).is_err());
    let mut duplicate = write_zip(&original).unwrap();
    // Same-length central AND local rename; library never gets to deduplicate it.
    let positions: Vec<_> = duplicate
        .windows(12)
        .enumerate()
        .filter_map(|(i, w)| (w == b"events.jsonl").then_some(i))
        .collect();
    for offset in positions {
        duplicate[offset..offset + 12].copy_from_slice(b"session.json");
    }
    assert!(verify_bundle(&duplicate).is_err());
}

#[test]
fn replay_reports_actual_versions_for_empty_single_and_mixed_histories() {
    for versions in [vec![], vec![1], vec![2], vec![1, 2]] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "projection versions")
            .unwrap()
            .id;
        let mut history = Vec::new();
        for version in &versions {
            let (_, _, id) = snapshot_version(&mut store, session, &[], *version);
            history.push(store.event_status(session, id).unwrap().unwrap());
        }
        let direct = crate::runtime::replay_events(session, &history, &|reference| {
            store
                .read_asset(reference)
                .map_err(|_| bad("fixture asset missing"))
        })
        .unwrap();
        let built = build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        let verified = verify_bundle(&built.bytes).unwrap();
        for report in [&direct, &built.replay, &verified["replay"]] {
            assert_eq!(report["replayable"], true);
            assert_eq!(report["projection_versions"], json!(versions));
            let singular = if versions.len() == 1 {
                json!(versions[0])
            } else {
                Value::Null
            };
            assert_eq!(report["projection_version"], singular);
            assert_eq!(
                report["requests"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|r| r["projection_version"].as_u64().unwrap())
                    .collect::<Vec<_>>(),
                versions
            );
            assert!(
                report["requests"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|r| r["matches"] == true)
            );
        }
    }
}

#[test]
fn capability_refusal_export_schema_rejects_forged_failure_combinations() {
    for (name, value) in [
        ("purpose", json!("unknown")),
        ("code", json!("unrecognized")),
        ("kind", json!("transport")),
        ("retryable", json!(true)),
        ("attempt_id", json!(Uuid::new_v4())),
        ("partial_audit_asset", Value::Null),
        ("http_status", json!(500)),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "strict refusal")
            .unwrap()
            .id;
        let (_, _, snapshot) = snapshot(&mut store, session, &[]);
        let audit = store.put_asset(b"audit only").unwrap();
        let mut payload = json!({"purpose":"main","code":"model_tool_calls_forbidden","kind":"protocol","retryable":false,
            "run_id":Uuid::from_u128(1),"step_id":Uuid::from_u128(2),"snapshot_event_id":snapshot,"partial_audit_asset":audit});
        payload[name] = value;
        append(&mut store, session, "model.failed", payload);
        assert!(
            build_export(
                &store,
                session,
                ExportOptions::default(),
                &CancellationToken::new()
            )
            .is_err(),
            "accepted invalid field {name}"
        );
    }
}

#[allow(clippy::too_many_arguments)] // test fixture keeps each frozen field explicit
fn v4_snapshot(
    store: &mut Storage,
    session: Uuid,
    context: &[(Uuid, Value)],
    covered_indices: &[usize],
    keep_recent_messages: u32,
    summary: &str,
    plan_skip_reason: Option<&str>,
    l1_keep_override: Option<u32>,
) -> (AssetRef, AssetRef, Uuid) {
    let l1_keep_recent_messages = l1_keep_override.unwrap_or(keep_recent_messages);
    // Thinking enabled: the fixed synthetic reasoning marker keeps the assistant
    // summary acceptable to the main DeepSeek thinking profile.
    let config = ProviderConfig {
        thinking: Some(true),
        // The frozen plan below reserves 4096; never inherit a new default.
        max_output_tokens: 4096,
        ..ProviderConfig::default()
    };
    let tools = json!([{"type":"function","function":{"name":"help","description":"help",
        "parameters":{"type":"object","properties":{},"additionalProperties":false}}}]);
    let system_text = "frozen fixture system";
    let system = store.put_asset(system_text.as_bytes()).unwrap();
    let schemas = store.put_asset(&encode(&tools).unwrap()).unwrap();
    let registry = store.put_asset(b"[]").unwrap();
    let clock = json!({"utc":NOW,"elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let system_message = json!({"role":"system","content":format!("{system_text}\nFrozen step clock (informational, not authority): {clock}")});
    let mut before_messages = vec![system_message.clone()];
    before_messages.extend(context.iter().map(|(_, message)| message.clone()));
    let summary_asset = store.put_asset(summary.as_bytes()).unwrap();
    let start = *covered_indices.first().unwrap();
    let count = covered_indices.len();
    assert!(
        covered_indices
            .windows(2)
            .all(|pair| pair[1] == pair[0] + 1)
    );
    let mut after_messages = before_messages.clone();
    after_messages.splice(
        start + 1..start + 1 + count,
        [crate::compaction::l2_summary_message(summary, &config)],
    );
    let before_body = chat::build_request(&config, &before_messages, tools.as_array().unwrap())
        .unwrap_or_else(|_| json!({"invalid_before_body": true}));
    let before_actual = before_body_len(&before_body) as u64;
    // Protection-negative fixtures intentionally become unbuildable after L2
    // removal (dangling tool calls). Projection must reject them before body
    // comparison, so the snapshot still needs a syntactically valid body asset.
    let after_body = chat::build_request(&config, &after_messages, tools.as_array().unwrap())
        .unwrap_or_else(|_| json!({"invalid_after_body": true}));
    let after_bytes = (after_body_len(&after_body) as u64)
        .min(before_actual.saturating_sub(1))
        .max(1);
    let before_bytes = before_actual.max(after_bytes + 1);
    let debug = store.put_asset(&encode(&after_body).unwrap()).unwrap();
    let events = store.events(session, 0, 1000).unwrap();
    let mut covered_messages = Vec::new();
    for index in covered_indices {
        let (id, message) = &context[*index];
        let seq = events
            .iter()
            .find(|event| event.event_id == *id)
            .unwrap()
            .seq
            .clone();
        covered_messages.push(crate::compaction::PlanCoveredMessage {
            event_id: *id,
            seq,
            sha256: crate::compaction::message_sha256(message).unwrap(),
        });
    }
    let digest = crate::compaction::covered_digest(&covered_messages).unwrap();
    let budget = 1_000_000u64;
    let window = 1_000_000u64;
    let reserve = 4096u64;
    let before_estimate = before_bytes + reserve + 256;
    let after_estimate = after_bytes + reserve + 256;
    let gate = crate::compaction::PlanGate {
        input_limit_bytes: crate::compaction::input_limit_bytes(budget, window, reserve),
        budget_tokens: budget,
        window_tokens: window,
        output_reserve_tokens: reserve,
        before_body_bytes: before_bytes,
        after_body_bytes: after_bytes,
        before_estimate_tokens: before_estimate,
        after_estimate_tokens: after_estimate,
        estimator: crate::compaction::ESTIMATOR.into(),
        window_fallback: None,
    };
    let mut plan = crate::compaction::Plan {
        version: crate::compaction::PLAN_FORMAT_VERSION_V2,
        created_at: NOW.into(),
        reason: crate::compaction::REASON_BUDGET.into(),
        contract: crate::compaction::PlanContract {
            id: crate::compaction::CONTRACT_ID.into(),
            revision: crate::compaction::CONTRACT_REVISION,
            evidence_status: crate::compaction::CONTRACT_EVIDENCE_STATUS.into(),
        },
        gate: gate.clone(),
        l1: crate::compaction::PlanL1 {
            applied: 0,
            replaced_bytes: 0,
            candidates: 0,
            transforms: Vec::new(),
            skipped: Vec::new(),
        },
        l2: Some(crate::compaction::PlanL2 {
            summary_asset: summary_asset.clone(),
            summary_bytes: summary_asset.bytes,
            summary_estimated_tokens: 10,
            covered: crate::compaction::PlanCovered {
                count: count as u32,
                first_event_id: covered_messages.first().unwrap().event_id,
                last_event_id: covered_messages.last().unwrap().event_id,
                digest,
                messages: covered_messages,
            },
            insertion_index: start as u32,
            keep_recent_messages,
            l1_keep_recent_messages,
            protected_event_ids: Vec::new(),
            before_body_bytes: gate.before_body_bytes,
            after_body_bytes: gate.after_body_bytes,
            before_estimate_tokens: gate.before_estimate_tokens,
            after_estimate_tokens: gate.after_estimate_tokens,
        }),
    };
    if let Some(reason) = plan_skip_reason {
        // Deliberately publishable-looking but invalid: L2 covers an event L1
        // marked recent/unknown protected. Serialize without encode_plan so the
        // defective asset reaches replay/export verification.
        plan.l1.skipped.push(crate::compaction::PlanSkipped {
            target_event_id: plan.l2.as_ref().unwrap().covered.messages[0].event_id,
            reason: reason.into(),
        });
    }
    let plan_bytes = if plan_skip_reason.is_some() || l1_keep_override.is_some() {
        serde_json::to_vec(&plan).unwrap()
    } else {
        crate::compaction::encode_plan(&plan).unwrap()
    };
    let plan_asset = store.put_asset(&plan_bytes).unwrap();
    let payload = json!({
        "projection_version": 4,
        "system_context_version": 1,
        "prompt_asset": store.put_asset(b"original prompt").unwrap(),
        "provider_config": config,
        "run_id": Uuid::from_u128(11),
        "step_id": Uuid::from_u128(12),
        "generation": Uuid::from_u128(13),
        "purpose": "main",
        "input_ids": [],
        "tool_name_mapping": {"help":"help"},
        "system_asset": system,
        "tools_asset": schemas,
        "tool_registry_asset": registry,
        "step_clock": clock,
        "context_event_ids": context.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        "context_plan_asset": plan_asset,
        "context_plan_sha256": crate::compaction::digest(&plan_bytes),
        "context_plan_format_version": 2,
        "context_plan_summary": crate::compaction::plan_summary(&plan),
        "context_estimate_before_tokens": gate.before_estimate_tokens,
        "context_estimate_tokens": gate.after_estimate_tokens,
        "request_sha256": debug.sha256,
        "request_body_asset": debug,
    });
    let event = append(store, session, "request.snapshot", payload);
    (plan_asset, summary_asset, event.event_id)
}

fn before_body_len(body: &Value) -> usize {
    encode(body).unwrap().len()
}
fn after_body_len(body: &Value) -> usize {
    encode(body).unwrap().len()
}
fn replay_store(store: &Storage, session: Uuid) -> Result<Value, RpcError> {
    let history = store.events(session, 0, 1000).unwrap();
    crate::projection::replay_events(session, &history, &|reference| store.read_asset(reference))
}

#[test]
fn v4_l2_plan_replays_exports_and_verifies_summary_and_coverage() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store.create_session(Uuid::new_v4(), "v4").unwrap().id;
    let mut context = Vec::new();
    for (index, content) in ["a".repeat(6000), "b".repeat(1000), "c".repeat(1000)]
        .into_iter()
        .enumerate()
    {
        let message = json!({"role":"user","content":content});
        let event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":message,
                "input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),
                "step_id":Uuid::from_u128(12),"injected_at":NOW}),
        );
        let _ = index;
        context.push((event.event_id, message));
    }
    let (_, summary_asset, snapshot_id) = v4_snapshot(
        &mut store,
        session,
        &context,
        &[0],
        2,
        "short summary",
        None,
        None,
    );
    let replay = replay_store(&store, session).unwrap();
    assert_eq!(replay["replayable"], true);
    assert_eq!(replay["projection_versions"], json!([4]));

    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert_eq!(report["replay"]["projection_versions"], json!([4]));
    let files = unzip(&built.bytes);
    let manifest: Value = decode(&files["manifest.json"]).unwrap();
    assert_eq!(manifest["projection_version"], 4);

    // A summary whose bytes no longer match its frozen ref is rejected.
    let history = store.events(session, 0, 1000).unwrap();
    let bad_read = |reference: &AssetRef| {
        if reference.sha256 == summary_asset.sha256 {
            Ok(b"tampered summary".to_vec())
        } else {
            store.read_asset(reference)
        }
    };
    assert!(
        crate::projection::replay_events(session, &history, &bad_read).is_err(),
        "summary tamper must fail"
    );

    // A covered message whose digest drifted is rejected.
    let mut drifted = history.clone();
    let first = context[0].0;
    for event in &mut drifted {
        if event.event_id == first {
            event.payload["message"]["content"] = json!("drifted");
        }
    }
    assert!(
        crate::projection::replay_events(session, &drifted, &|reference| store
            .read_asset(reference))
        .is_err(),
        "coverage digest drift must fail"
    );

    // The snapshot summary projection cannot disagree with the plan.
    let mut forged = history.clone();
    for event in &mut forged {
        if event.event_id == snapshot_id {
            event.payload["context_plan_summary"]["l2"]["covered"]["count"] = json!(99);
        }
    }
    assert!(
        crate::projection::replay_events(session, &forged, &|reference| store
            .read_asset(reference))
        .is_err(),
        "summary projection mismatch must fail"
    );

    // Replacing the summary asset in an exported bundle fails verification.
    let mut changed = files;
    replace_test_asset(&mut changed, &summary_asset, b"tampered".to_vec());
    assert!(verify_bundle(&write_zip(&changed).unwrap()).is_err());
}

#[test]
fn v4_l2_projection_rejects_recent_pairing_and_unknown_effect_cover() {
    let recent = {
        let root = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store.create_session(Uuid::new_v4(), "recent").unwrap().id;
        let mut context = Vec::new();
        for content in ["one".repeat(2000), "two".repeat(2000), "three".repeat(2000)] {
            let message = json!({"role":"user","content":content});
            let event = append(
                &mut store,
                session,
                "user.message",
                json!({"message":message,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
            );
            context.push((event.event_id, message));
        }
        v4_snapshot(
            &mut store,
            session,
            &context,
            &[2],
            2,
            "recent-cover",
            None,
            None,
        );
        (root, store, session)
    };
    assert!(
        replay_store(&recent.1, recent.2).is_err(),
        "recent-window cover must fail"
    );

    let pairing = {
        let root = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store.create_session(Uuid::new_v4(), "pairing").unwrap().id;
        let mut context = Vec::new();
        let user = json!({"role":"user","content":"first"});
        let user_event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":user,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
        );
        context.push((user_event.event_id, user));
        let assistant = json!({"role":"assistant","content":null,"reasoning_content":"think",
            "tool_calls":[{"id":"provider-call","type":"function","function":{"name":"help","arguments":"{}"}}]});
        let assistant_asset = store.put_asset(&encode(&assistant).unwrap()).unwrap();
        let assistant_event = append(
            &mut store,
            session,
            "model.response",
            json!({"purpose":"main","message_asset":assistant_asset,
                "run_id":Uuid::from_u128(11),"step_id":Uuid::from_u128(12),
                "snapshot_event_id":Uuid::from_u128(12),"call_slots_asset":Uuid::from_u128(13).to_string()}),
        );
        context.push((assistant_event.event_id, assistant));
        let tool =
            json!({"role":"tool","tool_call_id":"provider-call","content":"result".repeat(2000)});
        let tool_event = append(
            &mut store,
            session,
            "tool.result",
            json!({"status":"completed","effect":"read","message":tool,
                "call_id":Uuid::new_v4(),"primary_result_event_id":Uuid::new_v4(),
                "provider_tool_id":"provider-call"}),
        );
        context.push((tool_event.event_id, tool));
        let last = json!({"role":"user","content":"last"});
        let last_event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":last,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
        );
        context.push((last_event.event_id, last));
        // Cover the tool result without its assistant call: pairing is broken.
        v4_snapshot(
            &mut store,
            session,
            &context,
            &[2],
            2,
            "pairing-cover",
            None,
            None,
        );
        (root, store, session)
    };
    assert!(
        replay_store(&pairing.1, pairing.2).is_err(),
        "tool pairing break must fail"
    );

    let resolved = {
        let root = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store.create_session(Uuid::new_v4(), "resolved").unwrap().id;
        let mut context = Vec::new();
        let user = json!({"role":"user","content":"first"});
        let user_event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":user,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
        );
        context.push((user_event.event_id, user));
        let assistant = json!({"role":"assistant","content":null,"reasoning_content":"think",
            "tool_calls":[{"id":"provider-call","type":"function","function":{"name":"help","arguments":"{}"}}]});
        let assistant_asset = store.put_asset(&encode(&assistant).unwrap()).unwrap();
        let assistant_event = append(
            &mut store,
            session,
            "model.response",
            json!({"purpose":"main","message_asset":assistant_asset,
                "run_id":Uuid::from_u128(11),"step_id":Uuid::from_u128(12),
                "snapshot_event_id":Uuid::from_u128(12),"call_slots_asset":Uuid::from_u128(13).to_string()}),
        );
        context.push((assistant_event.event_id, assistant));
        let tool = json!({"role":"tool","tool_call_id":"provider-call","content":"known failed result".repeat(2000)});
        let tool_event = append(
            &mut store,
            session,
            "tool.result",
            json!({"status":"failed","effect":"none","message":tool,
                "call_id":Uuid::new_v4(),"primary_result_event_id":Uuid::new_v4(),
                "provider_tool_id":"provider-call"}),
        );
        context.push((tool_event.event_id, tool));
        for content in ["still recent", "last"] {
            let message = json!({"role":"user","content":content});
            let event = append(
                &mut store,
                session,
                "user.message",
                json!({"message":message,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
            );
            context.push((event.event_id, message));
        }
        v4_snapshot(
            &mut store,
            session,
            &context,
            &[1, 2],
            2,
            "resolved-cover",
            None,
            None,
        );
        (root, store, session, tool_event.event_id)
    };
    let (_, store, session, tool_id) = resolved;
    assert_eq!(replay_store(&store, session).unwrap()["replayable"], true);

    let mut history = store.events(session, 0, 1000).unwrap();
    let result = history.iter_mut().find(|e| e.event_id == tool_id).unwrap();
    result.payload["effect"] = json!("unknown");
    let error = crate::projection::replay_events(session, &history, &|reference| {
        store.read_asset(reference)
    })
    .unwrap_err();
    assert_eq!(
        error.message,
        "L2 coverage includes a protected unknown effect"
    );
}

#[test]
fn assistant_summary_is_accepted_on_thinking_and_non_thinking_profiles() {
    let tools = vec![
        json!({"type":"function","function":{"name":"help","description":"help",
        "parameters":{"type":"object","properties":{},"additionalProperties":false}}}),
    ];
    for thinking in [Some(true), Some(false), None] {
        let config = ProviderConfig {
            thinking,
            ..ProviderConfig::default()
        };
        let messages = vec![
            json!({"role":"system","content":"frozen system"}),
            crate::compaction::l2_summary_message("bounded summary", &config),
        ];
        let body = chat::build_request(&config, &messages, &tools).unwrap();
        let summary = &body["messages"][1];
        assert_eq!(summary["role"], "assistant");
        assert_ne!(summary["role"], "system");
        assert_ne!(summary["role"], "user");
        assert_ne!(summary["role"], "developer");
        assert_eq!(
            summary["reasoning_content"],
            crate::compaction::L2_SYNTHETIC_REASONING
        );
    }
}

#[test]
fn thinking_profile_without_the_fixed_marker_falls_back_explicitly() {
    let config = ProviderConfig {
        thinking: Some(true),
        ..ProviderConfig::default()
    };
    let mut summary = crate::compaction::l2_summary_message("bounded summary", &config);
    summary.as_object_mut().unwrap().remove("reasoning_content");
    let messages = vec![json!({"role":"system","content":"frozen system"}), summary];
    let tools = vec![
        json!({"type":"function","function":{"name":"help","description":"help",
        "parameters":{"type":"object","properties":{},"additionalProperties":false}}}),
    ];
    assert!(
        chat::build_request(&config, &messages, &tools).is_err(),
        "a rejecting provider must fail the attempt, never escalate the channel"
    );
}

#[test]
fn v4_replay_and_export_reject_l2_coverage_of_protective_l1_skips() {
    for reason in [
        crate::compaction::SKIP_RECENT_WINDOW,
        crate::compaction::SKIP_UNKNOWN_EFFECT,
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
        let session = store
            .create_session(Uuid::new_v4(), "invalid-skip")
            .unwrap()
            .id;
        let mut context = Vec::new();
        for content in ["a".repeat(6000), "b".repeat(6000), "c".repeat(6000)] {
            let message = json!({"role":"user","content":content});
            let event = append(
                &mut store,
                session,
                "user.message",
                json!({"message":message,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
            );
            context.push((event.event_id, message));
        }
        v4_snapshot(
            &mut store,
            session,
            &context,
            &[0],
            2,
            "short summary",
            Some(reason),
            None,
        );
        assert!(
            replay_store(&store, session).is_err(),
            "replay must reject {reason} cover"
        );
        assert!(
            build_export(
                &store,
                session,
                ExportOptions::default(),
                &CancellationToken::new(),
            )
            .is_err(),
            "export must not publish {reason} cover"
        );
    }
}

#[test]
fn v4_rejects_coverage_of_an_assistant_tool_call_without_results() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "dangling-call")
        .unwrap()
        .id;
    let mut context = Vec::new();
    let user = json!({"role":"user","content":"first"});
    let user_event = append(
        &mut store,
        session,
        "user.message",
        json!({"message":user,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
    );
    context.push((user_event.event_id, user));
    let assistant = json!({"role":"assistant","content":null,"reasoning_content":"think",
        "tool_calls":[{"id":"provider-call","type":"function","function":{"name":"help","arguments":"{}"}}]});
    let assistant_asset = store.put_asset(&encode(&assistant).unwrap()).unwrap();
    let assistant_event = append(
        &mut store,
        session,
        "model.response",
        json!({"purpose":"main","message_asset":assistant_asset,
            "run_id":Uuid::from_u128(11),"step_id":Uuid::from_u128(12),
            "snapshot_event_id":Uuid::from_u128(12),"call_slots_asset":Uuid::from_u128(13).to_string()}),
    );
    context.push((assistant_event.event_id, assistant));
    for content in ["second", "third"] {
        let message = json!({"role":"user","content":content});
        let event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":message,"input_id":Uuid::new_v4(),"operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),"injected_at":NOW}),
        );
        context.push((event.event_id, message));
    }
    // Cover the assistant request itself; it has no tool result at all.
    v4_snapshot(
        &mut store,
        session,
        &context,
        &[1],
        2,
        "dangling-cover",
        None,
        None,
    );
    assert!(
        replay_store(&store, session).is_err(),
        "a dangling covered tool call must be rejected"
    );
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err()
    );
}

fn ten_message_fixture() -> (tempfile::TempDir, Storage, Uuid, Vec<(Uuid, Value)>) {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "frozen-keep")
        .unwrap()
        .id;
    let mut context = Vec::new();
    for _ in 0..10 {
        let message = json!({"role":"user","content":"a".repeat(6000)});
        let event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":message,"input_id":Uuid::new_v4(),
                "operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),
                "injected_at":NOW}),
        );
        context.push((event.event_id, message));
    }
    (root, store, session, context)
}

#[test]
fn v4_frozen_l1_keep_recent_messages_cannot_be_shrunk_by_l2() {
    // Exact residual: L1 kept 8, L2 claims keep=2 and covers the first 8 of 10.
    // The frozen plan is self-contradictory, so decode/replay/export all reject
    // it instead of silently shrinking the protected recent window.
    {
        let (_root, mut store, session, context) = ten_message_fixture();
        let (plan_asset, _, _) = v4_snapshot(
            &mut store,
            session,
            &context,
            &[0, 1, 2, 3, 4, 5, 6, 7],
            2,
            "frozen-keep-negative",
            None,
            Some(8),
        );
        let plan_bytes = store.read_asset(&plan_asset).unwrap();
        assert!(
            crate::compaction::decode_plan(&plan_bytes).is_err(),
            "l2.keep=2 must not erase a frozen l1 keep of 8"
        );
        assert!(replay_store(&store, session).is_err());
        assert!(
            build_export(
                &store,
                session,
                ExportOptions::default(),
                &CancellationToken::new(),
            )
            .is_err()
        );
    }

    // A structurally valid plan with the frozen L1 keep still cannot cover the
    // recent window: end=4 plus keep=8 exceeds 10 frozen messages.
    {
        let (_root, mut store, session, context) = ten_message_fixture();
        let (plan_asset, _, _) = v4_snapshot(
            &mut store,
            session,
            &context,
            &[0, 1, 2, 3],
            8,
            "frozen-keep-guard",
            None,
            Some(8),
        );
        let plan_bytes = store.read_asset(&plan_asset).unwrap();
        assert!(crate::compaction::decode_plan(&plan_bytes).is_ok());
        assert!(
            replay_store(&store, session).is_err(),
            "projection must use the frozen L1 keep"
        );
        assert!(
            build_export(
                &store,
                session,
                ExportOptions::default(),
                &CancellationToken::new(),
            )
            .is_err()
        );
    }

    // Valid keep>= case: L1 kept 2, L2 keeps 8, covering only the first 2 of 10
    // leaves exactly the protected recent window. Replay and Full export succeed.
    {
        let (_root, mut store, session, context) = ten_message_fixture();
        let (plan_asset, _, _) = v4_snapshot(
            &mut store,
            session,
            &context,
            &[0, 1],
            8,
            "frozen-keep-valid",
            None,
            Some(2),
        );
        let plan_bytes = store.read_asset(&plan_asset).unwrap();
        assert!(crate::compaction::decode_plan(&plan_bytes).is_ok());
        let replay = replay_store(&store, session).unwrap();
        assert_eq!(replay["replayable"], true);
        let built = build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .unwrap();
        let report = verify_bundle(&built.bytes).unwrap();
        assert_eq!(report["verified"], true);
    }
}

fn store_with_context_summary_audit(
    forged_content: bool,
    missing_asset: bool,
    covered_mode: u8,
) -> (tempfile::TempDir, Storage, Uuid) {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "summary-audit")
        .unwrap()
        .id;
    let mut context = Vec::new();
    for content in ["a".repeat(6000), "b".repeat(1000), "c".repeat(1000)] {
        let message = json!({"role":"user","content":content});
        let event = append(
            &mut store,
            session,
            "user.message",
            json!({"message":message,"input_id":Uuid::new_v4(),
                "operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(12),
                "injected_at":NOW}),
        );
        context.push((event.event_id, message));
    }
    let (_, summary_asset, snapshot_id) = v4_snapshot(
        &mut store,
        session,
        &context,
        &[0],
        2,
        "bounded summary",
        None,
        None,
    );
    let audit_asset = if missing_asset {
        crate::journal::AssetRef {
            sha256: "a".repeat(64),
            bytes: 17,
        }
    } else if covered_mode == 3 {
        store
            .put_asset(b"orphan summary without a v4 plan")
            .unwrap()
    } else {
        summary_asset.clone()
    };
    let audit_covered = match covered_mode {
        1 => vec![context[1].0],
        2 => vec![Uuid::new_v4()],
        4 => vec![context[0].0, context[1].0],
        _ => vec![context[0].0],
    };
    let mut payload = json!({
        "run_id": Uuid::from_u128(11),
        "step_id": Uuid::from_u128(12),
        "snapshot_event_id": snapshot_id,
        "purpose": "context_summary",
        "status": "ok",
        "summary_asset": audit_asset.clone(),
        "summary_sha256": audit_asset.sha256,
        "summary_bytes": audit_asset.bytes,
        "covered_event_ids": audit_covered.clone(),
        "covered_count": audit_covered.len(),
        "selection": {"provider_id":"legacy","model_id":"default"},
        "finish_reason": "stop",
        "usage": {"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}
    });
    if forged_content {
        payload["content"] = json!("FORGED SUMMARY BODY");
    }
    append(&mut store, session, "context.summary", payload);
    (root, store, session)
}

#[test]
fn bundle_context_summary_is_asset_only_and_requires_its_asset() {
    let (_root, store, session) = store_with_context_summary_audit(false, false, 0);
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);

    let (_root, store, session) = store_with_context_summary_audit(true, false, 0);
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err(),
        "context.summary must reject an inline content/body field"
    );

    let (_root, store, session) = store_with_context_summary_audit(false, true, 0);
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err(),
        "context.summary must require its summary asset dependency"
    );

    // Same-count replacement with another real history event must still fail:
    // coverage is compared with the plan, not only shape/count.
    let (_root, store, session) = store_with_context_summary_audit(false, false, 1);
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err(),
        "same-count substitute coverage must fail"
    );

    // A non-nil, non-history UUID must fail even with the correct count.
    let (_root, store, session) = store_with_context_summary_audit(false, false, 2);
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err(),
        "nonexistent coverage id must fail"
    );

    // A wrong count is rejected even when every id exists in history.
    let (_root, store, session) = store_with_context_summary_audit(false, false, 4);
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err(),
        "wrong coverage count must fail"
    );

    // status=ok with no matching v4 plan is an unverifiable coverage claim, even
    // when every listed id exists in history.
    let (_root, store, session) = store_with_context_summary_audit(false, false, 3);
    assert!(
        build_export(
            &store,
            session,
            ExportOptions::default(),
            &CancellationToken::new(),
        )
        .is_err(),
        "context.summary without a matching plan must fail"
    );
}

#[test]
fn reminder_and_delivery_full_export_is_verified_and_tamper_evident() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "reminder export")
        .unwrap()
        .id;
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        "bounded plan reminder",
    )
    .unwrap();
    let reminder_id = Uuid::new_v4();
    let source_run = Uuid::new_v4();
    let continuation_run = Uuid::new_v4();
    let reminder_meta = json!({
        "wake_id":Uuid::new_v4(),"event_id":reminder_id,"run_id":continuation_run,
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":source_run,"tasknode_revision":1,"kind":"tasknode",
        "text":"bounded plan reminder","target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let snapshot_id = reminder_snapshot(&mut store, session, &message, &reminder_meta);
    let reminder = match store.append(EventDraft {
        event_id: reminder_id,
        session_id: session,
        kind: "reminder.injected".into(),
        created_at: NOW.into(),
        payload: {
            let mut payload = reminder_meta;
            if let Some(object) = payload.as_object_mut() {
                object.remove("wake_id");
                object.remove("event_id");
                object.remove("run_id");
            }
            payload["message"] = message;
            payload
        },
    }) {
        AppendOutcome::Committed(event) => event,
        _ => panic!("reminder append failed"),
    };
    append(
        &mut store,
        session,
        "injection.delivered",
        json!({
            "source_event_seq":reminder.seq,"message_id":reminder.event_id,
            "target_agent_id":session,"snapshot_event_id":snapshot_id,
            "injected_at":injected,"timezone":"UTC",
            "rendered_content_ref":reminder.event_id,
        }),
    );
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert!(
        report["replay"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );

    let mut missing_created = unzip(&built.bytes);
    let mut events = bundle_events(&missing_created);
    events
        .iter_mut()
        .find(|event| event.kind == "reminder.injected")
        .unwrap()
        .payload
        .as_object_mut()
        .unwrap()
        .remove("created_at");
    reseal_events(&mut missing_created, &mut events);
    assert!(verify_bundle(&write_zip(&missing_created).unwrap()).is_err());

    let mut bad_seq = unzip(&built.bytes);
    let mut events = bundle_events(&bad_seq);
    events
        .iter_mut()
        .find(|event| event.kind == "injection.delivered")
        .unwrap()
        .payload["source_event_seq"] = json!("01");
    reseal_events(&mut bad_seq, &mut events);
    assert!(verify_bundle(&write_zip(&bad_seq).unwrap()).is_err());

    let mut legacy_delivery = unzip(&built.bytes);
    let mut events = bundle_events(&legacy_delivery);
    events
        .iter_mut()
        .find(|event| event.kind == "injection.delivered")
        .unwrap()
        .payload
        .as_object_mut()
        .unwrap()
        .remove("snapshot_event_id");
    reseal_events(&mut legacy_delivery, &mut events);
    assert!(verify_bundle(&write_zip(&legacy_delivery).unwrap()).is_err());

    for field in ["snapshot_event_id", "target_agent_id", "message_id"] {
        let mut tampered = unzip(&built.bytes);
        let mut events = bundle_events(&tampered);
        let delivery = events
            .iter_mut()
            .find(|event| event.kind == "injection.delivered")
            .unwrap();
        delivery.payload[field] = json!(Uuid::new_v4());
        reseal_events(&mut tampered, &mut events);
        assert!(verify_bundle(&write_zip(&tampered).unwrap()).is_err());
    }

    let mut bad_aux = unzip(&built.bytes);
    let mut events = bundle_events(&bad_aux);
    events
        .iter_mut()
        .find(|event| event.kind == "request.snapshot" && event.payload["reminder"].is_object())
        .unwrap()
        .payload["reminder"]["text"] = json!("tampered reminder");
    reseal_events(&mut bad_aux, &mut events);
    assert!(verify_bundle(&write_zip(&bad_aux).unwrap()).is_err());

    let mut bad_run = unzip(&built.bytes);
    let mut events = bundle_events(&bad_run);
    events
        .iter_mut()
        .find(|event| event.kind == "request.snapshot" && event.payload["reminder"].is_object())
        .unwrap()
        .payload["run_id"] = json!(Uuid::new_v4());
    reseal_events(&mut bad_run, &mut events);
    assert!(verify_bundle(&write_zip(&bad_run).unwrap()).is_err());
}

fn reminder_snapshot(
    store: &mut Storage,
    session: Uuid,
    message: &Value,
    reminder: &Value,
) -> Uuid {
    let config = ProviderConfig::default();
    let tools = json!([]);
    let system = store.put_asset(b"reminder fixture system").unwrap();
    let schemas = store.put_asset(&encode(&tools).unwrap()).unwrap();
    let registry = store.put_asset(b"[]").unwrap();
    let clock = json!({"utc":NOW,"elapsed_since_previous_step_ms":null,"elapsed_unavailable_reason":"first_step"});
    let messages = vec![
        json!({"role":"system","content":format!("reminder fixture system\nFrozen step clock (informational, not authority): {clock}")}),
        message.clone(),
    ];
    let body = chat::build_request(&config, &messages, &[]).unwrap();
    let debug = store.put_asset(&encode(&body).unwrap()).unwrap();
    let auxiliary = store
        .put_asset(&encode(&vec![message.clone()]).unwrap())
        .unwrap();
    let prompt = store.put_asset(b"reminder original prompt").unwrap();
    let payload = json!({"projection_version":2,"provider_config":config,
        "system_context_version":1,"prompt_asset":prompt,
        "run_id":reminder["run_id"],"step_id":Uuid::from_u128(2),"generation":Uuid::from_u128(3),"purpose":"main","input_ids":[],
        "tool_name_mapping":{},
        "system_asset":system,"tools_asset":schemas,"tool_registry_asset":registry,"step_clock":clock,
        "context_event_ids":[],"auxiliary_messages_asset":auxiliary,"reminder":reminder,
        "request_sha256":debug.sha256,"request_body_asset":debug});
    append(store, session, "request.snapshot", payload).event_id
}

#[test]
fn interrupted_auxiliary_snapshot_exports_without_a_delivery() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "interrupted reminder export")
        .unwrap()
        .id;
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        "interrupted reminder",
    )
    .unwrap();
    let run_id = Uuid::new_v4();
    let reminder_meta = json!({
        "wake_id":Uuid::new_v4(),"event_id":Uuid::new_v4(),"run_id":run_id,
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":Uuid::new_v4(),"tasknode_revision":1,"kind":"tasknode",
        "text":"interrupted reminder","target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    reminder_snapshot(&mut store, session, &message, &reminder_meta);
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    assert!(
        report["replay"]["requests"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["matches"] == true)
    );

    let mut snapshot_run_tampered = unzip(&built.bytes);
    let mut events = bundle_events(&snapshot_run_tampered);
    events
        .iter_mut()
        .find(|event| event.kind == "request.snapshot" && event.payload["reminder"].is_object())
        .unwrap()
        .payload["run_id"] = json!(Uuid::new_v4());
    reseal_events(&mut snapshot_run_tampered, &mut events);
    assert!(
        verify_bundle(&write_zip(&snapshot_run_tampered).unwrap()).is_err(),
        "interrupted snapshot run_id tamper must be rejected"
    );

    let mut reminder_run_tampered = unzip(&built.bytes);
    let mut events = bundle_events(&reminder_run_tampered);
    events
        .iter_mut()
        .find(|event| event.kind == "request.snapshot" && event.payload["reminder"].is_object())
        .unwrap()
        .payload["reminder"]["run_id"] = json!(Uuid::new_v4());
    reseal_events(&mut reminder_run_tampered, &mut events);
    assert!(
        verify_bundle(&write_zip(&reminder_run_tampered).unwrap()).is_err(),
        "interrupted reminder run_id tamper must be rejected"
    );
}

#[test]
fn duplicate_reminder_delivery_chain_is_rejected() {
    let session = Uuid::new_v4();
    let run = Uuid::new_v4();
    let reminder = Uuid::new_v4();
    let created = "2026-01-01T00:00:00Z";
    let injected = "2026-01-01T00:00:01Z";
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        "duplicate chain reminder",
    )
    .unwrap();
    let common = json!({
        "rule_id":"tasknode.self_stop","trigger":"self_stop",
        "source_turn_id":Uuid::new_v4(),"tasknode_revision":1,"kind":"tasknode",
        "text":"duplicate chain reminder","target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let event = |seq: u64, id: Uuid, kind: &str, payload: Value| JournalEvent {
        schema_version: 2,
        event_id: id,
        session_id: session,
        seq: seq.to_string(),
        kind: kind.into(),
        created_at: NOW.into(),
        payload,
        checksum: None,
    };
    let snapshot = event(
        1,
        Uuid::new_v4(),
        "request.snapshot",
        json!({"purpose":"main","run_id":run,"reminder":{
            "wake_id":Uuid::new_v4(),"event_id":reminder,"run_id":run,
            "rule_id":common["rule_id"],"trigger":common["trigger"],
            "source_turn_id":common["source_turn_id"],"tasknode_revision":1,"kind":"tasknode",
            "text":common["text"],"target_agent_id":session,
            "created_at":created,"injected_at":injected,"timezone":"UTC",
        }}),
    );
    let reminder_event = event(2, reminder, "reminder.injected", {
        let mut value = common.clone();
        value["message"] = message;
        value
    });
    let delivery = event(
        3,
        Uuid::new_v4(),
        "injection.delivered",
        json!({"snapshot_event_id":snapshot.event_id,"message_id":reminder,
            "target_agent_id":session,"source_event_seq":"2","injected_at":injected,
            "timezone":"UTC","rendered_content_ref":reminder}),
    );
    let duplicate = event(
        4,
        Uuid::new_v4(),
        "injection.delivered",
        delivery.payload.clone(),
    );
    let read = |_: &AssetRef| -> Result<Vec<u8>, RpcError> {
        Err(RpcError::new(
            crate::wire::CONFLICT,
            "unexpected asset read",
        ))
    };
    let result = validate_reminder_chains(&[snapshot, reminder_event, delivery, duplicate], &read);
    assert!(result.is_err(), "duplicate delivery must be rejected");
}

#[test]
fn interval_reminder_delivery_export_and_tamper_evidence() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "interval export")
        .unwrap()
        .id;
    let created = "2026-01-01T00:00:00.000000Z";
    let injected = "2026-01-01T00:00:00.100000Z";
    let due = "2026-01-01T00:00:00.000000Z";
    let run = Uuid::new_v4();
    let reminder_id = Uuid::new_v4();
    let message = crate::context::render_harness_message(
        crate::context::HarnessOrigin::SystemReminder,
        created,
        injected,
        "interval export reminder",
    )
    .unwrap();
    let reminder_meta = json!({
        "event_id":reminder_id,"run_id":run,
        "rule_id":"tasknode.interval","trigger":"interval",
        "occurrence_id":due,"due_at":due,"interval_sec":600,
        "source_turn_id":run,"tasknode_revision":1,"kind":"time",
        "text":"interval export reminder","target_agent_id":session,
        "created_at":created,"injected_at":injected,"timezone":"UTC",
    });
    let snapshot_id = reminder_snapshot(&mut store, session, &message, &reminder_meta);
    let reminder = match store.append(EventDraft {
        event_id: reminder_id,
        session_id: session,
        kind: "reminder.injected".into(),
        created_at: NOW.into(),
        payload: {
            let mut payload = reminder_meta;
            if let Some(object) = payload.as_object_mut() {
                object.remove("event_id");
                object.remove("run_id");
            }
            payload["message"] = message;
            payload
        },
    }) {
        AppendOutcome::Committed(event) => event,
        _ => panic!("interval reminder append failed"),
    };
    append(
        &mut store,
        session,
        "injection.delivered",
        json!({
            "source_event_seq":reminder.seq,"message_id":reminder.event_id,
            "target_agent_id":session,"snapshot_event_id":snapshot_id,
            "injected_at":injected,"timezone":"UTC",
            "rendered_content_ref":reminder.event_id,
        }),
    );
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);

    let tamper = |field: &str, value: Value, event_kind: &str, in_reminder: bool| {
        let mut files = unzip(&built.bytes);
        let mut events = bundle_events(&files);
        let event = events
            .iter_mut()
            .find(|event| {
                event.kind == event_kind
                    && (event_kind != "request.snapshot" || event.payload["reminder"].is_object())
            })
            .unwrap();
        if in_reminder {
            event.payload["reminder"][field] = value;
        } else {
            event.payload[field] = value;
        }
        reseal_events(&mut files, &mut events);
        assert!(
            verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "interval {field} tamper must be rejected"
        );
    };
    tamper(
        "source_turn_id",
        json!(Uuid::new_v4()),
        "request.snapshot",
        true,
    );
    tamper("interval_sec", json!(59), "request.snapshot", true);
    tamper(
        "occurrence_id",
        json!("2026-01-01T00:00:02.000000Z"),
        "request.snapshot",
        true,
    );
    tamper("run_id", json!(Uuid::new_v4()), "request.snapshot", false);
    tamper("run_id", json!(Uuid::new_v4()), "request.snapshot", true);
    tamper(
        "rule_id",
        json!("tasknode.self_stop"),
        "request.snapshot",
        true,
    );
    tamper("source_event_seq", json!("0"), "injection.delivered", false);
    tamper(
        "message",
        json!({"role":"user","content":"tampered interval message"}),
        "reminder.injected",
        false,
    );

    let mut duplicate = unzip(&built.bytes);
    let mut events = bundle_events(&duplicate);
    let last_seq = events.last().unwrap().seq.parse::<u64>().unwrap();
    let mut delivery = events
        .iter()
        .find(|event| event.kind == "injection.delivered")
        .unwrap()
        .clone();
    delivery.event_id = Uuid::new_v4();
    delivery.seq = (last_seq + 1).to_string();
    delivery.checksum = None;
    events.push(delivery);
    reseal_events(&mut duplicate, &mut events);
    assert!(
        verify_bundle(&write_zip(&duplicate).unwrap()).is_err(),
        "duplicate interval delivery must be rejected"
    );

    let mut interrupted = unzip(&built.bytes);
    let mut events = bundle_events(&interrupted);
    events.retain(|event| event.kind != "injection.delivered");
    let mut manifest: Value = decode(&interrupted["manifest.json"]).unwrap();
    manifest["event_count"] = json!(events.len());
    manifest["cutoff_seq"] = json!(events.last().unwrap().seq);
    interrupted.insert("manifest.json".into(), encode(&manifest).unwrap());
    reseal_events(&mut interrupted, &mut events);
    let interrupted = write_zip(&interrupted).unwrap();
    let report = verify_bundle(&interrupted).unwrap();
    assert_eq!(report["verified"], true);
    let mut files = unzip(&interrupted);
    let mut events = bundle_events(&files);
    assert!(
        events
            .iter()
            .all(|event| event.kind != "injection.delivered")
    );
    events
        .iter_mut()
        .find(|event| event.kind == "request.snapshot" && event.payload["reminder"].is_object())
        .unwrap()
        .payload["reminder"]["source_turn_id"] = json!(Uuid::new_v4());
    reseal_events(&mut files, &mut events);
    assert!(
        verify_bundle(&write_zip(&files).unwrap()).is_err(),
        "interrupted interval snapshot tamper must be rejected"
    );
}

#[test]
fn team_message_export_rejects_identity_text_time_origin_and_metadata_tamper() {
    let (_root, mut store, session, _, _, _) = fixture();
    let team = Uuid::new_v4();
    let sender = Uuid::new_v4();
    let leader = Uuid::new_v4();
    let message = crate::team::TeamMessage {
        id: Uuid::new_v4(),
        team_id: team,
        member_id: Some(leader),
        sender_member_id: Some(sender),
        recipient_member_id: Some(leader),
        role: "assistant".into(),
        content: "verbatim team source".into(),
        status: "delivered".into(),
        created_at: NOW.into(),
    };
    let rendered = crate::context::render_team_injection(
        &message,
        NOW,
        "2026-01-01T00:00:01Z",
        &message.content,
    )
    .unwrap();
    let original_asset = store.put_asset(message.content.as_bytes()).unwrap();
    let injected_at = rendered.injected_at.clone();
    append(
        &mut store,
        session,
        "user.message",
        json!({
            "input_id":message.id,"operation_id":message.id,"step_id":Uuid::from_u128(2),
            "origin":"team_message","created_at":NOW,"injected_at":injected_at,
            "timezone":"UTC","rendering_version":1,"message":rendered.message,
            "original_content_asset":original_asset,"team_message":rendered.team_message
        }),
    );
    let built = build_mode(&store, session, RedactionMode::Full);
    let report = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    let original = unzip(&built.bytes);
    let tamper = |mutate: &dyn Fn(&mut Value)| {
        let mut files = original.clone();
        let mut events = bundle_events(&files);
        let event = events
            .iter_mut()
            .find(|event| event.kind == "user.message" && event.payload["origin"] == "team_message")
            .unwrap();
        mutate(&mut event.payload);
        reseal_events(&mut files, &mut events);
        assert!(
            crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "tamper was accepted"
        );
    };
    for (field, value) in [
        ("input_id", json!(Uuid::new_v4())),
        ("operation_id", json!(Uuid::new_v4())),
        ("created_at", json!("2026-01-01T00:00:02Z")),
        ("injected_at", json!("2026-01-01T00:00:02Z")),
        ("origin", json!("user")),
        ("original_content", json!("forged original")),
    ] {
        let mut files = original.clone();
        let mut events = bundle_events(&files);
        let event = events
            .iter_mut()
            .find(|event| event.kind == "user.message" && event.payload["origin"] == "team_message")
            .unwrap();
        event.payload[field] = value.clone();
        reseal_events(&mut files, &mut events);
        assert!(
            crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "tamper field {field} was accepted"
        );
    }
    tamper(&|payload| payload["message"]["content"] = json!("forged rendered"));
    tamper(&|payload| {
        payload
            .as_object_mut()
            .unwrap()
            .remove("original_content_asset");
        payload["original_content"] = json!("forged original text");
    });
    tamper(&|payload| payload["team_message"]["source_sha256"] = json!("00"));
    tamper(&|payload| payload["team_message"]["message_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| payload["team_message"]["team_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| payload["team_message"]["sender_member_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| payload["team_message"]["member_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| payload["team_message"]["role"] = json!("user"));
    tamper(&|payload| payload["team_message"]["recipient_member_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| {
        payload.as_object_mut().unwrap().remove("team_message");
    });
    tamper(&|payload| payload["team_message"] = Value::Null);
    tamper(&|payload| {
        payload["team_message"]
            .as_object_mut()
            .unwrap()
            .remove("source_sha256");
    });
    let mut files = original.clone();
    let manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    let name = format!("assets/{}", original_asset.sha256);
    assert!(
        manifest
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
            .required
    );
    files.remove(&name);
    assert!(crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err());
}

#[test]
fn team_completion_export_rejects_legacy_metadata_body_and_asset_tamper() {
    let (_root, mut store, session, _, _, _) = fixture();
    let completion = crate::team::CompletionView {
        id: Uuid::new_v4(),
        member_id: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        task_id: Some(Uuid::new_v4()),
        status: "completed".into(),
        summary: "automatic export answer".into(),
        error_kind: None,
        error_code: None,
        created_at: NOW.into(),
        notice_input_id: None,
    };
    let source =
        crate::team::CompletionNoticeSource::from_completion(Uuid::new_v4(), &completion).unwrap();
    let content = source.notice_content();
    let rendered =
        crate::context::render_completion_injection(&source, NOW, "2026-01-01T00:00:01Z", &content)
            .unwrap();
    let original_asset = store.put_asset(content.as_bytes()).unwrap();
    let injected_at = rendered.injected_at.clone();
    append(
        &mut store,
        session,
        "user.message",
        json!({
            "input_id":source.completion_id,"operation_id":source.completion_id,
            "step_id":Uuid::from_u128(2),"origin":"team_completion","created_at":NOW,
            "injected_at":injected_at,"timezone":"UTC","rendering_version":1,
            "message":rendered.message,"original_content_asset":original_asset,
            "team_completion":rendered.team_completion
        }),
    );
    let built = build_mode(&store, session, RedactionMode::Full);
    let report = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    let original = unzip(&built.bytes);
    let tamper = |mutate: &dyn Fn(&mut Value)| {
        let mut files = original.clone();
        let mut events = bundle_events(&files);
        let event = events
            .iter_mut()
            .find(|event| {
                event.kind == "user.message" && event.payload["origin"] == "team_completion"
            })
            .unwrap();
        mutate(&mut event.payload);
        reseal_events(&mut files, &mut events);
        assert!(
            crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "completion tamper was accepted"
        );
    };
    tamper(&|payload| {
        payload.as_object_mut().unwrap().remove("rendering_version");
        payload.as_object_mut().unwrap().remove("team_completion");
    });
    tamper(&|payload| payload["origin"] = json!("user"));
    tamper(&|payload| payload["team_completion"] = Value::Null);
    tamper(&|payload| {
        payload.as_object_mut().unwrap().remove("team_completion");
    });
    tamper(&|payload| payload["team_completion"]["task_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| payload["team_completion"]["status"] = json!("failed"));
    tamper(&|payload| payload["team_completion"]["source_sha256"] = json!("00"));
    tamper(&|payload| payload["message"]["content"] = json!("forged rendered completion"));
    tamper(&|payload| {
        payload
            .as_object_mut()
            .unwrap()
            .remove("original_content_asset");
        payload["original_content"] = json!("{}");
    });

    let mut files = original.clone();
    let manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    let name = format!("assets/{}", original_asset.sha256);
    assert!(
        manifest
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
            .required
    );
    files.remove(&name);
    assert!(crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err());
}

#[test]
fn manual_completion_export_rejects_cross_origin_body_metadata_and_asset_tamper() {
    let (_root, mut store, session, _, _, _) = fixture();
    let completion = crate::team::CompletionView {
        id: Uuid::new_v4(),
        member_id: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        task_id: Some(Uuid::new_v4()),
        status: "completed".into(),
        summary: "manual export answer".into(),
        error_kind: None,
        error_code: None,
        created_at: NOW.into(),
        notice_input_id: None,
    };
    let source = crate::team::ManualCompletionNoticeSource::from_completion(
        Uuid::new_v4(),
        None,
        1,
        &completion,
    )
    .unwrap();
    let content = source.notice_content();
    let rendered = crate::context::render_manual_completion_injection(
        &source,
        NOW,
        "2026-01-01T00:00:01Z",
        &content,
    )
    .unwrap();
    let original_asset = store.put_asset(content.as_bytes()).unwrap();
    let injected_at = rendered.injected_at.clone();
    append(
        &mut store,
        session,
        "user.message",
        json!({
            "input_id":source.completion_id,"operation_id":source.completion_id,
            "step_id":Uuid::from_u128(2),"origin":"team_manual_completion","created_at":NOW,
            "injected_at":injected_at,"timezone":"UTC","rendering_version":1,
            "message":rendered.message,"original_content_asset":original_asset,
            "team_manual_completion":rendered.team_manual_completion
        }),
    );
    let built = build_mode(&store, session, RedactionMode::Full);
    let report = crate::bundle::verify_bundle(&built.bytes).unwrap();
    assert_eq!(report["verified"], true);
    let original = unzip(&built.bytes);
    let tamper = |mutate: &dyn Fn(&mut Value)| {
        let mut files = original.clone();
        let mut events = bundle_events(&files);
        let event = events
            .iter_mut()
            .find(|event| {
                event.kind == "user.message" && event.payload["origin"] == "team_manual_completion"
            })
            .unwrap();
        mutate(&mut event.payload);
        reseal_events(&mut files, &mut events);
        assert!(
            crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err(),
            "manual completion tamper was accepted"
        );
    };
    tamper(&|payload| {
        payload.as_object_mut().unwrap().remove("rendering_version");
        payload
            .as_object_mut()
            .unwrap()
            .remove("team_manual_completion");
    });
    tamper(&|payload| payload["origin"] = json!("user"));
    tamper(&|payload| payload["team_manual_completion"] = Value::Null);
    tamper(&|payload| {
        payload
            .as_object_mut()
            .unwrap()
            .remove("team_manual_completion");
    });
    tamper(&|payload| payload["team_completion"] = json!({}));
    tamper(&|payload| payload["team_manual_completion"]["task_id"] = json!(Uuid::new_v4()));
    tamper(&|payload| payload["team_manual_completion"]["attempt"] = json!(2));
    tamper(&|payload| payload["team_manual_completion"]["producer"] = json!("automatic"));
    tamper(&|payload| payload["team_manual_completion"]["dispatch_id"] = Value::Null);
    tamper(&|payload| payload["team_manual_completion"]["source_sha256"] = json!("00"));
    tamper(&|payload| payload["message"]["content"] = json!("forged manual completion"));
    tamper(&|payload| {
        payload
            .as_object_mut()
            .unwrap()
            .remove("original_content_asset");
        payload["original_content"] = json!("{}");
    });

    let mut files = original.clone();
    let manifest: Manifest = decode(&files["manifest.json"]).unwrap();
    let name = format!("assets/{}", original_asset.sha256);
    assert!(
        manifest
            .entries
            .iter()
            .find(|entry| entry.name == name)
            .unwrap()
            .required
    );
    files.remove(&name);
    assert!(crate::bundle::verify_bundle(&write_zip(&files).unwrap()).is_err());
}

#[test]
fn background_bounded_audit_and_unknown_reaping_pass_full_export_validation() {
    let (_root, mut store, session, _, _, _) = fixture();
    let oversized = Uuid::new_v4();
    store
        .create_background_job(
            oversized,
            session,
            json!({"call_id":oversized,"name":"job.start"}),
        )
        .unwrap();
    store.mark_background_running(oversized).unwrap();
    store
        .finish_background_job(
            oversized,
            "completed",
            "confirmed",
            None,
            json!({"business_success":true,"spawned":true,"reaped":true,
                "output_complete":true,"scripts":[{"stdout":"\0".repeat(180_000)}],
                "artifacts":[]}),
            false,
        )
        .unwrap();
    let failed = Uuid::new_v4();
    store
        .create_background_job(
            failed,
            session,
            json!({"call_id":failed,"name":"job.start"}),
        )
        .unwrap();
    store.mark_background_running(failed).unwrap();
    store
        .request_background_cancel(failed, "user_cancelled")
        .unwrap();
    store
        .finish_background_job(
            failed,
            "failed",
            "unknown",
            Some("process_reap_timeout"),
            json!({"code":"process_reap_timeout","business_success":false,
                "spawned":true,"reaped":false,"output_complete":false}),
            true,
        )
        .unwrap();

    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let files = unzip(&built.bytes);
    let events = bundle_events(&files);
    let bounded = events
        .iter()
        .find(|event| event.kind == "job.finished" && event.payload["job_id"] == json!(oversized))
        .unwrap();
    assert_eq!(
        bounded.payload["result"]["audit_projection"],
        "bounded_result_v1"
    );
    let unknown = events
        .iter()
        .find(|event| event.kind == "job.finished" && event.payload["job_id"] == json!(failed))
        .unwrap();
    assert_eq!(unknown.payload["status"], "failed");
    assert_eq!(unknown.payload["result"]["reaped"], false);
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
}

#[test]
fn noninteractive_session_full_export_verifies_and_checks_frozen_interactive() {
    let (_root, mut store, _, _, _, _) = fixture();
    let session = store
        .create_session_with_options(Uuid::new_v4(), "noninteractive export", None, false)
        .unwrap()
        .id;
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    let verified = verify_bundle(&built.bytes).unwrap();
    assert_eq!(verified["verified"], true);
    assert_eq!(verified["execution_authority"], false);
    let files = unzip(&built.bytes);
    let info_value: Value = serde_json::from_slice(&files["session.json"]).unwrap();
    assert_eq!(info_value["interactive"], false);
    let history = bundle_events(&files);
    assert_eq!(history[0].payload["session"]["interactive"], false);
    let mut info: SessionInfo = serde_json::from_value(info_value).unwrap();
    info.interactive = true;
    assert!(validate_history(&info, &history, &CancellationToken::new()).is_err());
}

#[test]
fn automatic_title_full_export_verifies_without_rewriting_creation() {
    let (_root, mut store, _, _, _, _) = fixture();
    let session = store
        .create_session_with_title_input(Uuid::new_v4(), None, None, true)
        .unwrap()
        .id;
    append(
        &mut store,
        session,
        crate::storage::TITLE_EVENT,
        json!({"title":"Offline topic"}),
    );
    let built = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(verify_bundle(&built.bytes).unwrap()["verified"], true);
    let files = unzip(&built.bytes);
    let history = bundle_events(&files);
    let mut info: SessionInfo = serde_json::from_slice(&files["session.json"]).unwrap();
    assert_eq!(info.title, "Offline topic");
    assert_eq!(history[0].payload["session"]["title"], "Untitled");
    info.title = "different title".into();
    assert!(validate_history(&info, &history, &CancellationToken::new()).is_err());
}

fn projection_history(kind: &str, version: Option<u64>) -> Vec<JournalEvent> {
    let payload = version.map_or_else(
        || json!({}),
        |version| json!({"projection_version":version}),
    );
    vec![JournalEvent {
        schema_version: 2,
        event_id: Uuid::new_v4(),
        session_id: Uuid::new_v4(),
        seq: "1".into(),
        kind: kind.into(),
        created_at: NOW.into(),
        payload,
        checksum: None,
    }]
}

#[test]
fn manifest_projection_version_refuses_to_downgrade_a_future_schema() {
    for (version, expected) in [(1_u64, 1_u32), (2, 2), (3, 3), (4, 4)] {
        assert_eq!(
            manifest_projection_version(&projection_history("request.snapshot", Some(version)))
                .unwrap(),
            expected
        );
    }
    assert_eq!(
        manifest_projection_version(&projection_history("user.message", None)).unwrap(),
        1
    );
    // Neither a future schema nor a zero/absent one may be silently clamped to
    // v4: that is the guess the manifest projection_version exists to prevent.
    for version in [0_u64, 5, u64::MAX] {
        let error =
            manifest_projection_version(&projection_history("request.snapshot", Some(version)))
                .unwrap_err();
        assert_eq!(error.message, "unsupported projection version");
    }
    // The newest frozen snapshot decides; one future snapshot anywhere in the
    // history fails the whole export closed.
    let mut history = projection_history("request.snapshot", Some(1));
    history.extend(projection_history("request.snapshot", Some(4)));
    history.extend(projection_history("request.snapshot", Some(2)));
    assert_eq!(manifest_projection_version(&history).unwrap(), 4);
    history.extend(projection_history("request.snapshot", Some(5)));
    assert!(manifest_projection_version(&history).is_err());
}

#[test]
fn export_fails_closed_on_a_history_that_freezes_an_unknown_projection_version() {
    let root = tempfile::tempdir().unwrap();
    let mut store = Storage::open(&root.path().join("data"), root.path()).unwrap();
    let session = store
        .create_session(Uuid::new_v4(), "future projection")
        .unwrap()
        .id;
    let user_message = json!({"role":"user","content":"hello future"});
    let user = append(
        &mut store,
        session,
        "user.message",
        json!({"message":user_message,"input_id":Uuid::new_v4(),
            "operation_id":Uuid::new_v4(),"step_id":Uuid::from_u128(2),"injected_at":NOW}),
    );
    snapshot_version(&mut store, session, &[(user.event_id, user_message)], 5);
    assert!(store.events(session, 0, 1000).unwrap().iter().any(|event| {
        event.kind == "request.snapshot" && event.payload["projection_version"] == 5
    }));
    let error = build_export(
        &store,
        session,
        ExportOptions::default(),
        &CancellationToken::new(),
    )
    .expect_err("a v5 history must not export as a v4 manifest");
    assert_eq!(error.message, "unsupported projection version");
}
