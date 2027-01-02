//! Database opening, schema migration and journal recovery. Check mode and instance locking stay here; no business operation runs during open.
use super::*;

fn table_has_column(tx: &Transaction<'_>, table: &str, column: &str) -> rusqlite::Result<bool> {
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name=?2",
        params![table, column],
        |row| row.get(0),
    )?;
    Ok(count != 0)
}

/// Schema migration only; no filesystem, workspace selection, recovery or execution.
pub(super) fn migrate_schema(db: &mut Connection, version: i64) -> Result<()> {
    migrate_schema_to(db, version, DATABASE_SCHEMA_VERSION)
}

// Build the canonical schema used for validation of older offline stores.
pub(super) fn migrate_schema_to(
    db: &mut Connection,
    version: i64,
    target_version: u32,
) -> Result<()> {
    ensure!(
        (0..=i64::from(DATABASE_SCHEMA_VERSION)).contains(&version),
        "unsupported schema migration version"
    );
    ensure!(
        db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? == version,
        "schema version changed before migration"
    );
    if version == 0 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE workspaces (
                id TEXT PRIMARY KEY NOT NULL,
                canonical_path BLOB UNIQUE NOT NULL
             );
             CREATE TABLE sessions (
                id TEXT PRIMARY KEY NOT NULL,
                workspace_id TEXT NOT NULL REFERENCES workspaces(id),
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
             );
             CREATE INDEX sessions_workspace ON sessions(workspace_id, created_at, id);
             CREATE TABLE operations (
                operation_id TEXT PRIMARY KEY NOT NULL,
                workspace_id TEXT NOT NULL REFERENCES workspaces(id),
                digest TEXT NOT NULL,
                session_id TEXT UNIQUE NOT NULL REFERENCES sessions(id),
                event_id TEXT UNIQUE NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('prepared', 'completed')),
                event_json TEXT NOT NULL
             );
             PRAGMA user_version=1;",
        )?;
        tx.commit()?;
    }
    if version < 2 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE event_index (
                event_id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                seq TEXT NOT NULL, UNIQUE(session_id, seq)
             );
             -- A durable receipt, not a source from which history is reconstructed.
             CREATE TABLE journal_heads (
                session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id),
                seq INTEGER NOT NULL CHECK(seq > 0),
                event_id TEXT NOT NULL, digest TEXT NOT NULL
             );
             CREATE TABLE inputs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL, content TEXT NOT NULL,
                created_at TEXT NOT NULL, consumed_by TEXT
             );
             CREATE INDEX inputs_session ON inputs(session_id, created_at, id);
             CREATE TABLE session_controls (
                session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id),
                user_stopped INTEGER NOT NULL DEFAULT 0 CHECK(user_stopped IN (0,1)),
                budget_exhausted INTEGER NOT NULL DEFAULT 0 CHECK(budget_exhausted IN (0,1)),
                needs_review INTEGER NOT NULL DEFAULT 0 CHECK(needs_review IN (0,1))
             );
             CREATE TABLE runs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                status TEXT NOT NULL CHECK(status IN ('active','waiting_approval','completed','failed','stopped','interrupted','needs_review')),
                reason TEXT, created_at TEXT NOT NULL, finished_at TEXT,
                steps INTEGER NOT NULL DEFAULT 0 CHECK(steps >= 0),
                requests INTEGER NOT NULL DEFAULT 0 CHECK(requests >= 0)
             );
             CREATE UNIQUE INDEX runs_one_unfinished ON runs(session_id)
                WHERE status IN ('active','waiting_approval');
             CREATE TABLE approvals (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                call_id TEXT UNIQUE NOT NULL, request_json TEXT NOT NULL,
                request_digest TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('pending','approved','denied')),
                reason TEXT, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
             );
             PRAGMA user_version=2;"
        )?;
        tx.commit()?;
    }
    if version < 3 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "ALTER TABLE session_controls ADD COLUMN revision INTEGER NOT NULL DEFAULT 0
                CHECK(typeof(revision) = 'integer' AND revision >= 0);
             PRAGMA user_version=3;",
        )?;
        tx.commit()?;
    }
    if version < 4 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "ALTER TABLE inputs ADD COLUMN origin TEXT NOT NULL DEFAULT 'user'
                CHECK(origin IN ('user','operator_verification'));
             CREATE TABLE session_metadata (
                session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id),
                lifecycle TEXT NOT NULL DEFAULT 'active' CHECK(lifecycle IN ('active','archived','deleted')),
                selection_json TEXT, system_prompt TEXT,
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0)
             );
             INSERT INTO session_metadata(session_id) SELECT id FROM sessions;
             CREATE TABLE business_audits (
                operation_id TEXT PRIMARY KEY NOT NULL,
                workspace_id TEXT NOT NULL REFERENCES workspaces(id),
                session_id TEXT NOT NULL REFERENCES sessions(id),
                kind TEXT NOT NULL CHECK(kind IN ('session_action','verification')),
                call_id TEXT, event_id TEXT UNIQUE NOT NULL,
                result_json TEXT NOT NULL, draft_json TEXT NOT NULL,
                state TEXT NOT NULL CHECK(state IN ('prepared','completed')),
                UNIQUE(session_id,call_id)
             );
             CREATE TABLE verification_aliases (
                operation_id TEXT PRIMARY KEY NOT NULL,
                canonical_operation_id TEXT NOT NULL REFERENCES business_audits(operation_id)
             );
             PRAGMA user_version=4;"
        )?;
        tx.commit()?;
    }
    if version < 5 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE teams (
                id TEXT PRIMARY KEY NOT NULL,
                root_session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id),
                leader_member_id TEXT NOT NULL,
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                created_at TEXT NOT NULL
             );
             CREATE TABLE team_members (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                name TEXT NOT NULL,
                role TEXT NOT NULL CHECK(role IN ('leader','member')),
                model_selection_json TEXT,
                status TEXT NOT NULL CHECK(status IN ('active','stopped')),
                context TEXT NOT NULL DEFAULT '',
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(team_id,name)
             );
             CREATE INDEX team_members_team ON team_members(team_id, created_at, id);
             CREATE TABLE team_messages (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT REFERENCES team_members(id),
                sender_member_id TEXT REFERENCES team_members(id),
                recipient_member_id TEXT REFERENCES team_members(id),
                role TEXT NOT NULL CHECK(role IN ('user','assistant','system')),
                content TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('queued','delivered','failed','pending')),
                created_at TEXT NOT NULL
             );
             CREATE INDEX team_messages_context ON team_messages(team_id, member_id, created_at, id);
             CREATE TABLE team_tasks (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                subject TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL CHECK(status IN ('pending','in_progress','completed','blocked','cancelled')),
                owner_member_id TEXT REFERENCES team_members(id),
                write_scopes_json TEXT NOT NULL DEFAULT '[]',
                priority INTEGER NOT NULL DEFAULT 0,
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
             );
             CREATE INDEX team_tasks_board ON team_tasks(team_id, created_at, id);
             CREATE TABLE team_task_dependencies (
                task_id TEXT NOT NULL REFERENCES team_tasks(id),
                blocked_by_task_id TEXT NOT NULL REFERENCES team_tasks(id),
                PRIMARY KEY(task_id, blocked_by_task_id),
                CHECK(task_id <> blocked_by_task_id)
             );
             CREATE TABLE board_entries (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                key TEXT NOT NULL,
                text TEXT,
                relative_link TEXT,
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                created_by TEXT REFERENCES team_members(id),
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                UNIQUE(team_id,key),
                CHECK((text IS NULL) <> (relative_link IS NULL))
             );
             CREATE INDEX board_entries_team ON board_entries(team_id, key);
             CREATE TABLE board_history (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                entry_key TEXT NOT NULL,
                revision INTEGER NOT NULL,
                text TEXT,
                relative_link TEXT,
                actor_member_id TEXT REFERENCES team_members(id),
                operation TEXT NOT NULL CHECK(operation IN ('created','updated')),
                created_at TEXT NOT NULL
             );
             CREATE INDEX board_history_team ON board_history(team_id, entry_key, revision);
             CREATE TABLE board_locks (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                entry_key TEXT NOT NULL,
                mode TEXT NOT NULL CHECK(mode IN ('write')),
                lock_token TEXT NOT NULL UNIQUE,
                owner_member_id TEXT REFERENCES team_members(id),
                expires_at TEXT NOT NULL,
                created_at TEXT NOT NULL
             );
             CREATE UNIQUE INDEX board_one_write_lock ON board_locks(team_id, entry_key) WHERE mode='write';
             CREATE TABLE session_plans (
                session_id TEXT PRIMARY KEY NOT NULL REFERENCES sessions(id),
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0)
             );
             CREATE TABLE plan_items (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                title TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('pending','in_progress','done','blocked')),
                depends_on_json TEXT NOT NULL DEFAULT '[]',
                revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                order_index INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
             );
             CREATE INDEX plan_items_session ON plan_items(session_id, order_index, id);
             CREATE TABLE team_member_runs (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                status TEXT NOT NULL CHECK(status IN ('running','completed','failed')),
                selection_json TEXT,
                input TEXT NOT NULL,
                output TEXT,
                finish_reason TEXT,
                usage_json TEXT,
                error_kind TEXT,
                error_code TEXT,
                http_status INTEGER,
                user_message_id TEXT NOT NULL REFERENCES team_messages(id),
                assistant_message_id TEXT REFERENCES team_messages(id),
                created_at TEXT NOT NULL,
                finished_at TEXT
             );
             CREATE INDEX team_member_runs_member ON team_member_runs(team_id, member_id, created_at, id);
             CREATE UNIQUE INDEX team_member_one_running ON team_member_runs(team_id, member_id) WHERE status='running';
             PRAGMA user_version=5;",
        )?;
        tx.commit()?;
    }
    if version < 6 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "ALTER TABLE session_plans ADD COLUMN reminder_interval_sec INTEGER NOT NULL DEFAULT 600;
             ALTER TABLE session_plans ADD COLUMN last_reminded_at TEXT;
             ALTER TABLE session_plans ADD COLUMN last_checked_turn_id TEXT;
             ALTER TABLE plan_items ADD COLUMN detail TEXT NOT NULL DEFAULT '';
             ALTER TABLE plan_items ADD COLUMN blocked_reason TEXT;
             ALTER TABLE plan_items ADD COLUMN waiting_for TEXT;
             ALTER TABLE plan_items ADD COLUMN unblock_condition TEXT;
             ALTER TABLE plan_items ADD COLUMN completed_at TEXT;
             CREATE TABLE tasknode_wakes (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                source_turn_id TEXT NOT NULL,
                trigger TEXT NOT NULL CHECK(trigger IN ('self_stop')),
                status TEXT NOT NULL CHECK(status IN ('pending','claimed','delivered','cancelled')),
                plan_revision INTEGER NOT NULL CHECK(typeof(plan_revision)='integer' AND plan_revision>=0),
                steps_used INTEGER NOT NULL CHECK(steps_used>=0),
                requests_used INTEGER NOT NULL CHECK(requests_used>=0),
                tools_used INTEGER NOT NULL CHECK(tools_used>=0),
                active_ms INTEGER NOT NULL CHECK(active_ms>=0),
                event_id TEXT UNIQUE,
                claimed_run_id TEXT,
                cancel_reason TEXT,
                created_at TEXT NOT NULL,
                claimed_at TEXT,
                lease_until TEXT,
                delivered_at TEXT,
                UNIQUE(session_id, source_turn_id, trigger)
             );
             CREATE INDEX tasknode_wakes_pending ON tasknode_wakes(session_id,status,created_at);
             CREATE TABLE tasknode_reminder_occurrences (
                session_id TEXT NOT NULL REFERENCES sessions(id),
                rule_id TEXT NOT NULL,
                occurrence_id TEXT NOT NULL,
                due_at TEXT NOT NULL,
                plan_revision INTEGER NOT NULL CHECK(typeof(plan_revision)='integer' AND plan_revision>=0),
                status TEXT NOT NULL CHECK(status IN ('pending','claimed','delivered','cancelled')),
                event_id TEXT UNIQUE,
                created_at TEXT NOT NULL,
                claimed_at TEXT,
                lease_until TEXT,
                delivered_at TEXT,
                PRIMARY KEY(session_id, rule_id, occurrence_id)
             );
             CREATE INDEX tasknode_reminder_occurrences_due
                ON tasknode_reminder_occurrences(session_id,status,due_at);
             PRAGMA user_version=6;",
        )?;
        // An upgraded plan with any unfinished node already has a reminder
        // baseline; this prevents an immediate reminder after migration. A
        // fresh plan has no rows here and is initialized on first actionable set.
        tx.execute(
            "UPDATE session_plans SET last_reminded_at=?1
             WHERE last_reminded_at IS NULL
               AND EXISTS(SELECT 1 FROM plan_items
                          WHERE plan_items.session_id=session_plans.session_id
                            AND status <> 'done')",
            params![now_timestamp()],
        )?;
        tx.commit()?;
    }
    if version < 7 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "ALTER TABLE tasknode_reminder_occurrences
                ADD COLUMN interval_sec INTEGER NOT NULL DEFAULT 600
                CHECK(typeof(interval_sec)='integer'
                      AND interval_sec BETWEEN 60 AND 86400);
             PRAGMA user_version=7;",
        )?;
        tx.commit()?;
    }
    if version < 8 {
        let tx = db.transaction()?;
        tx.execute_batch("PRAGMA user_version=8;")?;
        tx.commit()?;
    }
    if version < 9 {
        let tx = db.transaction()?;
        tx.execute_batch("PRAGMA user_version=9;")?;
        tx.commit()?;
    }
    if version < 10 {
        let tx = db.transaction()?;
        let additions: [(&str, &str, &str); 10] = [
            (
                "team_tasks",
                "assignment_mode",
                "ALTER TABLE team_tasks ADD COLUMN assignment_mode TEXT NOT NULL DEFAULT 'manual'
                CHECK(assignment_mode IN ('auto','manual'));",
            ),
            (
                "team_member_runs",
                "task_id",
                "ALTER TABLE team_member_runs ADD COLUMN task_id TEXT;",
            ),
            (
                "team_member_runs",
                "dispatch_id",
                "ALTER TABLE team_member_runs ADD COLUMN dispatch_id TEXT;",
            ),
            (
                "team_member_runs",
                "attempt",
                "ALTER TABLE team_member_runs ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1;",
            ),
            (
                "team_member_runs",
                "late_outcome",
                "ALTER TABLE team_member_runs ADD COLUMN late_outcome TEXT;",
            ),
            (
                "team_member_runs",
                "late_output",
                "ALTER TABLE team_member_runs ADD COLUMN late_output TEXT
                CHECK(late_output IS NULL OR length(late_output)<=262144);",
            ),
            (
                "team_member_runs",
                "late_finish_reason",
                "ALTER TABLE team_member_runs ADD COLUMN late_finish_reason TEXT;",
            ),
            (
                "team_member_runs",
                "late_error_kind",
                "ALTER TABLE team_member_runs ADD COLUMN late_error_kind TEXT;",
            ),
            (
                "team_member_runs",
                "late_error_code",
                "ALTER TABLE team_member_runs ADD COLUMN late_error_code TEXT;",
            ),
            (
                "team_member_runs",
                "late_at",
                "ALTER TABLE team_member_runs ADD COLUMN late_at TEXT;",
            ),
        ];
        for (table, column, sql) in additions {
            if !table_has_column(&tx, table, column)? {
                tx.execute_batch(sql)?;
            }
        }
        tx.execute_batch(
            "CREATE INDEX IF NOT EXISTS team_tasks_assignment_queue
                ON team_tasks(team_id,status,assignment_mode,priority,created_at,id)
                WHERE status='pending' AND owner_member_id IS NULL;
             CREATE INDEX IF NOT EXISTS team_member_runs_task
                ON team_member_runs(team_id,task_id,created_at,id);
             CREATE UNIQUE INDEX IF NOT EXISTS team_member_runs_dispatch
                ON team_member_runs(team_id,dispatch_id)
                WHERE dispatch_id IS NOT NULL;
             CREATE TABLE IF NOT EXISTS team_task_dispatches (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                task_id TEXT NOT NULL REFERENCES team_tasks(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                run_id TEXT NOT NULL UNIQUE REFERENCES team_member_runs(id),
                status TEXT NOT NULL CHECK(status IN
                    ('dispatched','running','completed','failed','cancelled','orphaned')),
                process_epoch TEXT NOT NULL,
                owner_generation INTEGER NOT NULL CHECK(typeof(owner_generation)='integer' AND owner_generation>=0),
                attempt INTEGER NOT NULL DEFAULT 1 CHECK(typeof(attempt)='integer' AND attempt>=1),
                lease_deadline TEXT,
                heartbeat_at TEXT,
                checkpoint_ref TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                finished_at TEXT
             );
             CREATE UNIQUE INDEX IF NOT EXISTS team_dispatch_one_active_member
                ON team_task_dispatches(team_id,member_id)
                WHERE status IN ('dispatched','running');
             CREATE UNIQUE INDEX IF NOT EXISTS team_dispatch_one_active_task
                ON team_task_dispatches(team_id,task_id)
                WHERE status IN ('dispatched','running');
             CREATE INDEX IF NOT EXISTS team_dispatch_team_status
                ON team_task_dispatches(team_id,status,created_at,id);
             CREATE TABLE IF NOT EXISTS team_completions (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                run_id TEXT NOT NULL REFERENCES team_member_runs(id),
                task_id TEXT REFERENCES team_tasks(id),
                status TEXT NOT NULL CHECK(status IN ('completed','failed','stopped','orphaned')),
                summary TEXT NOT NULL CHECK(length(summary)<=8192),
                error_kind TEXT,
                error_code TEXT,
                created_at TEXT NOT NULL,
                UNIQUE(member_id,run_id)
             );
             CREATE INDEX IF NOT EXISTS team_completions_team_created
                ON team_completions(team_id,created_at DESC,id);
             PRAGMA user_version=10;",
        )?;
        tx.commit()?;
    }
    if version < 11 {
        let tx = db.transaction()?;
        tx.execute_batch("PRAGMA user_version=11;")?;
        tx.commit()?;
    }
    if version < 12 {
        let tx = db.transaction()?;
        let additions: [(&str, &str, &str); 7] = [
            (
                "team_tasks",
                "tools",
                "ALTER TABLE team_tasks ADD COLUMN tools INTEGER NOT NULL DEFAULT 0
                CHECK(tools IN (0,1));",
            ),
            (
                "team_member_runs",
                "tools",
                "ALTER TABLE team_member_runs ADD COLUMN tools INTEGER NOT NULL DEFAULT 0
                CHECK(tools IN (0,1));",
            ),
            (
                "team_member_runs",
                "steps_used",
                "ALTER TABLE team_member_runs ADD COLUMN steps_used INTEGER NOT NULL DEFAULT 0
                CHECK(steps_used >= 0);",
            ),
            (
                "team_member_runs",
                "requests_used",
                "ALTER TABLE team_member_runs ADD COLUMN requests_used INTEGER NOT NULL DEFAULT 0
                CHECK(requests_used >= 0);",
            ),
            (
                "team_member_runs",
                "tools_used",
                "ALTER TABLE team_member_runs ADD COLUMN tools_used INTEGER NOT NULL DEFAULT 0
                CHECK(tools_used >= 0);",
            ),
            (
                "team_member_runs",
                "active_ms",
                "ALTER TABLE team_member_runs ADD COLUMN active_ms INTEGER NOT NULL DEFAULT 0
                CHECK(active_ms >= 0);",
            ),
            (
                "team_member_runs",
                "limits_json",
                "ALTER TABLE team_member_runs ADD COLUMN limits_json TEXT;",
            ),
        ];
        for (table, column, sql) in additions {
            if !table_has_column(&tx, table, column)? {
                tx.execute_batch(sql)?;
            }
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS team_member_steps (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                run_id TEXT NOT NULL REFERENCES team_member_runs(id),
                step_index INTEGER NOT NULL CHECK(step_index >= 1),
                request_json TEXT NOT NULL,
                request_sha256 TEXT NOT NULL CHECK(length(request_sha256)=64),
                model_selection_json TEXT NOT NULL,
                tools_json TEXT NOT NULL,
                response_json TEXT,
                finish_reason TEXT,
                usage_json TEXT,
                error_kind TEXT,
                error_code TEXT,
                http_status INTEGER,
                created_at TEXT NOT NULL,
                completed_at TEXT,
                UNIQUE(run_id, step_index)
             );
             CREATE INDEX IF NOT EXISTS team_member_steps_run
                ON team_member_steps(team_id, run_id, step_index);
             CREATE INDEX IF NOT EXISTS team_member_steps_member
                ON team_member_steps(team_id, member_id, created_at, id);
             CREATE TABLE IF NOT EXISTS team_member_tool_calls (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                run_id TEXT NOT NULL REFERENCES team_member_runs(id),
                step_index INTEGER NOT NULL CHECK(step_index >= 1),
                provider_tool_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                arguments_raw TEXT NOT NULL,
                plan_hash TEXT,
                risk TEXT CHECK(risk IS NULL OR risk IN ('allow','ask','manual')),
                status TEXT NOT NULL CHECK(status IN
                    ('intent','prepared','started','result','unknown','interrupted','denied')),
                effect TEXT CHECK(effect IS NULL OR effect IN ('none','read','unknown')),
                result_json TEXT,
                counted INTEGER NOT NULL DEFAULT 1 CHECK(counted IN (0,1)),
                format_error INTEGER NOT NULL DEFAULT 0 CHECK(format_error IN (0,1)),
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT,
                UNIQUE(run_id, step_index, id)
             );
             CREATE INDEX IF NOT EXISTS team_member_tool_calls_run
                ON team_member_tool_calls(team_id, run_id, step_index, created_at, id);
             CREATE INDEX IF NOT EXISTS team_member_tool_calls_member
                ON team_member_tool_calls(team_id, member_id, created_at, id);
             PRAGMA user_version=12;",
        )?;
        tx.commit()?;
    }
    if version < 13 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE inputs_v13 (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification','team_message'))
             );
             INSERT INTO inputs_v13(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin FROM inputs;
             DROP TABLE inputs;
             ALTER TABLE inputs_v13 RENAME TO inputs;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             PRAGMA user_version=13;",
        )?;
        tx.commit()?;
    }
    if version < 14 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE inputs_v14 (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification','team_message','team_completion'))
             );
             INSERT INTO inputs_v14(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin FROM inputs;
             DROP TABLE inputs;
             ALTER TABLE inputs_v14 RENAME TO inputs;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             PRAGMA user_version=14;",
        )?;
        tx.commit()?;
    }
    if version < 15 {
        let tx = db.transaction()?;
        tx.execute_batch(
            "CREATE TABLE inputs_v15 (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                operation_id TEXT UNIQUE NOT NULL,
                content TEXT NOT NULL,
                created_at TEXT NOT NULL,
                consumed_by TEXT,
                origin TEXT NOT NULL DEFAULT 'user'
                    CHECK(origin IN ('user','operator_verification','team_message','team_completion','team_manual_completion'))
             );
             INSERT INTO inputs_v15(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin)
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin FROM inputs;
             DROP TABLE inputs;
             ALTER TABLE inputs_v15 RENAME TO inputs;
             CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
             PRAGMA user_version=15;",
        )?;
        tx.commit()?;
    }
    // Early v12 development databases could already carry user_version=12
    // without the later counted evidence column. Add it even when the
    // version-gated migration above does not run; legacy rows were counted.
    let tx = db.transaction()?;
    let tool_table_exists: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master
         WHERE type='table' AND name='team_member_tool_calls')",
        [],
        |row| row.get(0),
    )?;
    if tool_table_exists == 1 && !table_has_column(&tx, "team_member_tool_calls", "counted")? {
        tx.execute_batch(
            "ALTER TABLE team_member_tool_calls
             ADD COLUMN counted INTEGER NOT NULL DEFAULT 1 CHECK(counted IN (0,1));",
        )?;
    }
    tx.commit()?;
    // v16 is one-way and rebuilds exactly one table after the counted
    // repair above, so early v12 databases already have every column. The
    // transaction embeds CREATE/INSERT/DROP/RENAME and both indexes; any
    // failure rolls the whole migration back to v15 with no _v16 debris.
    if version < 16 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE team_member_tool_calls_v16 (
                id TEXT PRIMARY KEY NOT NULL,
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                run_id TEXT NOT NULL REFERENCES team_member_runs(id),
                step_index INTEGER NOT NULL CHECK(step_index >= 1),
                provider_tool_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                arguments_raw TEXT NOT NULL,
                plan_hash TEXT,
                risk TEXT CHECK(risk IS NULL OR risk IN ('allow','ask','manual')),
                status TEXT NOT NULL CHECK(status IN
                    ('intent','prepared','started','result','unknown','interrupted','denied')),
                effect TEXT CHECK(effect IS NULL OR effect IN ('none','read','unknown','confirmed')),
                result_json TEXT,
                counted INTEGER NOT NULL DEFAULT 1 CHECK(counted IN (0,1)),
                format_error INTEGER NOT NULL DEFAULT 0 CHECK(format_error IN (0,1)),
                created_at TEXT NOT NULL,
                started_at TEXT,
                finished_at TEXT,
                UNIQUE(run_id, step_index, id)
             );
             INSERT INTO team_member_tool_calls_v16 (
                rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                counted,format_error,created_at,started_at,finished_at
             )
             SELECT rowid,id,team_id,member_id,run_id,step_index,provider_tool_id,
                tool_name,arguments_raw,plan_hash,risk,status,effect,result_json,
                counted,format_error,created_at,started_at,finished_at
             FROM team_member_tool_calls;
             DROP TABLE team_member_tool_calls;
             ALTER TABLE team_member_tool_calls_v16 RENAME TO team_member_tool_calls;
             CREATE INDEX team_member_tool_calls_run
                ON team_member_tool_calls(team_id, run_id, step_index, created_at, id);
             CREATE INDEX team_member_tool_calls_member
                ON team_member_tool_calls(team_id, member_id, created_at, id);
             PRAGMA user_version=16;",
        )?;
        tx.commit()?;
    }
    // v17 adds the session prompt inheritance mode without changing the
    // existing prompt body or any historical override/default-inherit row.
    if version < 17 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(&tx, "session_metadata", "prompt_mode")? {
            tx.execute_batch(
                "ALTER TABLE session_metadata ADD COLUMN prompt_mode TEXT NOT NULL DEFAULT 'override'
                    CHECK(prompt_mode IN ('override','append'));",
            )?;
        }
        tx.execute_batch("PRAGMA user_version=17;")?;
        tx.commit()?;
    }
    if version < 18 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS background_jobs (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                status TEXT NOT NULL CHECK(status IN ('starting','running','cancelling','completed','failed','cancelled','interrupted')),
                effect TEXT NOT NULL CHECK(effect IN ('none','unknown','confirmed')),
                reason TEXT,
                output_bytes INTEGER NOT NULL DEFAULT 0 CHECK(output_bytes >= 0),
                output_truncated INTEGER NOT NULL DEFAULT 0 CHECK(output_truncated IN (0,1)),
                created_at TEXT NOT NULL,
                request_json TEXT NOT NULL,
                result_json TEXT,
                updated_at TEXT NOT NULL,
                finished_at TEXT
             );
             CREATE INDEX IF NOT EXISTS background_jobs_session ON background_jobs(session_id, created_at, id);
             CREATE TABLE IF NOT EXISTS background_job_output (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                job_id TEXT NOT NULL REFERENCES background_jobs(id),
                stream TEXT NOT NULL CHECK(stream IN ('stdout','stderr')),
                offset INTEGER NOT NULL CHECK(offset >= 0),
                bytes BLOB NOT NULL CHECK(LENGTH(bytes) > 0 AND LENGTH(bytes) <= 8192),
                created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS background_job_output_job ON background_job_output(job_id, seq);
             PRAGMA user_version=18;",
        )?;
        tx.commit()?;
    }
    if version < 19 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(&tx, "sessions", "interactive")? {
            tx.execute_batch(
                "ALTER TABLE sessions ADD COLUMN interactive INTEGER NOT NULL DEFAULT 1
                    CHECK(interactive IN (0,1));",
            )?;
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS user_questions (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                run_id TEXT NOT NULL REFERENCES runs(id),
                step_id TEXT NOT NULL,
                request_json TEXT NOT NULL,
                request_digest TEXT NOT NULL,
                status TEXT NOT NULL CHECK(status IN ('pending','answered','cancelled','expired','interrupted','needs_input')),
                answer_json TEXT,
                answer_digest TEXT,
                reason TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS user_questions_session ON user_questions(session_id, created_at, id);
             CREATE UNIQUE INDEX IF NOT EXISTS user_questions_one_pending ON user_questions(session_id) WHERE status='pending';
             CREATE TABLE IF NOT EXISTS user_question_answer_operations (
                operation_id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                question_id TEXT NOT NULL REFERENCES user_questions(id),
                answer_digest TEXT NOT NULL,
                outcome TEXT NOT NULL CHECK(outcome IN ('answered','already_answered','late')),
                answer_id TEXT,
                created_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS user_question_answer_operations_question ON user_question_answer_operations(question_id, created_at, operation_id);
             PRAGMA user_version=19;",
        )?;
        tx.commit()?;
    }
    if version < 20 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS automations (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                definition_json TEXT NOT NULL,
                create_digest TEXT NOT NULL,
                status_reason TEXT,
                revision INTEGER NOT NULL CHECK(revision > 0),
                enabled INTEGER NOT NULL CHECK(enabled IN (0,1)),
                deleted INTEGER NOT NULL DEFAULT 0 CHECK(deleted IN (0,1)),
                next_due_at TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS automations_due ON automations(enabled,deleted,next_due_at);
             CREATE INDEX IF NOT EXISTS automations_session ON automations(session_id,created_at,id);
             CREATE TABLE IF NOT EXISTS automation_runs (
                id TEXT PRIMARY KEY,
                automation_id TEXT NOT NULL REFERENCES automations(id),
                session_id TEXT NOT NULL REFERENCES sessions(id),
                definition_revision INTEGER NOT NULL,
                scheduled_at TEXT NOT NULL,
                input_id TEXT UNIQUE REFERENCES inputs(id),
                run_id TEXT,
                status TEXT NOT NULL CHECK(status IN ('queued','running','completed','needs_attention')),
                reason TEXT,
                created_at TEXT NOT NULL,
                finished_at TEXT,
                UNIQUE(automation_id,definition_revision)
             );
             CREATE INDEX IF NOT EXISTS automation_runs_session ON automation_runs(session_id,status);
             CREATE INDEX IF NOT EXISTS automation_runs_history ON automation_runs(automation_id,created_at,id);
             PRAGMA user_version=20;",
        )?;
        tx.commit()?;
    }
    if version < 21 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "ALTER TABLE workspaces ADD COLUMN lifecycle TEXT NOT NULL DEFAULT 'active'
                CHECK(lifecycle IN ('active','archived'));
             ALTER TABLE workspaces ADD COLUMN revision INTEGER NOT NULL DEFAULT 1 CHECK(revision > 0);
             CREATE TABLE workspace_actions (
                operation_id TEXT PRIMARY KEY NOT NULL,
                workspace_id TEXT NOT NULL REFERENCES workspaces(id),
                digest TEXT NOT NULL,
                actor TEXT NOT NULL,
                result_json TEXT NOT NULL,
                created_at TEXT NOT NULL
             );
             CREATE INDEX workspace_actions_workspace ON workspace_actions(workspace_id,created_at,operation_id);
             PRAGMA user_version=21;",
        )?;
        tx.commit()?;
    }
    if version < 22 {
        workspace_identity::migrate(db)?;
    }
    // Also protects databases created by the first schema-v5 team slice.
    db.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS team_member_one_running
         ON team_member_runs(team_id, member_id) WHERE status='running';",
    )?;
    if version < 23 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE session_retirements (
                session_id TEXT PRIMARY KEY NOT NULL,
                workspace_id TEXT NOT NULL REFERENCES workspaces(id),
                operation_id TEXT NOT NULL UNIQUE,
                plan_id TEXT NOT NULL CHECK(length(plan_id)=64),
                evidence_kind TEXT NOT NULL CHECK(evidence_kind IN ('record_archive','full_backup')),
                evidence_sha256 TEXT NOT NULL CHECK(length(evidence_sha256)=64),
                audit_sha256 TEXT NOT NULL CHECK(length(audit_sha256)=64),
                state TEXT NOT NULL CHECK(state IN ('committed','completed')),
                created_at TEXT NOT NULL,
                completed_at TEXT,
                CHECK((state='committed' AND completed_at IS NULL) OR (state='completed' AND completed_at IS NOT NULL))
             );
             CREATE INDEX session_retirements_workspace ON session_retirements(workspace_id,created_at,session_id);
             CREATE TABLE retired_operation_ids (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES session_retirements(session_id)
             );
             CREATE INDEX retired_operation_ids_session ON retired_operation_ids(session_id,id);
             PRAGMA user_version=23;"
        )?;
        tx.commit()?;
    }
    if version < 24 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "ALTER TABLE inputs ADD COLUMN images_json TEXT NOT NULL DEFAULT '[]'
                CHECK(length(images_json)<=32768 AND json_valid(images_json) AND json_type(images_json)='array');
             PRAGMA user_version=24;"
        )?;
        tx.commit()?;
    }
    if version < 25 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE UNIQUE INDEX inputs_session_id_identity ON inputs(session_id,id);
             CREATE TABLE input_documents (
                session_id TEXT NOT NULL REFERENCES sessions(id),
                input_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 1),
                document_id TEXT NOT NULL CHECK(length(document_id)=36),
                upload_id TEXT NOT NULL UNIQUE CHECK(length(upload_id)=36 AND upload_id<>document_id),
                format TEXT NOT NULL CHECK(format IN ('docx','xlsx','pptx','pdf')),
                sha256 TEXT NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
                bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 8388608),
                PRIMARY KEY(input_id,ordinal),
                UNIQUE(session_id,document_id),
                FOREIGN KEY(session_id,input_id) REFERENCES inputs(session_id,id)
             );
             PRAGMA user_version=25;"
        )?;
        tx.commit()?;
    }
    if version < 26 {
        // Format fence for private root images. No SQL tables are added.
        // Older backup tools must refuse the source before claiming completeness.
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("PRAGMA user_version=26;")?;
        tx.commit()?;
    }
    if version < 27 {
        // SSH typed dependencies must never be ignored by a schema26 binary.
        // This is a format fence, not a new SQL table or a restored Grant.
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("PRAGMA user_version=27;")?;
        tx.commit()?;
    }
    if target_version >= 28 && version < 28 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch("PRAGMA user_version=28;")?;
        tx.commit()?;
    }
    if target_version >= 29 && version < 29 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(&tx, "session_metadata", "thinking_level")? {
            tx.execute_batch("ALTER TABLE session_metadata ADD COLUMN thinking_level TEXT;")?;
        }
        tx.execute_batch("PRAGMA user_version=29;")?;
        tx.commit()?;
    }
    if target_version >= 30 && version < 30 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE session_team_modes (
            session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
            enabled INTEGER NOT NULL CHECK(enabled IN (0,1))
        ); PRAGMA user_version=30;",
        )?;
        tx.commit()?;
    }
    if target_version >= 31 && version < 31 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(SESSION_HISTORY_GRANTS_SCHEMA)?;
        tx.execute_batch("PRAGMA user_version=31;")?;
        tx.commit()?;
    }
    if target_version >= 32 && version < 32 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(ATTACHMENT_GRANTS_SCHEMA)?;
        tx.execute_batch("PRAGMA user_version=32;")?;
        tx.commit()?;
    }
    if target_version >= 33 && version < 33 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !table_has_column(&tx, "session_metadata", "permission_mode")? {
            tx.execute_batch(
                "ALTER TABLE session_metadata ADD COLUMN permission_mode TEXT NOT NULL DEFAULT 'workspace-write'
                 CHECK(permission_mode IN ('read-only', 'workspace-write', 'danger-full-access'));",
            )?;
        }
        tx.execute_batch("PRAGMA user_version=33;")?;
        tx.commit()?;
    }
    if target_version >= 34 && version < 34 {
        // A durable claim marker distinguishes a claim_next/claim_task row from
        // an operator reservation that was saved directly as in_progress+owner.
        // Rows upgraded from schema 33 have no marker and are never released by
        // startup recovery.
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS team_task_claims (
                task_id TEXT PRIMARY KEY NOT NULL REFERENCES team_tasks(id),
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                claimed_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS team_task_claims_team
                ON team_task_claims(team_id,member_id);
             PRAGMA user_version=34;",
        )?;
        tx.commit()?;
    }
    if target_version >= 35 && version < 35 {
        // Rebuild only the parent table, preserving rowid order and both input
        // identities. Disable FK enforcement outside the transaction; references
        // from automation_runs/input_documents must continue to name inputs.
        let foreign_keys: bool = db.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
        db.pragma_update(None, "foreign_keys", false)?;
        let result = (|| -> Result<()> {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE inputs_v35 (
                    id TEXT PRIMARY KEY NOT NULL,
                    session_id TEXT NOT NULL REFERENCES sessions(id),
                    operation_id TEXT UNIQUE NOT NULL,
                    content TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    consumed_by TEXT,
                    origin TEXT NOT NULL DEFAULT 'user' CHECK(origin IN
                        ('user','operator_verification','team_message','team_completion','team_manual_completion','job_completion')),
                    images_json TEXT NOT NULL DEFAULT '[]'
                        CHECK(length(images_json)<=32768 AND json_valid(images_json) AND json_type(images_json)='array')
                 );
                 INSERT INTO inputs_v35(rowid,id,session_id,operation_id,content,created_at,consumed_by,origin,images_json)
                    SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin,images_json FROM inputs;
                 DROP TABLE inputs;
                 ALTER TABLE inputs_v35 RENAME TO inputs;
                 CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
                 CREATE UNIQUE INDEX inputs_session_id_identity ON inputs(session_id,id);"
            )?;
            let violations: i64 =
                tx.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            ensure!(
                violations == 0,
                "input origin migration violates foreign keys"
            );
            tx.execute_batch("PRAGMA user_version=35;")?;
            tx.commit()?;
            Ok(())
        })();
        let restored = db.pragma_update(None, "foreign_keys", foreign_keys);
        result?;
        restored?;
    }
    if target_version >= 36 && version < 36 {
        // A delivery row never duplicates team/member identity: both are always
        // re-derived from team_messages/team_members, so a stale row cannot
        // disagree with the authoritative message. CHECK enforces that an
        // injection receipt can only exist once a run is bound.
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(TEAM_MEMBER_DELIVERIES_SCHEMA)?;
        tx.execute_batch("PRAGMA user_version=36;")?;
        tx.commit()?;
    }
    if target_version >= 37 && version < 37 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("asset_grants.sql"))?;
        tx.execute_batch("ALTER TABLE journal_heads ADD COLUMN asset_sources_ready INTEGER NOT NULL DEFAULT 0 CHECK(asset_sources_ready IN (0,1));")?;
        tx.execute_batch("INSERT INTO session_asset_sources(session_id,kind,source_id,ordinal,sha256,bytes,media_type)
            SELECT i.session_id,'input_image',i.id,j.key,j.value->>'$.asset.sha256',j.value->>'$.asset.bytes',j.value->>'$.media_type'
            FROM inputs i,json_each(i.images_json) j WHERE i.origin='user'; PRAGMA user_version=37;")?;
        tx.commit()?;
    }
    if target_version >= 38 && version < 38 {
        // Rebuild team_members to add nullable thinking_level and replace the
        // table-level UNIQUE(team_id,name) with a partial unique index over
        // active members so archived idle members free both quota and names.
        // Also add optional dispatch affinity columns to team_tasks.
        let foreign_keys: bool = db.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
        db.pragma_update(None, "foreign_keys", false)?;
        let result = (|| -> Result<()> {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let thinking_expr = if table_has_column(&tx, "team_members", "thinking_level")? {
                "thinking_level"
            } else {
                "NULL"
            };
            tx.execute_batch(&format!(
                "CREATE TABLE team_members_v38 (
                    id TEXT PRIMARY KEY NOT NULL,
                    team_id TEXT NOT NULL REFERENCES teams(id),
                    name TEXT NOT NULL,
                    role TEXT NOT NULL CHECK(role IN ('leader','member')),
                    model_selection_json TEXT,
                    thinking_level TEXT,
                    status TEXT NOT NULL CHECK(status IN ('active','stopped')),
                    context TEXT NOT NULL DEFAULT '',
                    revision INTEGER NOT NULL DEFAULT 0 CHECK(typeof(revision)='integer' AND revision>=0),
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                 );
                 INSERT INTO team_members_v38(rowid,id,team_id,name,role,model_selection_json,thinking_level,status,context,revision,created_at,updated_at)
                    SELECT rowid,id,team_id,name,role,model_selection_json,{thinking_expr},status,context,revision,created_at,updated_at FROM team_members;
                 DROP TABLE team_members;
                 ALTER TABLE team_members_v38 RENAME TO team_members;
                 CREATE INDEX team_members_team ON team_members(team_id, created_at, id);
                 CREATE UNIQUE INDEX team_members_active_name ON team_members(team_id, name) WHERE status = 'active';"
            ))?;
            if !table_has_column(&tx, "team_tasks", "preferred_member_id")? {
                tx.execute_batch(
                    "ALTER TABLE team_tasks ADD COLUMN preferred_member_id TEXT REFERENCES team_members(id);",
                )?;
            }
            if !table_has_column(&tx, "team_tasks", "preferred_model_json")? {
                tx.execute_batch("ALTER TABLE team_tasks ADD COLUMN preferred_model_json TEXT;")?;
            }
            let violations: i64 =
                tx.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?;
            ensure!(violations == 0, "team v38 migration violates foreign keys");
            tx.execute_batch("PRAGMA user_version=38;")?;
            tx.commit()?;
            Ok(())
        })();
        let restored = db.pragma_update(None, "foreign_keys", foreign_keys);
        result?;
        restored?;
    }
    if target_version >= 39 && version < 39 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_blackboard_modes (
                session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                enabled INTEGER NOT NULL CHECK(enabled IN (0,1))
             );
             PRAGMA user_version=39;",
        )?;
        tx.commit()?;
    }
    if target_version >= 40 && version < 40 {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "ALTER TABLE team_members ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0 CHECK(read_only IN (0,1));
             PRAGMA user_version=40;",
        )?;
        tx.commit()?;
    }
    Ok(())
}

impl Storage {
    pub fn open(data_dir: &Path, workspace_dir: &Path) -> Result<Self> {
        Self::open_with_settings(data_dir, workspace_dir, StorageSettings::default())
    }

    pub fn open_with_settings(
        data_dir: &Path,
        workspace_dir: &Path,
        settings: StorageSettings,
    ) -> Result<Self> {
        Self::open_with_workspace_id(data_dir, workspace_dir, None, false, settings)
    }

    #[doc(hidden)]
    pub fn open_default_workspace(data_dir: &Path, workspace_dir: &Path) -> Result<Self> {
        Self::open_default_workspace_with_settings(
            data_dir,
            workspace_dir,
            StorageSettings::default(),
        )
    }

    #[doc(hidden)]
    pub fn open_default_workspace_with_settings(
        data_dir: &Path,
        workspace_dir: &Path,
        settings: StorageSettings,
    ) -> Result<Self> {
        Self::open_with_workspace_id(data_dir, workspace_dir, None, true, settings)
    }

    /// Discover a standalone binding without migrating, reconciling, or creating
    /// business state. The workspace worker performs normal recovery on open.
    #[cfg(any(target_os = "linux", windows))]
    #[doc(hidden)]
    pub fn existing_default_workspace(
        data_dir: &Path,
        preferred: &Path,
        allow_unique_saved_root: bool,
    ) -> Result<(PathBuf, Uuid)> {
        let db = open_readonly_database(data_dir)?;
        let version: u32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            (1..=DATABASE_SCHEMA_VERSION).contains(&version),
            "unsupported standalone storage schema version"
        );
        let bindings = if version >= 22 {
            "SELECT b.canonical_path AS path, b.workspace_id AS id FROM workspace_bindings b\n             JOIN workspaces w ON w.id=b.workspace_id AND w.canonical_path=b.canonical_path"
        } else {
            "SELECT canonical_path AS path, id FROM workspaces"
        };
        if let Ok(root) = crate::platform::canonicalize_normalized(preferred) {
            let id = db
                .query_row(
                    &format!("SELECT id FROM ({bindings}) WHERE path=?1"),
                    [root.as_os_str().as_encoded_bytes()],
                    |row| uuid_column(row, 0),
                )
                .optional()?;
            if let Some(id) = id {
                return Ok((root, id));
            }
            #[cfg(windows)]
            {
                let mut stmt = db.prepare(bindings)?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let stored_bytes: Vec<u8> = row.get(0)?;
                    if let Ok(stored) = std::str::from_utf8(&stored_bytes)
                        && crate::platform::paths_equal(Path::new(stored), &root)
                    {
                        return Ok((root, uuid_column(row, 1)?));
                    }
                }
            }
        }
        ensure!(
            allow_unique_saved_root,
            "configured workspace does not match a stored binding"
        );
        let mut query = db.prepare(&format!("{bindings} LIMIT 2"))?;
        let mut rows = query.query([])?;
        let row = rows
            .next()?
            .context("standalone store does not contain a workspace binding")?;
        let raw_bytes: Vec<u8> = row.get(0)?;
        #[cfg(unix)]
        let root = {
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(std::ffi::OsString::from_vec(raw_bytes))
        };
        #[cfg(not(unix))]
        let root = PathBuf::from(
            String::from_utf8(raw_bytes).context("stored workspace root is not UTF-8")?,
        );
        let id = uuid_column(row, 1)?;
        ensure!(
            rows.next()?.is_none(),
            "choose one of the existing workspace roots explicitly"
        );
        match crate::platform::canonicalize_normalized(&root) {
            Ok(canonical) => {
                ensure!(
                    crate::platform::paths_equal(&canonical, &root),
                    "stored workspace root is no longer canonical"
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // Allow a deleted legacy default directory to surface as a
                // missing/disconnected entry instead of crashing Core startup,
                // while still rejecting dangling symlinks or relative paths.
                ensure!(
                    root.is_absolute() && root.parent().is_some(),
                    "stored workspace root is invalid"
                );
                match std::fs::symlink_metadata(&root) {
                    Err(meta_err) if meta_err.kind() == std::io::ErrorKind::NotFound => {}
                    _ => anyhow::bail!("stored workspace root is no longer canonical"),
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok((root, id))
    }

    #[doc(hidden)]
    pub fn open_fixed_workspace(data_dir: &Path, workspace_dir: &Path, id: Uuid) -> Result<Self> {
        Self::open_fixed_workspace_with_settings(
            data_dir,
            workspace_dir,
            id,
            StorageSettings::default(),
        )
    }

    #[doc(hidden)]
    pub fn open_fixed_workspace_with_settings(
        data_dir: &Path,
        workspace_dir: &Path,
        id: Uuid,
        settings: StorageSettings,
    ) -> Result<Self> {
        ensure!(!id.is_nil(), "fixed workspace ID must not be nil");
        Self::open_with_workspace_id(data_dir, workspace_dir, Some(id), true, settings)
    }

    fn open_with_workspace_id(
        data_dir: &Path,
        workspace_dir: &Path,
        expected: Option<Uuid>,
        restrict_existing: bool,
        settings: StorageSettings,
    ) -> Result<Self> {
        // Canonicalization observes the path only; never creates or modifies
        // anything inside the user's workspace.
        let workspace = crate::platform::canonicalize_normalized(workspace_dir)
            .context("canonicalize workspace directory")?;
        ensure!(workspace.is_dir(), "workspace path is not a directory");
        private_dir(data_dir)?;
        let data_dir = crate::platform::canonicalize_normalized(data_dir)?;
        let lock = private_file(&data_dir.join("instance.lock"))?;
        FileExt::try_lock_exclusive(&lock)
            .context("storage is already locked by another instance")?;
        let lock = InstanceLock(lock);
        lock.0.sync_all()?;
        sync_dir(&data_dir)?;
        if let Some(parent) = data_dir.parent() {
            sync_dir(parent)?;
        }
        private_dir(&data_dir.join("sessions"))?;

        let db_path = data_dir.join(DATABASE_NAME);
        // Pre-create as 0600; SQLite inherits this mode for its WAL/SHM.
        private_file(&db_path)?.sync_all()?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let path = data_dir.join(format!("{DATABASE_NAME}{suffix}"));
            if fs::symlink_metadata(&path).is_ok() {
                check_private_file(&path)?;
            }
        }
        sync_dir(&data_dir)?;
        let mut db = Connection::open(&db_path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let version: i64 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
        ensure!(
            (0..=i64::from(DATABASE_SCHEMA_VERSION)).contains(&version),
            "unsupported storage schema version {version}; maximum is {DATABASE_SCHEMA_VERSION}"
        );
        db.pragma_update(None, "foreign_keys", "ON")?;
        let selected: String = db.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        ensure!(
            selected.eq_ignore_ascii_case("wal"),
            "SQLite could not enable WAL"
        );
        db.pragma_update(None, "synchronous", "FULL")?;
        migrate_schema(&mut db, version)?;
        // These optional indexes only cover live work. Older binaries can use the same database.
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS inputs_pending_by_session
                 ON inputs(session_id) WHERE consumed_by IS NULL;
             CREATE INDEX IF NOT EXISTS approvals_pending_by_session
                 ON approvals(session_id) WHERE status='pending';",
        )?;
        let path_bytes = workspace.as_os_str().as_encoded_bytes();
        let workspace_id =
            workspace_identity::resolve_binding(&mut db, path_bytes, expected, restrict_existing)?;
        sync_dir(&data_dir)?;
        let archived: bool = db.query_row(
            "SELECT lifecycle='archived' FROM workspaces WHERE id=?1",
            [workspace_id.to_string()],
            |row| row.get(0),
        )?;
        #[cfg(any(target_os = "linux", windows))]
        let workspace_root = Some(workspaces::RootBinding::capture(&workspace)?);
        let mut storage = Self::from_open_connection(
            db,
            lock,
            data_dir,
            workspace_id,
            archived,
            #[cfg(any(target_os = "linux", windows))]
            workspace_root,
            settings,
        );
        storage
            .recover_pending_assets()
            .context("recover pending assets")?;
        storage.reconcile().context("reconcile session journals")?;
        Ok(storage)
    }
    #[allow(clippy::too_many_arguments)]
    fn from_open_connection(
        db: Connection,
        lock: InstanceLock,
        data_dir: PathBuf,
        workspace_id: Uuid,
        archived: bool,
        #[cfg(any(target_os = "linux", windows))] workspace_root: Option<workspaces::RootBinding>,
        settings: StorageSettings,
    ) -> Self {
        Self {
            db,
            _lock: lock,
            data_dir,
            workspace_id,
            workspace_gate: crate::workspace_gate::WorkspaceGate::new(archived),
            #[cfg(any(target_os = "linux", windows))]
            workspace_root,
            poisoned: Arc::new(AtomicBool::new(false)),
            asset_pages: Default::default(),
            boundaries: HashMap::new(),
            recent: Default::default(),
            journal_cache: Vec::new(),
            journal_cache_max_bytes: settings.journal_cache_max_bytes,
            journal_map_max_bytes: settings.journal_map_max_bytes,
            oversized_journal: None,
            published_assets: Default::default(),
            live_index: None,
            live_checkpoint: None,
            verified_large_append: None,
            checked_frames: Default::default(),
            #[cfg(test)]
            journal_full_scans: 0,
            #[cfg(test)]
            journal_cache_measured_events: 0,
            transcript_boundaries: Default::default(),
            transcript_pages: Default::default(),
            event_window: None,
            history_index: history_index::HistoryIndex::default(),
        }
    }
}

/// Read a private SQLite snapshot without taking the writer lock or running recovery.
pub(super) fn open_readonly_database(data_dir: &Path) -> Result<Connection> {
    let db_path = checked_db_path(data_dir)?;
    let db = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.pragma_update(None, "trusted_schema", "OFF")?;
    Ok(db)
}

fn checked_db_path(data_dir: &Path) -> Result<PathBuf> {
    let metadata = fs::symlink_metadata(data_dir)?;
    ensure!(
        metadata.is_dir() && !crate::platform::is_reparse_point(&metadata),
        "expected a real storage directory"
    );
    check_mode(&metadata, data_dir, 0o700)?;
    let data_dir = crate::platform::canonicalize_normalized(data_dir)?;
    let db_path = data_dir.join(DATABASE_NAME);
    check_private_file(&db_path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let path = data_dir.join(format!("{DATABASE_NAME}{suffix}"));
        // SQLite may remove optional side files when a writer closes.
        match fs::symlink_metadata(&path) {
            Ok(metadata) => check_private_file_metadata(&path, &metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(db_path)
}

const SESSION_HISTORY_GRANTS_SCHEMA: &str = "
    CREATE TABLE session_history_grants (
        grant_id TEXT PRIMARY KEY NOT NULL,
        workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
        consumer_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        source_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        created_by TEXT NOT NULL,
        created_at TEXT NOT NULL,
        CHECK (consumer_id <> source_id),
        UNIQUE (workspace_id, consumer_id, source_id)
    );
    CREATE INDEX session_history_grants_consumer ON session_history_grants(consumer_id);
    CREATE INDEX session_history_grants_source ON session_history_grants(source_id);
    CREATE TRIGGER session_history_grants_session_retired AFTER UPDATE OF lifecycle ON session_metadata
        WHEN NEW.lifecycle <> 'active' BEGIN
        DELETE FROM session_history_grants WHERE consumer_id=NEW.session_id OR source_id=NEW.session_id;
    END;
    CREATE TRIGGER session_history_grants_workspace_retired AFTER UPDATE OF lifecycle ON workspaces
        WHEN NEW.lifecycle <> 'active' BEGIN
        DELETE FROM session_history_grants WHERE workspace_id=NEW.id;
    END;";

const ATTACHMENT_GRANTS_SCHEMA: &str = "
CREATE INDEX input_documents_sha256 ON input_documents(sha256,session_id);
CREATE TABLE attachment_grants (
    grant_id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    source_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    consumer_session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    document_id TEXT NOT NULL,
    input_id TEXT NOT NULL,
    consumed_by TEXT NOT NULL,
    format TEXT NOT NULL CHECK(format IN ('docx','xlsx','pptx','pdf')),
    sha256 TEXT NOT NULL CHECK(length(sha256)=64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
    bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 8388608),
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    CHECK(source_session_id<>consumer_session_id),
    UNIQUE(workspace_id,source_session_id,consumer_session_id,document_id),
    FOREIGN KEY(source_session_id,document_id) REFERENCES input_documents(session_id,document_id) ON DELETE CASCADE
);
CREATE INDEX attachment_grants_source ON attachment_grants(source_session_id);
CREATE INDEX attachment_grants_consumer ON attachment_grants(consumer_session_id);
CREATE TRIGGER attachment_grants_session_inactive AFTER UPDATE OF lifecycle ON session_metadata
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM attachment_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END;
CREATE TRIGGER attachment_grants_session_retirement AFTER INSERT ON session_retirements BEGIN
    DELETE FROM attachment_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END;
CREATE TRIGGER attachment_grants_workspace_inactive AFTER UPDATE OF lifecycle ON workspaces
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM attachment_grants WHERE workspace_id=NEW.id;
END;";
