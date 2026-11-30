use super::*;

fn question_request(kind: &str) -> Value {
    let choice = kind != "text";
    json!({
        "question":"Which path should I take?",
        "kind":kind,
        "options":if choice { json!([
            {"id":"opt_1","label":"first"},
            {"id":"opt_2","label":"second"},
            {"id":"opt_3","label":"third"}
        ]) } else { json!([]) },
        "allow_text":choice,
        "timeout_seconds":60,
        "deadline_utc":(Utc::now()+chrono::Duration::seconds(60)).to_rfc3339(),
        "run_id":Uuid::nil(),
        "step_id":Uuid::nil()
    })
}

fn active_question(title: &str, kind: &str) -> (TempDir, Storage, Uuid, Uuid, Uuid, Value) {
    let (root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    let session = storage.create_session(Uuid::new_v4(), title).unwrap().id;
    let run = Uuid::new_v4();
    storage.create_run(session, run).unwrap();
    let step = Uuid::new_v4();
    let mut request = question_request(kind);
    request["run_id"] = json!(run);
    request["step_id"] = json!(step);
    (root, storage, session, run, step, request)
}

#[test]
fn question_v19_creation_defaults_legacy_shape_and_migration() {
    let (_root, data, workspace) = setup();
    let mut storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    let default_operation = Uuid::new_v4();
    let default = storage
        .create_session_with_options(default_operation, "default", None, true)
        .unwrap();
    assert!(default.interactive);
    assert!(
        serde_json::to_value(&default)
            .unwrap()
            .get("interactive")
            .is_none()
    );
    let replay = storage
        .create_session_with_options(default_operation, "default", None, true)
        .unwrap();
    same(&default, &replay);
    let noninteractive_operation = Uuid::new_v4();
    let noninteractive = storage
        .create_session_with_options(noninteractive_operation, "noninteractive", None, false)
        .unwrap();
    assert!(!noninteractive.interactive);
    assert_eq!(
        serde_json::to_value(&noninteractive).unwrap()["interactive"],
        false
    );
    assert_eq!(
        storage
            .create_session_with_options(noninteractive_operation, "noninteractive", None, true)
            .unwrap_err()
            .code,
        CONFLICT
    );
    let old_json = serde_json::to_value(&default).unwrap();
    let decoded: SessionInfo = serde_json::from_value(old_json).unwrap();
    assert!(decoded.interactive);

    super::legacy_schema::demote_schema_to(&storage.db, 18,
            "DROP TABLE user_question_answer_operations;
         DROP TABLE user_questions;
         ALTER TABLE sessions DROP COLUMN interactive;
         DROP TABLE retired_operation_ids; DROP TABLE session_retirements; DROP TABLE workspace_bindings; DROP INDEX workspaces_one_active_path; DROP TABLE workspace_actions; ALTER TABLE workspaces DROP COLUMN lifecycle; ALTER TABLE workspaces DROP COLUMN revision; ALTER TABLE inputs DROP COLUMN images_json; DROP TABLE IF EXISTS input_documents; DROP INDEX IF EXISTS inputs_session_id_identity; PRAGMA user_version=18;",
        )
        .unwrap();
    drop(storage);
    let storage = Storage::open(&data, &workspace).unwrap();
    assert_eq!(storage.schema_version(), DATABASE_SCHEMA_VERSION);
    assert!(storage.get_session(default.id).unwrap().interactive);
    assert!(
        storage.get_session(noninteractive.id).unwrap().interactive,
        "all rows in an artificial v18 fixture use the legacy interactive default"
    );
    let indexes: i64 = storage.db.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('user_questions','user_question_answer_operations')",
        [], |row| row.get(0),
    ).unwrap();
    assert_eq!(indexes, 2);
}

#[test]
fn question_answer_normalization_idempotency_and_cross_type_conflicts() {
    let (_root, mut storage, session, run, step, request) =
        active_question("idempotent answers", "multi_choice");
    let question = Uuid::new_v4();
    storage
        .create_question(question, session, run, step, request, "pending")
        .unwrap();
    let creation_operation = storage.operation_for_session(session).unwrap().unwrap().id;
    assert_eq!(
        storage
            .answer_question(
                session,
                question,
                creation_operation,
                json!({"option_ids":["opt_1"]}),
                true,
            )
            .unwrap_err()
            .code,
        CONFLICT,
        "a session creation operation cannot be reused as an answer operation"
    );
    let operation = Uuid::new_v4();
    let first = storage
        .answer_question(
            session,
            question,
            operation,
            json!({"option_ids":["opt_3","opt_1"]}),
            true,
        )
        .unwrap();
    assert_eq!(first.outcome, "answered");
    assert!(!first.replayed);
    assert_eq!(first.question.status, "answered");
    assert_eq!(
        first.question.answer.as_ref().unwrap()["answer"]["option_ids"],
        json!(["opt_1", "opt_3"])
    );
    let answer_id = first.question.answer.as_ref().unwrap()["answer_id"].clone();

    let replay = storage
        .answer_question(
            session,
            question,
            operation,
            json!({"option_ids":["opt_1","opt_3"]}),
            false,
        )
        .unwrap();
    assert_eq!(replay.outcome, "answered");
    assert!(replay.replayed);
    assert_eq!(
        replay.question.answer.as_ref().unwrap()["answer_id"],
        answer_id
    );

    let duplicate = storage
        .answer_question(
            session,
            question,
            Uuid::new_v4(),
            json!({"option_ids":["opt_3","opt_1"]}),
            false,
        )
        .unwrap();
    assert_eq!(duplicate.outcome, "already_answered");
    assert!(!duplicate.replayed);
    assert_eq!(
        duplicate.question.answer.as_ref().unwrap()["answer_id"],
        answer_id
    );
    assert_eq!(
        storage
            .answer_question(
                session,
                question,
                Uuid::new_v4(),
                json!({"option_ids":["opt_2"]}),
                false,
            )
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(
        storage.check_new_operation(operation).unwrap_err().code,
        CONFLICT
    );
    assert_eq!(
        storage
            .answer_question(
                session,
                question,
                Uuid::nil(),
                json!({"option_ids":["opt_1"]}),
                false,
            )
            .unwrap_err()
            .code,
        -32602
    );
    let rows: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM user_question_answer_operations WHERE question_id=?1",
            [question.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        rows, 2,
        "first and same-answer duplicate are stored; conflicting answer is rolled back"
    );
}

#[test]
fn question_text_custom_text_validation_and_noninteractive_late_answer() {
    let (_root, mut storage, session, run, step, mut request) =
        active_question("text answers", "text");
    request["allow_text"] = json!(false);
    let text = Uuid::new_v4();
    storage
        .create_question(text, session, run, step, request.clone(), "needs_input")
        .unwrap();
    let operation = Uuid::new_v4();
    let late = storage
        .answer_question(session, text, operation, json!({"text":"too late"}), false)
        .unwrap();
    assert_eq!(late.outcome, "late");
    assert!(late.question.answer.is_none());
    let replay = storage
        .answer_question(session, text, operation, json!({"text":"too late"}), false)
        .unwrap();
    assert_eq!(replay.outcome, "late");
    assert!(replay.replayed);
    assert_eq!(
        storage
            .answer_question(
                session,
                text,
                operation,
                json!({"text":"changed retry"}),
                false,
            )
            .unwrap_err()
            .code,
        CONFLICT
    );

    let custom =
        normalize_question_answer(&question_request("single_choice"), &json!({"text":"other"}))
            .unwrap();
    assert_eq!(custom, json!({"text":"other","option_ids":[]}));
    for invalid in [
        json!({"text":"both","option_ids":["opt_1"]}),
        json!({"text":" "}),
        json!({"text":"x","unknown":true}),
        json!({"option_ids":["missing"]}),
        json!({"option_ids":["opt_1","opt_1"]}),
        json!({"option_ids":[]}),
    ] {
        assert!(normalize_question_answer(&question_request("single_choice"), &invalid).is_err());
    }
    assert!(
        normalize_question_answer(&question_request("text"), &json!({"text":"line 1\nline 2"}))
            .is_ok()
    );
    assert!(
        normalize_question_answer(&question_request("text"), &json!({"text":"x".repeat(8001)}))
            .is_err()
    );
    assert!(validate_question_request(&json!({"question":" ","kind":"text"})).is_err());
    let mut duplicate_options = question_request("single_choice");
    duplicate_options["options"][1]["label"] = json!("first");
    assert!(validate_question_request(&duplicate_options).is_err());
}

#[test]
fn question_close_is_terminal_and_only_one_pending_is_business_conflict() {
    let (_root, mut storage, session, run, step, request) =
        active_question("close transitions", "single_choice");
    let first = Uuid::new_v4();
    storage
        .create_question(first, session, run, step, request.clone(), "pending")
        .unwrap();
    let second = Uuid::new_v4();
    assert_eq!(
        storage
            .create_question(second, session, run, step, request.clone(), "pending")
            .unwrap_err()
            .code,
        CONFLICT
    );
    assert_eq!(
        storage.schema_version(),
        DATABASE_SCHEMA_VERSION,
        "business conflict does not poison storage"
    );
    let closed = storage
        .close_question(session, first, "cancelled", "user_cancelled")
        .unwrap();
    assert!(closed.changed);
    assert_eq!(closed.question.status, "cancelled");
    assert!(
        !storage
            .close_question(session, first, "expired", "late close")
            .unwrap()
            .changed
    );
    assert_eq!(
        storage.find_question(session, first).unwrap().status,
        "cancelled"
    );
    let late = storage
        .answer_question(
            session,
            first,
            Uuid::new_v4(),
            json!({"text":"discard me"}),
            false,
        )
        .unwrap();
    assert_eq!(late.outcome, "late");
    assert!(late.question.answer.is_none());
    storage
        .create_question(second, session, run, step, request, "pending")
        .unwrap();
    let expired = storage
        .close_question(session, second, "expired", "question_timeout")
        .unwrap();
    assert_eq!(expired.question.status, "expired");
    assert_eq!(storage.list_questions(session, 2).unwrap().len(), 2);
    assert_eq!(storage.list_questions(session, 0).unwrap_err().code, -32602);
}

#[test]
fn question_late_operation_can_retry_only_when_live_and_request_ids_match() {
    let (_root, mut storage, session, run, step, request) =
        active_question("retry late", "single_choice");
    let question = Uuid::new_v4();
    storage
        .create_question(question, session, run, step, request.clone(), "pending")
        .unwrap();
    let operation = Uuid::new_v4();
    let late = storage
        .answer_question(
            session,
            question,
            operation,
            json!({"option_ids":["opt_1"]}),
            false,
        )
        .unwrap();
    assert_eq!(late.outcome, "late");
    let accepted = storage
        .answer_question(
            session,
            question,
            operation,
            json!({"option_ids":["opt_1"]}),
            true,
        )
        .unwrap();
    assert_eq!(accepted.outcome, "answered");
    assert!(!accepted.replayed);
    let answer_id = accepted.question.answer.as_ref().unwrap()["answer_id"].clone();
    let replay = storage
        .answer_question(
            session,
            question,
            operation,
            json!({"option_ids":["opt_1"]}),
            false,
        )
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.outcome, "answered");
    assert_eq!(
        replay.question.answer.as_ref().unwrap()["answer_id"],
        answer_id
    );
    let rows: i64 = storage
        .db
        .query_row(
            "SELECT COUNT(*) FROM user_question_answer_operations WHERE operation_id=?1",
            [operation.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 1);

    let mut mismatched = request;
    mismatched["step_id"] = json!(Uuid::new_v4());
    assert_eq!(
        storage
            .create_question(Uuid::new_v4(), session, run, step, mismatched, "pending")
            .unwrap_err()
            .code,
        -32602
    );
}
