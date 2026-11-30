#!/usr/bin/env python3
"""Focused tests for offline_backup.py. Temporary SQLite/files only; no network."""
from __future__ import annotations

import contextlib
import fcntl
import hashlib
import json
import os
import shutil
import sqlite3
import stat
import subprocess
import sys
import tempfile
import unittest
import uuid
from unittest import mock
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "offline_backup.py"
sys.path.insert(0, str(ROOT / "scripts"))
import offline_backup as backup_tool  # noqa: E402


class OfflineBackupTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp = tempfile.TemporaryDirectory(prefix="offline-backup-")
        self.root = Path(self.temp.name)
        self.data = self.root / "data"
        self.data.mkdir(mode=0o700)
        self.lock = self.data / "instance.lock"
        self.lock.write_bytes(b"")
        os.chmod(self.lock, 0o600)
        self.db = self.data / "storage.sqlite3"
        self.conn = sqlite3.connect(self.db)
        self.conn.execute("PRAGMA journal_mode=WAL")
        self.conn.execute("PRAGMA wal_autocheckpoint=0")
        self.conn.execute("CREATE TABLE sessions(id TEXT PRIMARY KEY, title TEXT)")
        self.conn.execute("CREATE TABLE assets(id TEXT PRIMARY KEY, body BLOB)")
        self.conn.execute("INSERT INTO sessions VALUES ('s1', 'wal-not-checkpointed')")
        self.conn.execute("INSERT INTO assets VALUES ('a1', x'01020304')")
        self.conn.commit()
        (self.data / "sessions").mkdir(mode=0o700)
        (self.data / "sessions" / "transcript.txt").write_text("persisted session\n")
        nested = self.data / "sessions" / "00000000-0000-0000-0000-000000000001" / "events"
        nested.parent.mkdir(mode=0o700)
        nested.mkdir(mode=0o700)
        (nested / "transcript.txt").write_text("nested persisted session\n")
        (nested / "storage.sqlite3").write_text("nested ordinary file, not the root database\n")
        (self.data / "assets").mkdir(mode=0o700)
        (self.data / "assets" / "hash.bin").write_bytes(b"asset bytes")
        (self.data / "provider-catalog.json").write_text('{"providers":[]}\n')
        (self.data / "workspace-settings.json").write_text('{"workspace":"x"}\n')
        (self.data / "kb").mkdir(mode=0o700)
        (self.data / "kb" / "note.txt").write_text("knowledge\n")
        self.excluded = [
            "credentials/x", "provider-credentials/x", "keys/x", "provider-keys/x",
            "logs/core.log", "tmp/scratch", "exports/old.tar", "ingress-token",
            "client.key", "cert.pem", "secret.secret", "oauth.token", ".env",
        ]
        for rel in self.excluded:
            path = self.data / rel
            path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
            path.write_text("never backup")
        self.config = self.root / "explicit-config.toml"
        self.config.write_text("provider = 'explicit'\n")
        self.outputs = self.root / "outputs"
        self.outputs.mkdir(mode=0o700)

    def tearDown(self) -> None:
        self.conn.close()
        self.temp.cleanup()

    def run_cli(self, *args: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            [sys.executable, "-B", str(SCRIPT), *args],
            cwd=self.root, capture_output=True, text=True, timeout=60,
        )

    def backup(self, name: str = "backup", config: bool = True) -> Path:
        output = self.outputs / name
        args = ["backup", "--data-dir", str(self.data), "--output", str(output)]
        if config:
            args += ["--config", str(self.config)]
        result = self.run_cli(*args)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return output

    def manifest(self, backup_dir: Path) -> dict:
        return json.loads((backup_dir / "manifest.json").read_text())

    def copy_backup(self, source: Path, name: str) -> Path:
        target = self.outputs / name
        shutil.copytree(source, target)
        return target

    def write_manifest(self, backup_dir: Path, value: dict) -> None:
        path = backup_dir / "manifest.json"
        os.chmod(path, 0o600)
        path.write_text(json.dumps(value, sort_keys=True, separators=(",", ":")) + "\n")

    def test_schema_31_round_trip_and_future_schema_rejected(self) -> None:
        from contextlib import closing

        _, events, _ = self._ssh_fixture()
        session = events[0]["session_id"]
        self.conn.executescript("""
            CREATE TABLE session_team_modes(session_id TEXT PRIMARY KEY, enabled INTEGER);
            CREATE TABLE session_history_grants(grant_id TEXT PRIMARY KEY, source_id TEXT);
            CREATE TRIGGER revoke_source AFTER DELETE ON sessions BEGIN
                DELETE FROM session_history_grants WHERE source_id=OLD.id;
            END;
            PRAGMA user_version=31;
        """)
        self.conn.execute("INSERT INTO session_team_modes VALUES (?, 1)", (session,))
        self.conn.execute("INSERT INTO session_history_grants VALUES ('g1', ?)", (session,))
        self.conn.commit()
        backup = self.backup(config=False)
        self.assertEqual(self.manifest(backup)["user_version"], 31)
        restored = self.outputs / "restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with closing(sqlite3.connect(restored / "storage.sqlite3")) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (31,))
            self.assertEqual(db.execute("SELECT enabled FROM session_team_modes").fetchone(), (1,))
            self.assertEqual(db.execute("SELECT grant_id FROM session_history_grants").fetchone(), ("g1",))
            db.execute("DELETE FROM sessions WHERE id=?", (session,))
            self.assertIsNone(db.execute("SELECT grant_id FROM session_history_grants").fetchone())
        future_version = backup_tool.MAX_SUPPORTED_USER_VERSION + 1
        self.conn.execute(f"PRAGMA user_version={future_version}")
        result = self.run_cli("backup", "--data-dir", str(self.data), "--output", str(self.outputs / "future"))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"unsupported SQLite user_version {future_version}", result.stderr)

    def test_schema_32_attachment_grants_validate_binding_and_cleanup(self):
        self._document_fixture()
        conn = self.conn
        source, workspace = conn.execute("SELECT id, workspace_id FROM sessions").fetchone()
        consumer, grant, creator = (str(uuid.uuid4()) for _ in range(3))
        conn.executescript("""
            CREATE TABLE workspaces(id TEXT PRIMARY KEY, lifecycle TEXT);
            CREATE TABLE session_metadata(session_id TEXT PRIMARY KEY, lifecycle TEXT);
            CREATE TABLE session_retirements(session_id TEXT PRIMARY KEY);
        """)
        conn.executescript(";\n".join(backup_tool._ATTACHMENT_GRANT_SCHEMA) + ";")
        conn.execute("INSERT INTO workspaces VALUES (?, 'active')", (workspace,))
        conn.execute("INSERT INTO sessions(id,title,workspace_id) VALUES (?, 'consumer', ?)", (consumer, workspace))
        conn.executemany("INSERT INTO session_metadata VALUES (?, 'active')", [(source,), (consumer,)])
        query = """INSERT INTO attachment_grants
            SELECT ?, ?, d.session_id, ?, d.document_id, d.input_id, i.consumed_by,
                d.format, d.sha256, d.bytes, ?, '2026-01-01T00:00:00.000000Z'
            FROM input_documents d JOIN inputs i ON i.id=d.input_id"""
        conn.execute(query, (grant, workspace, consumer, creator))
        backup_tool._verify_attachment_grants(conn)
        conn.execute("CREATE TRIGGER extra_audit_probe AFTER DELETE ON ATTACHMENT_GRANTS BEGIN SELECT 1; END")
        with self.assertRaisesRegex(backup_tool.BackupError, "unexpected attachment grant trigger"):
            backup_tool._verify_attachment_grants(conn)
        conn.execute("DROP TRIGGER extra_audit_probe")
        conn.execute("UPDATE inputs SET consumed_by=NULL")
        with self.assertRaisesRegex(backup_tool.BackupError, "invalid persisted attachment grant binding"):
            backup_tool._verify_attachment_grants(conn)
        conn.execute("UPDATE session_metadata SET lifecycle='archived' WHERE session_id=?", (consumer,))
        conn.execute("UPDATE session_metadata SET lifecycle='active' WHERE session_id=?", (consumer,))
        self.assertEqual(conn.execute("SELECT COUNT(*) FROM attachment_grants").fetchone(), (0,))
        conn.execute("DROP TRIGGER attachment_grants_session_retirement")
        with self.assertRaisesRegex(backup_tool.BackupError, "attachment grant schema differs"):
            backup_tool._verify_attachment_grants(conn)

    def test_schema_36_round_trip(self) -> None:
        self._document_fixture()
        conn = self.conn
        source, workspace = conn.execute("SELECT id, workspace_id FROM sessions").fetchone()
        consumer, grant, creator = (str(uuid.uuid4()) for _ in range(3))
        manual_input_id, manual_op_id = str(uuid.uuid4()), str(uuid.uuid4())
        job_input_id, job_op_id = str(uuid.uuid4()), str(uuid.uuid4())
        team_id, leader_id, worker_id, task_id = (str(uuid.uuid4()) for _ in range(4))
        msg_pending_id, msg_injected_id, msg_wake_id, run_id = (str(uuid.uuid4()) for _ in range(4))

        conn.execute("PRAGMA foreign_keys=OFF")
        conn.executescript("""
            CREATE TABLE workspaces(id TEXT PRIMARY KEY, lifecycle TEXT);
            CREATE TABLE session_metadata(
                session_id TEXT PRIMARY KEY,
                lifecycle TEXT NOT NULL DEFAULT 'active',
                permission_mode TEXT NOT NULL DEFAULT 'workspace-write'
                    CHECK(permission_mode IN ('read-only', 'workspace-write', 'danger-full-access'))
            );
            CREATE TABLE session_retirements(session_id TEXT PRIMARY KEY);
            CREATE TABLE inputs_v35 (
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
                SELECT rowid,id,session_id,operation_id,content,created_at,consumed_by,origin,'[]' FROM inputs;
            DROP TABLE inputs;
            ALTER TABLE inputs_v35 RENAME TO inputs;
            CREATE INDEX inputs_session ON inputs(session_id,created_at,id);
            CREATE UNIQUE INDEX inputs_session_id_identity ON inputs(session_id,id);
        """)
        conn.execute("PRAGMA foreign_keys=ON")
        conn.executescript(";\n".join(backup_tool._ATTACHMENT_GRANT_SCHEMA) + ";")
        conn.executescript("""
            CREATE TABLE teams(id TEXT PRIMARY KEY NOT NULL, session_id TEXT NOT NULL REFERENCES sessions(id));
            CREATE TABLE team_members(id TEXT PRIMARY KEY NOT NULL, team_id TEXT NOT NULL REFERENCES teams(id));
            CREATE TABLE team_tasks(id TEXT PRIMARY KEY NOT NULL, team_id TEXT NOT NULL REFERENCES teams(id));
            CREATE TABLE team_task_claims (
                task_id TEXT PRIMARY KEY NOT NULL REFERENCES team_tasks(id),
                team_id TEXT NOT NULL REFERENCES teams(id),
                member_id TEXT NOT NULL REFERENCES team_members(id),
                claimed_at TEXT NOT NULL
            );
            CREATE INDEX team_task_claims_team ON team_task_claims(team_id,member_id);
            CREATE TABLE team_messages(id TEXT PRIMARY KEY NOT NULL, team_id TEXT NOT NULL REFERENCES teams(id));
            CREATE TABLE team_member_runs(id TEXT PRIMARY KEY NOT NULL, team_id TEXT NOT NULL REFERENCES teams(id));
            CREATE TABLE team_member_deliveries (
                message_id TEXT PRIMARY KEY NOT NULL REFERENCES team_messages(id),
                run_id TEXT REFERENCES team_member_runs(id),
                injected_at TEXT,
                CHECK (injected_at IS NULL OR run_id IS NOT NULL)
            );
            CREATE INDEX team_member_deliveries_run ON team_member_deliveries(run_id, injected_at);
            CREATE INDEX team_member_deliveries_pending ON team_member_deliveries(message_id) WHERE run_id IS NULL;
            CREATE TABLE team_leader_message_wakes (
                message_id TEXT PRIMARY KEY NOT NULL REFERENCES team_messages(id),
                stop_revision INTEGER NOT NULL CHECK (stop_revision > 0)
            );
        """)
        conn.execute("INSERT INTO workspaces VALUES (?, 'active')", (workspace,))
        conn.execute(
            "INSERT INTO sessions(id,title,workspace_id,created_at) VALUES (?, 'consumer', ?, '2026-11-10T01:02:03.123456789Z')",
            (consumer, workspace),
        )
        conn.executemany(
            "INSERT INTO session_metadata(session_id,lifecycle,permission_mode) VALUES (?, 'active', ?)",
            [(source, "read-only"), (consumer, "workspace-write")],
        )
        conn.execute(
            """INSERT INTO attachment_grants
            SELECT ?, ?, d.session_id, ?, d.document_id, d.input_id, i.consumed_by,
                d.format, d.sha256, d.bytes, ?, '2026-11-10T01:02:03.123456Z'
            FROM input_documents d JOIN inputs i ON i.id=d.input_id""",
            (grant, workspace, consumer, creator),
        )
        conn.executemany(
            "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin,images_json) "
            "VALUES (?,?,?,?,?,NULL,?,'[]')",
            [
                (manual_input_id, source, manual_op_id, "manual notice", "2026-11-10T01:03:00Z", "team_manual_completion"),
                (job_input_id, source, job_op_id, "job notice", "2026-11-10T01:04:00Z", "job_completion"),
            ],
        )
        conn.execute("INSERT INTO teams VALUES (?, ?)", (team_id, source))
        conn.executemany("INSERT INTO team_members VALUES (?, ?)", [(leader_id, team_id), (worker_id, team_id)])
        conn.execute("INSERT INTO team_tasks VALUES (?, ?)", (task_id, team_id))
        conn.execute(
            "INSERT INTO team_task_claims VALUES (?, ?, ?, '2026-11-10T01:05:00Z')",
            (task_id, team_id, worker_id),
        )
        conn.executemany(
            "INSERT INTO team_messages VALUES (?, ?)",
            [(msg_pending_id, team_id), (msg_injected_id, team_id), (msg_wake_id, team_id)],
        )
        conn.execute("INSERT INTO team_member_runs VALUES (?, ?)", (run_id, team_id))
        conn.executemany(
            "INSERT INTO team_member_deliveries(message_id,run_id,injected_at) VALUES (?,?,?)",
            [
                (msg_pending_id, None, None),
                (msg_injected_id, run_id, "2026-11-10T01:06:00Z"),
            ],
        )
        conn.execute(
            "INSERT INTO team_leader_message_wakes(message_id,stop_revision) VALUES (?, 2)",
            (msg_wake_id,),
        )
        conn.execute("PRAGMA user_version=36")
        conn.commit()

        backup = self.backup("schema36", config=False)
        manifest = self.manifest(backup)
        self.assertEqual(manifest["user_version"], 36)
        self.assertEqual(manifest["sqlite"]["user_version"], 36)
        verify_res = self.run_cli("verify", "--backup", str(backup))
        self.assertEqual(verify_res.returncode, 0, verify_res.stdout + verify_res.stderr)

        restored = self.outputs / "schema36-restored"
        restore_res = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(restore_res.returncode, 0, restore_res.stdout + restore_res.stderr)

        with contextlib.closing(sqlite3.connect(restored / "storage.sqlite3")) as db:
            db.execute("PRAGMA foreign_keys=ON")
            self.assertEqual(db.execute("PRAGMA quick_check").fetchone(), ("ok",))
            self.assertEqual(db.execute("PRAGMA foreign_key_check").fetchall(), [])
            self.assertEqual(db.execute("PRAGMA user_version").fetchone(), (36,))
            self.assertEqual(
                db.execute("SELECT permission_mode FROM session_metadata WHERE session_id=?", (source,)).fetchone(),
                ("read-only",),
            )
            self.assertEqual(
                db.execute("SELECT grant_id FROM attachment_grants").fetchall(),
                [(grant,)],
            )
            self.assertEqual(
                db.execute("SELECT task_id, team_id, member_id, claimed_at FROM team_task_claims").fetchall(),
                [(task_id, team_id, worker_id, "2026-11-10T01:05:00Z")],
            )
            self.assertEqual(
                db.execute(
                    "SELECT origin, images_json FROM inputs WHERE id IN (?, ?) ORDER BY origin",
                    (manual_input_id, job_input_id),
                ).fetchall(),
                [("job_completion", "[]"), ("team_manual_completion", "[]")],
            )
            self.assertEqual(
                db.execute(
                    "SELECT message_id, run_id, injected_at FROM team_member_deliveries ORDER BY injected_at IS NOT NULL"
                ).fetchall(),
                [
                    (msg_pending_id, None, None),
                    (msg_injected_id, run_id, "2026-11-10T01:06:00Z"),
                ],
            )
            self.assertEqual(
                db.execute("SELECT message_id, stop_revision FROM team_leader_message_wakes").fetchall(),
                [(msg_wake_id, 2)],
            )
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute(
                    "INSERT INTO inputs(id,session_id,operation_id,content,created_at,consumed_by,origin,images_json) "
                    "VALUES (?, ?, ?, 'bad', '2026-11-10T01:07:00Z', NULL, 'invalid_origin', '[]')",
                    (str(uuid.uuid4()), source, str(uuid.uuid4())),
                )
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute(
                    "INSERT INTO team_member_deliveries(message_id,run_id,injected_at) "
                    "VALUES (?, NULL, '2026-11-10T01:08:00Z')",
                    (msg_wake_id,),
                )
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute(
                    "INSERT INTO team_leader_message_wakes(message_id,stop_revision) VALUES (?, 0)",
                    (msg_pending_id,),
                )

    def test_backup_verify_restore_includes_wal_and_excludes_credentials(self) -> None:
        self.assertTrue((self.data / "storage.sqlite3-wal").exists())
        backup = self.backup()
        self.assertEqual(stat.S_IMODE(backup.stat().st_mode), 0o700)
        manifest = self.manifest(backup)
        self.assertEqual(manifest["format"], backup_tool.FORMAT)
        self.assertEqual(manifest["user_version"], 0)
        self.assertEqual(manifest["sqlite"]["user_version"], 0)
        self.assertEqual(stat.S_IMODE((backup / "manifest.json").stat().st_mode), 0o600)
        paths = {entry["path"] for entry in manifest["files"]}
        self.assertIn("storage.sqlite3", paths)
        self.assertIn("sessions/transcript.txt", paths)
        self.assertIn("sessions/00000000-0000-0000-0000-000000000001/events/transcript.txt", paths)
        self.assertIn("sessions/00000000-0000-0000-0000-000000000001/events/storage.sqlite3", paths)
        self.assertIn("assets/hash.bin", paths)
        self.assertIn("kb/note.txt", paths)
        self.assertIn("provider-catalog.json", paths)
        self.assertIn("config/explicit-config.toml", paths)
        for rel in self.excluded:
            self.assertNotIn(rel, paths)
            self.assertFalse((backup / rel).exists())
        excluded = set(manifest["excluded"])
        for rel in ("provider-keys", "logs", "tmp", "exports", "ingress-token", "client.key"):
            self.assertIn(rel, excluded)
        self.assertNotIn(str(self.data), (backup / "manifest.json").read_text())
        self.assertEqual(manifest["config"]["path"], "config/explicit-config.toml")
        for entry in manifest["files"]:
            self.assertEqual(stat.S_IMODE((backup / entry["path"]).stat().st_mode), 0o600)

        result = self.run_cli("verify", "--backup", str(backup))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        restored = self.outputs / "restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(stat.S_IMODE(restored.stat().st_mode), 0o700)
        for directory in [backup, restored, *(path for root in (backup, restored) for path in root.rglob("*") if path.is_dir())]:
            self.assertEqual(stat.S_IMODE(directory.stat().st_mode), 0o700, str(directory))
        self.assertEqual((restored / "sessions/transcript.txt").read_text(), "persisted session\n")
        self.assertEqual((restored / "sessions/00000000-0000-0000-0000-000000000001/events/storage.sqlite3").read_text(), "nested ordinary file, not the root database\n")
        self.assertEqual((restored / "assets/hash.bin").read_bytes(), b"asset bytes")
        self.assertEqual((restored / "config/explicit-config.toml").read_text(), "provider = 'explicit'\n")
        for rel in self.excluded:
            self.assertFalse((restored / rel).exists())
        restored_db = sqlite3.connect(restored / "storage.sqlite3")
        try:
            self.assertEqual(restored_db.execute("SELECT title FROM sessions WHERE id='s1'").fetchone()[0], "wal-not-checkpointed")
            self.assertEqual(restored_db.execute("SELECT body FROM assets WHERE id='a1'").fetchone()[0], b"\x01\x02\x03\x04")
        finally:
            restored_db.close()

    def test_restored_data_can_be_backed_up_again_without_copying_old_manifest(self) -> None:
        (self.data / "kb" / "manifest.json").write_text('{"nested":"persisted"}')
        first = self.backup(config=False)
        restored = self.outputs / "restored-for-backup"
        backup_tool.restore(first, restored)
        original = (restored / "manifest.json").read_bytes()
        (restored / "instance.lock").touch(mode=0o600)
        second = self.outputs / "second-backup"
        backup_tool.backup(restored, second)
        manifest = backup_tool.verify(second)
        paths = {entry["path"] for entry in manifest["files"]}
        self.assertNotIn("manifest.json", paths)
        self.assertIn("kb/manifest.json", paths)
        self.assertIn("manifest.json", manifest["excluded"])
        self.assertEqual((restored / "manifest.json").read_bytes(), original)
        final = self.outputs / "second-restore"
        backup_tool.restore(second, final)
        self.assertEqual((final / "kb/manifest.json").read_text(), '{"nested":"persisted"}')

    def test_verify_rejects_duplicate_noncanonical_path_aliases(self) -> None:
        original = self.backup(config=False)
        for index, alias in enumerate(("assets/./hash.bin", "assets//hash.bin")):
            with self.subTest(alias=alias):
                damaged = self.copy_backup(original, f"path-alias-{index}")
                value = self.manifest(damaged)
                entry = dict(next(e for e in value["files"] if e["path"] == "assets/hash.bin"))
                entry["path"] = alias
                value["files"].append(entry)
                value["file_count"] += 1
                value["total_bytes"] += entry["bytes"]
                self.write_manifest(damaged, value)
                with self.assertRaises(backup_tool.BackupError):
                    backup_tool.verify(damaged)
                self.assertNotEqual(self.run_cli("verify", "--backup", str(damaged)).returncode, 0)
                destination = self.outputs / f"alias-restore-{index}"
                with self.assertRaises(backup_tool.BackupError):
                    backup_tool.restore(damaged, destination)
                self.assertFalse(destination.exists())

    def test_review_restore_uses_the_verified_manifest_if_source_changes(self) -> None:
        backup = self.backup()
        original_verify = backup_tool.verify
        original_manifest = self.manifest(backup)

        def replace_after_verification(directory: Path) -> dict:
            verified = original_verify(directory)
            replacement = json.loads(json.dumps(verified))
            body = b"unverified replacement entry"
            (directory / "unverified.txt").write_bytes(body)
            os.chmod(directory / "unverified.txt", 0o600)
            replacement["files"].append({"path": "unverified.txt", "bytes": len(body),
                                          "sha256": backup_tool._hash(body)})
            replacement["file_count"] += 1
            replacement["total_bytes"] += len(body)
            self.write_manifest(directory, replacement)
            return verified

        restored = self.outputs / "restored-frozen"
        with mock.patch.object(backup_tool, "verify", side_effect=replace_after_verification):
            backup_tool.restore(backup, restored)
        self.assertFalse((restored / "unverified.txt").exists())
        self.assertEqual(self.manifest(restored), original_manifest)

    def test_review_verify_enforces_resource_limits_before_restoring(self) -> None:
        backup = self.backup()
        for name, maximum in [("MAX_FILES", 1), ("MAX_SINGLE_BYTES", 1),
                              ("MAX_TOTAL_BYTES", 1), ("MAX_MANIFEST_BYTES", 1)]:
            with self.subTest(limit=name), mock.patch.object(backup_tool, name, maximum, create=True):
                with self.assertRaises(backup_tool.BackupError):
                    backup_tool.verify(backup)

    def test_review_oversized_manifest_is_never_published_by_backup(self) -> None:
        self.conn.close()
        output = self.outputs / "manifest-overflow"
        with mock.patch.object(backup_tool, "MAX_MANIFEST_BYTES", 1):
            with self.assertRaises(backup_tool.BackupError):
                backup_tool.backup(self.data, output)
        self.assertFalse(output.exists())

    def test_review_source_replaced_by_fifo_between_stat_and_open_is_bounded(self) -> None:
        source = self.root / "copy-race-source"
        source.write_bytes(b"ordinary before open")
        destination = self.outputs / "copy-race-output"
        script = r'''
import os, sys
from pathlib import Path
from unittest import mock
sys.path.insert(0, sys.argv[1])
import offline_backup as tool
source, destination, root = map(Path, sys.argv[2:])
original_open = os.open
def replace_at_open(path, *args, **kwargs):
    if Path(path) == source:
        source.unlink()
        os.mkfifo(source)
    return original_open(path, *args, **kwargs)
with mock.patch.object(tool.os, "open", side_effect=replace_at_open):
    try:
        tool._copy_file(source, destination, root=root)
    except tool.BackupError as error:
        assert "not an ordinary file" in str(error), str(error)
    else:
        raise AssertionError("FIFO replacement was accepted")
assert not destination.exists()
'''
        try:
            result = subprocess.run(
                [sys.executable, "-B", "-c", script, str(ROOT / "scripts"),
                 str(source), str(destination), str(self.outputs)],
                capture_output=True, text=True, timeout=3,
            )
        except subprocess.TimeoutExpired:
            self.fail("source FIFO replacement blocked before ordinary-file validation")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_schema18_background_jobs_backup_verify_restore(self) -> None:
        self.conn.execute(
            "CREATE TABLE session_metadata("
            "session_id TEXT PRIMARY KEY, system_prompt TEXT, "
            "prompt_mode TEXT NOT NULL DEFAULT 'override', revision INTEGER NOT NULL)"
        )
        self.conn.execute(
            "INSERT INTO session_metadata VALUES ('append-session', ?, 'append', 3)",
            ("  inherited suffix\r\n",),
        )
        self.conn.execute(
            "CREATE TABLE background_jobs("
            "id TEXT PRIMARY KEY, session_id TEXT NOT NULL, status TEXT NOT NULL, "
            "effect TEXT NOT NULL, reason TEXT, result_json TEXT, output_bytes INTEGER NOT NULL)"
        )
        self.conn.execute(
            "CREATE TABLE background_job_output("
            "seq INTEGER PRIMARY KEY AUTOINCREMENT, job_id TEXT NOT NULL, "
            "stream TEXT NOT NULL, offset INTEGER NOT NULL, bytes BLOB NOT NULL)"
        )
        self.conn.execute(
            "INSERT INTO background_jobs VALUES "
            "('job-18','append-session','interrupted','unknown','core_restarted',?,13)",
            ('{"reaped":false}',),
        )
        self.conn.execute(
            "INSERT INTO background_job_output(job_id,stream,offset,bytes) "
            "VALUES ('job-18','stdout',0,?)",
            (b"before crash\n",),
        )
        self.conn.execute("PRAGMA user_version=18")
        self.conn.commit()
        backup = self.backup("schema18")
        manifest = self.manifest(backup)
        self.assertEqual(manifest["user_version"], 18)
        self.assertEqual(manifest["sqlite"]["user_version"], 18)
        result = self.run_cli("verify", "--backup", str(backup))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        restored = self.outputs / "schema18-restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        restored_db = sqlite3.connect(restored / "storage.sqlite3")
        try:
            self.assertEqual(restored_db.execute("PRAGMA quick_check").fetchone()[0], "ok")
            self.assertEqual(restored_db.execute("PRAGMA user_version").fetchone()[0], 18)
            self.assertEqual(
                restored_db.execute(
                    "SELECT system_prompt,prompt_mode,revision FROM session_metadata "
                    "WHERE session_id='append-session'"
                ).fetchone(),
                ("  inherited suffix\r\n", "append", 3),
            )
            self.assertEqual(
                restored_db.execute(
                    "SELECT status,effect,reason,result_json,output_bytes FROM background_jobs "
                    "WHERE id='job-18'"
                ).fetchone(),
                ("interrupted", "unknown", "core_restarted", '{"reaped":false}', 13),
            )
            self.assertEqual(
                restored_db.execute(
                    "SELECT stream,offset,bytes FROM background_job_output WHERE job_id='job-18'"
                ).fetchone(),
                ("stdout", 0, b"before crash\n"),
            )
        finally:
            restored_db.close()

    def test_schema19_questions_backup_verify_restore(self) -> None:
        self.conn.execute("ALTER TABLE sessions ADD COLUMN interactive INTEGER NOT NULL DEFAULT 1 CHECK(interactive IN (0,1))")
        self.conn.execute("UPDATE sessions SET interactive=0 WHERE id='s1'")
        self.conn.executescript("""
            CREATE TABLE user_questions (
                id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                run_id TEXT NOT NULL,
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
            CREATE UNIQUE INDEX user_questions_one_pending ON user_questions(session_id) WHERE status='pending';
            CREATE TABLE user_question_answer_operations (
                operation_id TEXT PRIMARY KEY NOT NULL,
                session_id TEXT NOT NULL REFERENCES sessions(id),
                question_id TEXT NOT NULL REFERENCES user_questions(id),
                answer_digest TEXT NOT NULL,
                outcome TEXT NOT NULL CHECK(outcome IN ('answered','already_answered','late')),
                answer_id TEXT,
                created_at TEXT NOT NULL
            );
        """)
        self.conn.execute(
            "INSERT INTO user_questions VALUES ('q19','s1','r19','step19',?,'digest19','needs_input',NULL,NULL,NULL,'now19','now19')",
            ('{"question":"offline","kind":"text","options":[],"allow_text":false}',),
        )
        self.conn.execute(
            "INSERT INTO user_question_answer_operations VALUES ('op19','s1','q19','answer19','late',NULL,'now19')"
        )
        self.conn.execute("PRAGMA user_version=19")
        self.conn.commit()
        backup = self.backup("schema19")
        manifest = self.manifest(backup)
        self.assertEqual(manifest["user_version"], 19)
        self.assertEqual(manifest["sqlite"]["user_version"], 19)
        result = self.run_cli("verify", "--backup", str(backup))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        restored = self.outputs / "schema19-restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        restored_db = sqlite3.connect(restored / "storage.sqlite3")
        try:
            self.assertEqual(restored_db.execute("PRAGMA quick_check").fetchone()[0], "ok")
            self.assertEqual(restored_db.execute("PRAGMA user_version").fetchone()[0], 19)
            self.assertEqual(restored_db.execute("SELECT interactive FROM sessions WHERE id='s1'").fetchone()[0], 0)
            self.assertEqual(
                restored_db.execute("SELECT run_id,step_id,status,answer_json FROM user_questions WHERE id='q19'").fetchone(),
                ("r19", "step19", "needs_input", None),
            )
            self.assertEqual(
                restored_db.execute("SELECT outcome,answer_id FROM user_question_answer_operations WHERE operation_id='op19'").fetchone(),
                ("late", None),
            )
        finally:
            restored_db.close()

    def test_schema20_automation_definition_and_occurrence_roundtrip(self) -> None:
        self.conn.executescript("""
            CREATE TABLE automations(id TEXT PRIMARY KEY, session_id TEXT, revision INTEGER, enabled INTEGER, next_due_at TEXT);
            CREATE TABLE automation_runs(id TEXT PRIMARY KEY, automation_id TEXT, input_id TEXT, run_id TEXT, status TEXT, reason TEXT);
            INSERT INTO automations VALUES ('a20','s1',7,0,'2026-11-09T00:00:00.000Z');
            INSERT INTO automation_runs VALUES ('occ20','a20','input20','run20','needs_attention','process_restart');
            PRAGMA user_version=20;
        """)
        self.conn.commit()
        backup = self.backup("schema20")
        self.assertEqual(self.manifest(backup)["user_version"], 20)
        restored = self.outputs / "schema20-restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with contextlib.closing(sqlite3.connect(restored / "storage.sqlite3")) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 20)
            self.assertEqual(db.execute("SELECT * FROM automations").fetchone(),
                             ('a20', 's1', 7, 0, '2026-11-09T00:00:00.000Z'))
            self.assertEqual(db.execute("SELECT * FROM automation_runs").fetchone(),
                             ('occ20', 'a20', 'input20', 'run20', 'needs_attention', 'process_restart'))

    def test_schema21_workspace_lifecycle_and_receipt_roundtrip(self) -> None:
        self.conn.executescript("""
            CREATE TABLE workspaces(id TEXT PRIMARY KEY, canonical_path BLOB, lifecycle TEXT, revision INTEGER);
            CREATE TABLE workspace_actions(operation_id TEXT PRIMARY KEY, workspace_id TEXT REFERENCES workspaces(id), digest TEXT, actor TEXT, result_json TEXT, created_at TEXT);
            INSERT INTO workspaces VALUES ('w21',x'2f6f726967696e616c','archived',7);
            INSERT INTO workspace_actions VALUES ('op21','w21','digest21','operator','{"changed":true}','2026-11-08T00:00:00Z');
            PRAGMA user_version=21;
        """)
        self.conn.commit()
        backup = self.backup("schema21")
        self.assertEqual(self.manifest(backup)["user_version"], 21)
        restored = self.outputs / "schema21-restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with contextlib.closing(sqlite3.connect(restored / "storage.sqlite3")) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 21)
            self.assertEqual(db.execute("SELECT * FROM workspaces").fetchone(), ('w21', b'/original', 'archived', 7))
            self.assertEqual(db.execute("SELECT * FROM workspace_actions").fetchone(),
                             ('op21', 'w21', 'digest21', 'operator', '{"changed":true}', '2026-11-08T00:00:00Z'))

    def test_schema22_distinct_identities_and_selection_roundtrip(self) -> None:
        self.conn.executescript("""
            CREATE TABLE workspaces(id TEXT PRIMARY KEY, canonical_path BLOB NOT NULL, lifecycle TEXT, revision INTEGER, UNIQUE(id,canonical_path));
            CREATE UNIQUE INDEX workspaces_one_active_path ON workspaces(canonical_path) WHERE lifecycle='active';
            CREATE TABLE workspace_bindings(canonical_path BLOB PRIMARY KEY, workspace_id TEXT UNIQUE, revision INTEGER,
                FOREIGN KEY(workspace_id,canonical_path) REFERENCES workspaces(id,canonical_path) ON UPDATE CASCADE);
            INSERT INTO workspaces VALUES ('original',x'2f736861726564','archived',7),('fresh',x'2f736861726564','active',1);
            INSERT INTO workspace_bindings VALUES (x'2f736861726564','original',4);
            PRAGMA user_version=22;
        """)
        self.conn.commit()
        backup = self.backup("schema22")
        self.assertEqual(self.manifest(backup)["user_version"], 22)
        restored = self.outputs / "schema22-restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with contextlib.closing(sqlite3.connect(restored / "storage.sqlite3")) as db:
            db.execute("PRAGMA foreign_keys=ON")
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 22)
            self.assertEqual(db.execute("SELECT * FROM workspaces ORDER BY id").fetchall(),
                             [('fresh', b'/shared', 'active', 1), ('original', b'/shared', 'archived', 7)])
            self.assertEqual(db.execute("SELECT * FROM workspace_bindings").fetchone(), (b'/shared', 'original', 4))
            self.assertEqual(db.execute("PRAGMA foreign_key_check").fetchall(), [])
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute("UPDATE workspaces SET lifecycle='active' WHERE id='original'")
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute("UPDATE workspace_bindings SET canonical_path=x'2f6f74686572'")

    def test_schema23_retirement_receipts_and_reserved_ids_roundtrip(self) -> None:
        self.conn.executescript("""
            CREATE TABLE workspaces(id TEXT PRIMARY KEY);
            INSERT INTO workspaces VALUES ('workspace');
            CREATE TABLE session_retirements(session_id TEXT PRIMARY KEY, workspace_id TEXT REFERENCES workspaces(id),
                operation_id TEXT UNIQUE, plan_id TEXT, evidence_kind TEXT, evidence_sha256 TEXT, audit_sha256 TEXT,
                state TEXT, created_at TEXT, completed_at TEXT);
            CREATE TABLE retired_operation_ids(id TEXT PRIMARY KEY, session_id TEXT REFERENCES session_retirements(session_id));
            INSERT INTO session_retirements VALUES ('pending','workspace','op1','plan1','full_backup','proof1','audit1','committed','2026-11-08T00:00:00Z',NULL);
            INSERT INTO session_retirements VALUES ('complete','workspace','op2','plan2','record_archive','proof2','audit2','completed','2026-11-08T00:00:00Z','2026-11-08T00:01:00Z');
            INSERT INTO retired_operation_ids VALUES ('old-creation','pending'),('old-event','complete');
            PRAGMA user_version=23;
        """)
        audit = self.data / "maintenance" / "session-retirement" / "op1"
        audit.mkdir(mode=0o700, parents=True)
        (audit / "intent.json").write_text('{"preservation":"fixture"}\n')
        self.conn.commit()
        expected = self.conn.execute("SELECT * FROM session_retirements ORDER BY session_id").fetchall()
        backup = self.backup("schema23")
        self.assertEqual(self.manifest(backup)["user_version"], 23)
        restored = self.outputs / "schema23-restored"
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with contextlib.closing(sqlite3.connect(restored / "storage.sqlite3")) as db:
            self.assertEqual(db.execute("PRAGMA user_version").fetchone()[0], 23)
            self.assertEqual(db.execute("SELECT * FROM session_retirements ORDER BY session_id").fetchall(), expected)
            self.assertEqual(db.execute("SELECT * FROM retired_operation_ids ORDER BY id").fetchall(),
                             [("old-creation", "pending"), ("old-event", "complete")])
            self.assertEqual(db.execute("PRAGMA foreign_key_check").fetchall(), [])
            self.assertEqual(db.execute("SELECT count(*) FROM sessions WHERE id IN ('pending','complete')").fetchone()[0], 0)
        self.assertEqual((restored / "maintenance/session-retirement/op1/intent.json").read_bytes(),
                         (audit / "intent.json").read_bytes())

    def test_schema24_queued_image_metadata_and_original_asset_roundtrip(self) -> None:
        import base64
        import hashlib
        original = base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=')
        sha = hashlib.sha256(original).hexdigest()
        images = json.dumps([{'source': {'path': 'images/original.png'}, 'asset': {'sha256': sha, 'bytes': len(original)},
                              'media_type': 'image/png', 'width': 1, 'height': 1}])
        self.conn.execute("CREATE TABLE inputs(id TEXT PRIMARY KEY, session_id TEXT REFERENCES sessions(id), images_json TEXT NOT NULL DEFAULT '[]')")
        self.conn.execute("INSERT INTO inputs VALUES ('pending-image','s1',?)", (images,))
        self.conn.execute('PRAGMA user_version=24')
        self.conn.commit()
        (self.data / 'assets' / sha).write_bytes(original)
        backup = self.backup('schema24')
        self.assertEqual(self.manifest(backup)['user_version'], 24)
        restored = self.outputs / 'schema24-restored'
        result = self.run_cli('restore', '--backup', str(backup), '--output', str(restored))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        with contextlib.closing(sqlite3.connect(restored / 'storage.sqlite3')) as db:
            self.assertEqual(db.execute('PRAGMA user_version').fetchone()[0], 24)
            self.assertEqual(db.execute('SELECT images_json FROM inputs').fetchone()[0], images)
        self.assertEqual((restored / 'assets' / sha).read_bytes(), original)

    def test_busy_instance_lock_fails_without_output_and_releases(self) -> None:
        output = self.outputs / "busy"
        with self.lock.open("rb+") as held:
            fcntl.flock(held.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_cli("backup", "--data-dir", str(self.data), "--output", str(output))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("busy", (result.stdout + result.stderr).lower())
            self.assertFalse(output.exists())
        result = self.run_cli("backup", "--data-dir", str(self.data), "--output", str(output))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def _document_fixture(self, state="consumed"):
        def uid():
            return str(uuid.uuid4())

        workspace, session, operation, created_id, input_id, input_operation, document, upload, snapshot = (
            uid() for _ in range(9)
        )
        at = "2026-11-10T01:02:03.123456789Z"
        original = "  original snow 雪\n"
        raw = b"%PDF-1.4\nfixture original\n%%EOF\n"
        digest = hashlib.sha256(raw).hexdigest()
        asset_rel = f"assets/{workspace}/{digest}"
        asset_path = self.data / asset_rel
        asset_path.parent.mkdir()
        asset_path.write_bytes(raw)
        metadata = {
            "document_id": document, "upload_id": upload, "format": "pdf",
            "media_type": "application/pdf", "asset": {"sha256": digest, "bytes": len(raw)},
        }

        def event(event_id, seq, kind, payload):
            return {
                "schema_version": 2, "event_id": event_id, "session_id": session, "seq": str(seq),
                "type": kind, "created_at": at, "payload": payload,
            }

        creation = event(created_id, 1, "session.created", {
            "operation_id": operation,
            "session": {"id": session, "workspace_id": workspace, "title": "fixture",
                        "status": "idle", "created_at": at, "updated_at": at, "interactive": True},
        })
        source = event(input_id, 2, "user.message", {
            "input_id": input_id, "operation_id": input_operation, "origin": "user",
            "created_at": at, "timezone": "UTC", "rendering_version": 1,
            "original_content": original, "documents": [metadata],
        })
        request = event(snapshot, 3, "request.snapshot", {
            "purpose": "main", "input_ids": [input_id], "non_attachment_metric": 1.25,
        })
        events = [creation]
        if state != "queued":
            events.extend([source, request])
        self.conn.executescript("""
            DELETE FROM sessions;
            ALTER TABLE sessions ADD COLUMN workspace_id TEXT;
            ALTER TABLE sessions ADD COLUMN created_at TEXT;
            CREATE TABLE operations(operation_id TEXT PRIMARY KEY, workspace_id TEXT, session_id TEXT,
                                    event_id TEXT, state TEXT, event_json TEXT);
            CREATE TABLE journal_heads(session_id TEXT PRIMARY KEY, seq INTEGER, event_id TEXT, digest TEXT);
            CREATE TABLE inputs(id TEXT PRIMARY KEY, session_id TEXT, operation_id TEXT, content TEXT,
                                created_at TEXT, consumed_by TEXT, origin TEXT, UNIQUE(session_id,id));
            CREATE TABLE input_documents(
                session_id TEXT NOT NULL REFERENCES sessions(id),
                input_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL CHECK(ordinal BETWEEN 0 AND 1),
                document_id TEXT NOT NULL,
                upload_id TEXT NOT NULL UNIQUE,
                format TEXT NOT NULL CHECK(format IN ('docx','xlsx','pptx','pdf')),
                sha256 TEXT NOT NULL, bytes INTEGER NOT NULL CHECK(bytes BETWEEN 1 AND 8388608),
                PRIMARY KEY(input_id,ordinal), UNIQUE(session_id,document_id),
                FOREIGN KEY(session_id,input_id) REFERENCES inputs(session_id,id)
            );
            PRAGMA user_version=25;
            PRAGMA foreign_keys=ON;
        """)
        self.conn.execute("INSERT INTO sessions VALUES (?,?,?,?)", (session, "fixture", workspace, at))
        self.conn.execute("INSERT INTO inputs VALUES (?,?,?,?,?,?,?)",
                          (input_id, session, input_operation, original, at,
                           snapshot if state == "consumed" else None, "user"))
        self.conn.execute("INSERT INTO input_documents VALUES (?,?,?,?,?,?,?,?)",
                          (session, input_id, 0, document, upload, "pdf", digest, len(raw)))
        journal_rel = f"sessions/{session}/events.jsonl"
        (self.data / journal_rel).parent.mkdir()
        self._write_document_journal(self.data, journal_rel, events, self.conn)
        self.conn.execute("INSERT INTO operations VALUES (?,?,?,?,?,?)",
                          (operation, workspace, session, created_id, "completed", json.dumps(creation)))
        self.conn.commit()
        return journal_rel, asset_rel, events

    def _write_document_journal(self, root, journal_rel, events, conn):
        for event in events:
            unsigned = {key: value for key, value in event.items() if key != "checksum"}
            canonical = json.dumps(unsigned, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode()
            event["checksum"] = hashlib.sha256(canonical).hexdigest()
        last = events[-1]
        path = root / journal_rel
        path.write_bytes(b"".join(
            json.dumps(event, ensure_ascii=False, separators=(",", ":")).encode() + b"\n"
            for event in events
        ))
        conn.execute("INSERT OR REPLACE INTO journal_heads VALUES (?,?,?,?)",
                     (last["session_id"], int(last["seq"]), last["event_id"], last["checksum"]))

    def _rehash_document_backup(self, backup, changed):
        manifest = self.manifest(backup)
        for entry in manifest["files"]:
            if entry["path"] in changed:
                path = backup / entry["path"]
                data = path.read_bytes()
                entry.update(sha256=hashlib.sha256(data).hexdigest(), bytes=len(data))
                if entry["path"] == "storage.sqlite3":
                    manifest["sqlite"].update(sha256=entry["sha256"], bytes=entry["bytes"])
        manifest["total_bytes"] = sum(entry["bytes"] for entry in manifest["files"])
        self.write_manifest(backup, manifest)


    def _root_image_fixture(self, *, primary=False):
        import struct
        import zlib
        journal, _, events = self._document_fixture(state="queued")
        session = events[0]["session_id"]
        workspace = events[0]["payload"]["session"]["workspace_id"]
        root_path = "/approved/images"
        root_id = str(uuid.UUID(bytes=hashlib.sha256(
            b"progressive-agent/workspace-root/v1\0" + uuid.UUID(workspace).bytes + root_path.encode()
        ).digest()[:16]))
        run, step, call, result_id, snapshot = (str(uuid.uuid4()) for _ in range(5))
        def chunk(kind, body):
            return (struct.pack(">I", len(body)) + kind + body
                    + struct.pack(">I", zlib.crc32(kind + body)))
        png = (b"\x89PNG\r\n\x1a\n"
               + chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 6, 0, 0, 0))
               + chunk(b"IDAT", zlib.compress(bytes([0, 20, 40, 60, 255]))) + chunk(b"IEND", b""))
        private = f"root-images/v1/{workspace}/{session}/{call}.png"
        target = self.data / private
        target.parent.mkdir(parents=True, mode=0o700)
        target.write_bytes(png)
        record = dict(version=2 if primary else 1,workspace_id=workspace,session_id=session,
            root=dict(root_id=root_id,root_path=root_path),path="picture.jpg",run_id=run,step_id=step,
            call_id=call,primary_result_event_id=result_id,source_sha256="a"*64,source_bytes=200,
            normalized_sha256=hashlib.sha256(png).hexdigest(),normalized_bytes=len(png),
            media_type="image/png",width=1,height=1)
        def asset(value):
            raw = json.dumps(value, sort_keys=True, separators=(",", ":")).encode()
            digest = hashlib.sha256(raw).hexdigest()
            path = self.data / f"assets/{workspace}/{digest}"
            path.write_bytes(raw)
            return dict(sha256=digest, bytes=len(raw))
        tool = {"name":"root_image_read"}
        if primary:
            tool["parameters"] = {"required": ["path"]}
        tools = asset([{"type":"function","function":tool}])
        registry = asset([{"type":"function","function":dict(tool, name="root.image.read")}])
        permission = dict(root=record["root"], access="image_read")
        args = dict(path="picture.jpg")
        if primary:
            permission["owner_session_id"] = session
        else:
            args["root_id"] = root_id
        args = json.dumps(args, separators=(",", ":"))
        plan_hash = "b"*64
        identity = dict(run_id=run,step_id=step,call_id=call)
        outcome = dict(status="completed",effect="read",result=dict(root_image=record),artifacts=[])
        compact = json.dumps(outcome["result"], ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()
        payloads = [
            ("request.snapshot", snapshot, dict(run_id=run,step_id=step,purpose="main",input_ids=[],
                tools_asset=tools,tool_registry_asset=registry,tool_name_mapping={"root_image_read":"root.image.read"})),
            ("model.response", str(uuid.uuid4()), dict(run_id=run,step_id=step,purpose="main",snapshot_event_id=snapshot,
                message=dict(role="assistant",content=None,tool_calls=[dict(id="image-1",type="function",
                    function=dict(name="root_image_read",arguments=args))]),
                call_slots=[dict(index=0,call_id=call,primary_result_event_id=result_id,provider_tool_id="image-1",
                    name="root.image.read",provider_tool_name="root_image_read",raw_arguments=args)])),
            ("tool.intent", str(uuid.uuid4()), dict(**identity,plan_hash=plan_hash,
                plan=dict(**identity,name="root.image.read",risk="allow",arguments=json.loads(args),plan_hash=plan_hash))),
            ("tool.started", str(uuid.uuid4()), dict(**identity,plan_hash=plan_hash)),
            ("audit.note", str(uuid.uuid4()), dict(**identity,action="session_history_read",version=7,
                workspace_id=workspace,consumer_session_id=session,source_session_ids=[],
                source_permissions=[permission],grant_ids=[root_id if primary else str(uuid.uuid4())],
                method="root.image.read",result_bytes=len(compact),result_sha256=hashlib.sha256(compact).hexdigest())),
            ("tool.result", result_id, dict(call_id=call,primary_result_event_id=result_id,provider_tool_id="image-1",
                run_id=run,step_id=step,tool_layer_failure=False,format_error=False,
                status="completed",effect="read",root_image=record,
                message=dict(role="tool",tool_call_id="image-1",content=json.dumps(outcome)))),
        ]
        for kind, eid, payload in payloads:
            events.append(dict(schema_version=2,event_id=eid,session_id=session,seq=str(len(events)+1),
                               type=kind,created_at=events[0]["created_at"],payload=payload))
        self.conn.executescript("CREATE TABLE session_retirements(session_id TEXT PRIMARY KEY,workspace_id TEXT); PRAGMA user_version=26;")
        self._write_document_journal(self.data,journal,events,self.conn)
        self.conn.commit()
        return journal, private, events, record, png

    def test_schema26_private_png_roundtrip_and_legacy_format_fence(self):
        journal, private, events, record, png = self._root_image_fixture()
        archived = self.backup("root-image")
        manifest = backup_tool.verify(archived)
        self.assertEqual((manifest["format"],manifest["user_version"]), (2,26))
        self.assertEqual(backup_tool._verify_root_images(archived,manifest["files"],2),1)
        restored = self.outputs / "root-restored"
        backup_tool.restore(archived,restored)
        self.assertEqual((restored/private).read_bytes(),png)
        manifest["format"],manifest["schema"] = 1,"offline-backup/1"
        self.write_manifest(archived,manifest)
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.verify(archived)

    def test_primary_workspace_private_png_backup_keeps_session_binding(self):
        journal, private, events, _, png = self._root_image_fixture(primary=True)
        archived = self.backup("primary-image")
        manifest = backup_tool.verify(archived)
        self.assertEqual(backup_tool._verify_root_images(archived, manifest["files"], 2), 1)
        self.assertEqual((archived / private).read_bytes(), png)
        audit = next(event for event in events if event["type"] == "audit.note")
        audit["payload"]["source_permissions"][0]["owner_session_id"] = str(uuid.uuid4())
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        result = self.run_cli("backup", "--data-dir", str(self.data), "--output",
                              str(self.outputs / "foreign-owner-primary-image"))
        self.assertEqual(result.returncode, 2)
        self.assertIn("invalid image audit", result.stderr)

    def test_schema26_private_description_does_not_change_the_business_plan(self):
        journal, _, events, record, _ = self._root_image_fixture()
        response = events[2]["payload"]
        call = response["message"]["tool_calls"][0]["function"]
        slot = response["call_slots"][0]
        arguments = dict(root_id=record["root"]["root_id"], path=record["path"],
                         description="Inspect the example image")
        call["arguments"] = slot["raw_arguments"] = json.dumps(arguments)
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        archived = self.backup("private-description")
        manifest = backup_tool.verify(archived)
        self.assertEqual(backup_tool._verify_root_images(archived, manifest["files"], 2), 1)

        arguments["description"] = "A different purpose"
        call["arguments"] = json.dumps(arguments)
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data, self.outputs/"private-description-mismatch")

    def test_schema26_private_binding_rejects_hidden_result_and_duplicate_audit(self):
        journal, private, events, record, png = self._root_image_fixture()
        original = events[-1]["payload"]
        original.pop("root_image")
        original["message_asset"] = original.pop("message")
        self._write_document_journal(self.data,journal,events,self.conn); self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"hidden-private-result")
        original.pop("message_asset")
        original.update(root_image=record,message=dict(role="tool",tool_call_id="image-1",
            content=json.dumps(dict(status="completed",effect="read",result=dict(root_image=record),artifacts=[]))))
        duplicate = json.loads(json.dumps(events[-2]))
        duplicate["event_id"] = str(uuid.uuid4())
        events.insert(len(events)-1,duplicate)
        for index,event in enumerate(events): event["seq"]=str(index+1)
        self._write_document_journal(self.data,journal,events,self.conn); self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"duplicate-private-audit")


    def test_schema26_actual_message_and_frozen_tools_cannot_be_forged(self):
        journal, private, events, record, png = self._root_image_fixture()
        response = events[2]["payload"]
        response["message"]["tool_calls"][0]["function"]["name"] = "help"
        self._write_document_journal(self.data,journal,events,self.conn); self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"different-actual-call")
        response["message"]["tool_calls"][0]["function"]["name"] = "root_image_read"
        raw = b"[]"; digest=hashlib.sha256(raw).hexdigest()
        (self.data/f"assets/{record['workspace_id']}/{digest}").write_bytes(raw)
        events[1]["payload"]["tools_asset"] = dict(sha256=digest,bytes=len(raw))
        self._write_document_journal(self.data,journal,events,self.conn); self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"missing-real-tool")


    def test_schema26_completed_result_identity_and_failure_flags_are_exact(self):
        journal, private, events, record, png = self._root_image_fixture()
        payload = events[-1]["payload"]
        for index, (key, replacement) in enumerate((
            ("run_id",None),("run_id",str(uuid.uuid4())),("step_id",None),
            ("step_id",str(uuid.uuid4())),("tool_layer_failure",True),("format_error",True),
        )):
            original = payload[key]
            if replacement is None:
                del payload[key]
            else:
                payload[key] = replacement
            self._write_document_journal(self.data,journal,events,self.conn); self.conn.commit()
            with self.assertRaises(backup_tool.BackupError):
                backup_tool.backup(self.data,self.outputs/f"bad-outer-{index}")
            payload[key] = original


    # Draft: insert these methods before the existing schema26 denied-image case.
    def _ssh_fixture(self):
        import base64
        journal, private, events, record, _png = self._root_image_fixture()
        (self.data / private).unlink()
        workspace, session = record["workspace_id"], record["session_id"]
        source = dict(workspace_id=workspace, connection_id="fixture",
                      configuration_sha256="c" * 64, host="127.0.0.1", port=22,
                      user="tester", host_key_sha256="SHA256:" + base64.b64encode(b"x" * 32).decode().rstrip("="),
                      scope="account_readonly", execute=False)
        args = dict(connection_id="fixture", path="/fixture.txt")
        value = dict(source=source, path="/fixture.txt", canonical_path_observed="/fixture.txt",
                     observed_at="2026-11-11T00:00:00Z", text="hello", bytes=5,
                     sha256=backup_tool._hash(b"hello"), attributes=dict(type="file", size=5))
        refs = []
        for name in ("ssh_read", "ssh.read"):
            raw = json.dumps([dict(type="function", function=dict(name=name))], separators=(",", ":")).encode()
            digest = backup_tool._hash(raw)
            (self.data / f"assets/{workspace}/{digest}").write_bytes(raw)
            refs.append(dict(sha256=digest, bytes=len(raw)))
        events[1]["payload"].update(tools_asset=refs[0], tool_registry_asset=refs[1],
                                    tool_name_mapping={"ssh_read": "ssh.read"})
        response = events[2]["payload"]
        response["call_slots"][0].update(name="ssh.read", provider_tool_name="ssh_read",
                                          raw_arguments=json.dumps(args, separators=(",", ":")))
        response["message"]["tool_calls"][0]["function"].update(
            name="ssh_read", arguments=response["call_slots"][0]["raw_arguments"])
        events[3]["payload"] = dict(run_id=record["run_id"], step_id=record["step_id"],
            call_id=record["call_id"], plan_hash="b" * 64,
            plan=dict(name="ssh.read", call_id=record["call_id"], arguments=args, risk="ask",
                      risk_reasons=[], summary={}, plan_hash="b" * 64, ssh=source))
        events[4]["payload"]["plan_hash"] = "b" * 64
        grants = events[5]["payload"]["grant_ids"]
        raw = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
        events[5]["payload"] = dict(action="session_history_read", version=8,
            workspace_id=workspace, consumer_session_id=session, source_session_ids=[],
            source_permissions=[dict(ssh=source, access="ssh_read")], grant_ids=grants,
            run_id=record["run_id"], step_id=record["step_id"], call_id=record["call_id"],
            method="ssh.read", result_bytes=len(raw), result_sha256=backup_tool._hash(raw))
        result = events[6]["payload"]
        for key in ("root_image", "run_id", "step_id"):
            result.pop(key, None)
        result["message"]["content"] = json.dumps(dict(status="completed", effect="read", result=value,
                                                       artifacts=[]), separators=(",", ":"), ensure_ascii=False)
        self.conn.execute("PRAGMA user_version=27")
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        return journal, events, source

    def test_schema27_ssh_text_backup_verify_restore_preserves_typed_audit(self):
        journal, events, source = self._ssh_fixture()
        archived = self.backup("ssh-text-v27")
        manifest = backup_tool.verify(archived)
        self.assertEqual(manifest["format"], 2)
        self.assertEqual(manifest["user_version"], 27)
        entries = {entry["path"]: entry for entry in manifest["files"]}
        self.assertEqual(backup_tool._verify_ssh_history(archived, entries, source["workspace_id"],
                         events[0]["session_id"], events, 27), 1)
        restored = self.outputs / "ssh-restored"
        backup_tool.restore(archived, restored)
        self.assertEqual((restored / journal).read_bytes(), (self.data / journal).read_bytes())

    def test_schema28_backup_verify_restore_preserves_kb_archive_columns(self):
        self._ssh_fixture()  # v28 remains compatible with v27 SSH event validation.
        self.conn.executescript("""
            CREATE TABLE kb_proposals (id TEXT PRIMARY KEY, archived_at TEXT);
            INSERT INTO kb_proposals VALUES ('proposal', '2026-11-22T00:00:00Z');
            PRAGMA user_version=28;
        """)
        archived = self.backup("kb-v28")
        self.assertEqual(backup_tool.verify(archived)["user_version"], 28)
        restored = self.outputs / "kb-restored"
        backup_tool.restore(archived, restored)
        restored_db = sqlite3.connect(restored / self.db.name)
        try:
            self.assertEqual(restored_db.execute("SELECT archived_at FROM kb_proposals").fetchone(),
                             ("2026-11-22T00:00:00Z",))
        finally:
            restored_db.close()

    def _ssh_exec_fixture(self):
        import base64
        journal, private, events, record, _png = self._root_image_fixture()
        (self.data / private).unlink()
        workspace, session = record["workspace_id"], record["session_id"]
        source = dict(workspace_id=workspace, connection_id="fixture",
                      configuration_sha256="c" * 64, host="127.0.0.1", port=22,
                      user="tester", host_key_sha256="SHA256:" + base64.b64encode(b"x" * 32).decode().rstrip("="),
                      scope="account_readonly", execute=True)
        args = dict(connection_id="fixture", command="printf hello")
        value = dict(source=source, command="printf hello", observed_at="2026-11-11T00:00:00Z",
                     exit_code=0, stdout="hello", stderr="", stdout_truncated=False, stderr_truncated=False)
        refs = []
        for name in ("ssh_exec", "ssh.exec"):
            raw = json.dumps([dict(type="function", function=dict(name=name))], separators=(",", ":")).encode()
            digest = backup_tool._hash(raw)
            (self.data / f"assets/{workspace}/{digest}").write_bytes(raw)
            refs.append(dict(sha256=digest, bytes=len(raw)))
        events[1]["payload"].update(tools_asset=refs[0], tool_registry_asset=refs[1],
                                    tool_name_mapping={"ssh_exec": "ssh.exec"})
        response = events[2]["payload"]
        response["call_slots"][0].update(name="ssh.exec", provider_tool_name="ssh_exec",
                                          raw_arguments=json.dumps(args, separators=(",", ":")))
        response["message"]["tool_calls"][0]["function"].update(
            name="ssh_exec", arguments=response["call_slots"][0]["raw_arguments"])
        events[3]["payload"] = dict(run_id=record["run_id"], step_id=record["step_id"],
            call_id=record["call_id"], plan_hash="b" * 64,
            plan=dict(name="ssh.exec", call_id=record["call_id"], arguments=args, risk="ask",
                      risk_reasons=[], summary={}, plan_hash="b" * 64, ssh=source))
        events[4]["payload"]["plan_hash"] = "b" * 64
        grants = events[5]["payload"]["grant_ids"]
        raw = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
        events[5]["payload"] = dict(action="session_history_read", version=8,
            workspace_id=workspace, consumer_session_id=session, source_session_ids=[],
            source_permissions=[dict(ssh=source, access="ssh_read")], grant_ids=grants,
            run_id=record["run_id"], step_id=record["step_id"], call_id=record["call_id"],
            method="ssh.exec", result_bytes=len(raw), result_sha256=backup_tool._hash(raw))
        result = events[6]["payload"]
        for key in ("root_image", "run_id", "step_id"):
            result.pop(key, None)
        result.update(status="completed", effect="write", tool_layer_failure=False, format_error=False)
        result["message"]["content"] = json.dumps(dict(status="completed", effect="write", result=value,
                                                       artifacts=[]), separators=(",", ":"), ensure_ascii=False)
        self.conn.execute("PRAGMA user_version=27")
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        return journal, events, source

    def test_schema27_ssh_exec_backup_verify_restore_preserves_exec_audit(self):
        journal, events, source = self._ssh_exec_fixture()
        archived = self.backup("ssh-exec-v27")
        manifest = backup_tool.verify(archived)
        entries = {entry["path"]: entry for entry in manifest["files"]}
        self.assertEqual(backup_tool._verify_ssh_history(archived, entries, source["workspace_id"],
                         events[0]["session_id"], events, 27), 1)
        restored = self.outputs / "ssh-exec-restored"
        backup_tool.restore(archived, restored)
        self.assertEqual((restored / journal).read_bytes(), (self.data / journal).read_bytes())

    def test_schema27_ssh_exec_result_requires_execute_source_and_bounded_streams(self):
        _journal, events, source = self._ssh_exec_fixture()
        value = json.loads(events[6]["payload"]["message"]["content"])["result"]
        for edit in (lambda v: v["source"].update(execute=False),
                     lambda v: v.update(stdout="x" * (48 * 1024 + 1)),
                     lambda v: v.update(command="")):
            candidate = json.loads(json.dumps(value))
            edit(candidate)
            with self.assertRaises(backup_tool.BackupError):
                backup_tool._ssh_result("ssh.exec", candidate, source["workspace_id"])

    def test_schema27_guessed_unexposed_ssh_denial_can_backup_without_dependency(self):
        journal, events, source = self._ssh_fixture()
        result = events[-1]
        events = events[:3] + [result]
        events[1]["payload"]["tool_name_mapping"] = {}
        result["payload"].update(status="failed", effect="none")
        for index, event in enumerate(events):
            event["seq"] = str(index + 1)
        result["payload"]["message"]["content"] = json.dumps(dict(
            status="failed", effect="none", result=dict(code="unsupported_tool"), artifacts=[]))
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        archived = self.backup("ssh-unexposed-denied")
        manifest = backup_tool.verify(archived)
        entries = {entry["path"]: entry for entry in manifest["files"]}
        self.assertEqual(backup_tool._verify_ssh_history(archived, entries, source["workspace_id"],
                         events[0]["session_id"], events, 27), 0)

    def test_schema27_ssh_completed_slot_rename_cannot_drop_dependency(self):
        journal, events, _source = self._ssh_fixture()
        slot = events[2]["payload"]["call_slots"][0]
        slot.update(name="file.read", provider_tool_name="file_read")
        events[2]["payload"]["message"]["tool_calls"][0]["function"]["name"] = "file_read"
        for index, candidate in enumerate((events, [event for i,event in enumerate(events) if i not in (3,5)])):
            for seq,event in enumerate(candidate): event["seq"] = str(seq+1)
            self._write_document_journal(self.data, journal, candidate, self.conn)
            self.conn.commit()
            with self.assertRaises(backup_tool.BackupError):
                backup_tool.backup(self.data, self.outputs / ("ssh-renamed-" + str(index)))

    def test_schema27_ssh_completed_audit_source_and_manifest_negatives(self):
        journal, events, source = self._ssh_fixture()
        # Every failure is a new independently named backup output, no overwrite.
        changes = [
            (5, "version", 7),
            (5, "result_sha256", "0" * 64),
            (5, "method", "root.file.read"),
            (6, "primary_result_event_id", str(uuid.uuid4())),
            (6, "format_error", True),
        ]
        for index, (event, key, replacement) in enumerate(changes):
            original = events[event]["payload"][key]
            events[event]["payload"][key] = replacement
            self._write_document_journal(self.data, journal, events, self.conn)
            self.conn.commit()
            with self.assertRaises(backup_tool.BackupError):
                backup_tool.backup(self.data,self.outputs/f"bad-ssh-{index}")
            events[event]["payload"][key] = original
        events[3]["payload"]["plan"]["ssh"] = dict(source, configuration_sha256="d" * 64)
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"bad-ssh-plan-source")

    def test_schema27_ssh_never_downgrades_to_schema26(self):
        journal, events, _source = self._ssh_fixture()
        self.conn.execute("PRAGMA user_version=26")
        self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"ssh-audit8-in-schema26")

    def test_ssh_source_defaults_missing_execute_to_false(self):
        _journal, _events, source = self._ssh_fixture()
        legacy = {key: value for key, value in source.items() if key != "execute"}
        parsed = json.loads(backup_tool._ssh_source(legacy, source["workspace_id"]))
        self.assertFalse(parsed["execute"])

    def test_ssh_closed_result_does_not_accept_credential_fields(self):
        _journal, events, source = self._ssh_fixture()
        value = json.loads(events[6]["payload"]["message"]["content"])["result"]
        value["source"]["identity_file"] = "/never/expose/key"
        with self.assertRaises(backup_tool.BackupError):
            backup_tool._ssh_result("ssh.read", value, source["workspace_id"])

    def test_schema26_version_guard_rejects_schema27_before_verifying_text(self):
        # This unit probes the version guard only. It does not pretend to run a
        # genuine old binary/script; actual frozen-old acceptance is separate.
        import importlib.util
        self._ssh_fixture()
        archived = self.backup("ssh-old-guard")
        source = Path(backup_tool.__file__).read_text().replace(
            f"MAX_SUPPORTED_USER_VERSION = {backup_tool.MAX_SUPPORTED_USER_VERSION}",
            "MAX_SUPPORTED_USER_VERSION = 26", 1)
        old_path = self.outputs / "simulated-old-version-guard.py"
        old_path.write_text(source)
        spec = importlib.util.spec_from_file_location("old_version_guard", old_path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        with self.assertRaisesRegex(module.BackupError, "unsupported SQLite user_version 27"):
            module.verify(archived)


    def test_schema26_denied_mixed_unexposed_image_call_is_not_a_private_binding(self):
        journal, private, events, record, png = self._root_image_fixture()
        (self.data/private).unlink()
        events = [event for index,event in enumerate(events) if index not in (3,4,5)]
        response=events[2]["payload"]
        help_call,help_result=str(uuid.uuid4()),str(uuid.uuid4())
        response["message"]["tool_calls"].append(dict(id="help-1",type="function",
            function=dict(name="help",arguments="{}")))
        response["call_slots"].append(dict(index=1,call_id=help_call,primary_result_event_id=help_result,
            provider_tool_id="help-1",name="help",provider_tool_name="help",raw_arguments="{}"))
        help_tools=json.dumps([{"type":"function","function":{"name":"help"}}],separators=(",",":")).encode()
        digest=hashlib.sha256(help_tools).hexdigest()
        (self.data/f"assets/{record['workspace_id']}/{digest}").write_bytes(help_tools)
        events[1]["payload"].update(tools_asset=dict(sha256=digest,bytes=len(help_tools)),
            tool_registry_asset=dict(sha256=digest,bytes=len(help_tools)),tool_name_mapping={"help":"help"})
        result=events[-1]["payload"]
        result.pop("root_image")
        result.update(status="denied",effect="none")
        result["message"]["content"]=json.dumps(dict(status="denied",effect="none",
            result=dict(code="root_image_not_available",format_error=False),artifacts=[]))
        events.append(dict(schema_version=2,event_id=help_result,session_id=record["session_id"],
            seq="5",type="tool.result",created_at=events[0]["created_at"],
            payload=dict(call_id=help_call,primary_result_event_id=help_result,provider_tool_id="help-1",
                status="completed",effect="read",message=dict(role="tool",tool_call_id="help-1",content="help"))))
        for index,event in enumerate(events):event["seq"]=str(index+1)
        self._write_document_journal(self.data,journal,events,self.conn);self.conn.commit()
        archived=self.backup("denied-mixed-root-image")
        manifest=backup_tool.verify(archived)
        self.assertEqual(backup_tool._verify_root_images(archived,manifest["files"],2),0)
        result["status"]="completed"
        self._write_document_journal(self.data,journal,events,self.conn);self.conn.commit()
        with self.assertRaises(backup_tool.BackupError):
            backup_tool.backup(self.data,self.outputs/"completed-missing-private-sidecar")

    def test_normalized_private_png_rejects_metadata_depth_and_trailing_bytes(self):
        import struct
        import zlib
        _, _, _, record, png = self._root_image_fixture()
        def bind(raw):
            return dict(record,normalized_bytes=len(raw),normalized_sha256=hashlib.sha256(raw).hexdigest())
        body = b"note"
        text = struct.pack(">I",len(body))+b"tEXt"+body+struct.pack(">I",zlib.crc32(b"tEXt"+body))
        deep = bytearray(png); deep[24]=16
        for raw in (png[:33]+text+png[33:],bytes(deep),png+b"x",png[:-1]):
            with self.assertRaises(backup_tool.BackupError):
                backup_tool._verify_normalized_root_png(raw,bind(raw))

    def test_legacy_format1_without_private_images_still_verifies(self):
        archived = self.backup("legacy-format")
        manifest=self.manifest(archived)
        manifest["format"],manifest["schema"]=1,"offline-backup/1"
        self.write_manifest(archived,manifest)
        self.assertEqual(backup_tool.verify(archived)["format"],1)

    def test_schema25_consumed_document_roundtrip_and_crash_gap(self):
        journal, asset, events = self._document_fixture()
        original = self.backup("schema25-consumed")
        self.assertEqual(backup_tool.verify(original)["user_version"], 25)
        restored = self.outputs / "restored-schema25"
        backup_tool.restore(original, restored)
        self.assertEqual((restored / asset).read_bytes(), (self.data / asset).read_bytes())

        self.conn.execute("UPDATE inputs SET consumed_by=NULL")
        # Verify a long-original representation and a snapshot committed
        # before its SQL bookkeeping was recorded.
        payload = events[1]["payload"]
        text = payload.pop("original_content").encode("utf-8")
        digest = hashlib.sha256(text).hexdigest()
        original_path = (self.data / asset).with_name(digest)
        original_path.write_bytes(text)
        payload["original_content_asset"] = {"sha256": digest, "bytes": len(text)}
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        gap = self.backup("schema25-crash-gap")
        self.assertEqual(backup_tool.verify(gap)["user_version"], 25)

    def test_schema25_journal_finite_numbers_and_saved_head_receipt(self):
        journal, _, events = self._document_fixture()
        events[-1]["payload"]["non_attachment_metric"] = 100.0
        self._write_document_journal(self.data, journal, events, self.conn)
        self.conn.commit()
        path = self.data / journal
        canonical = path.read_bytes()
        self.assertIn(b'"non_attachment_metric":100.0', canonical)
        verified = self.backup("schema25-canonical-number")
        self.assertEqual(backup_tool.verify(verified)["user_version"], 25)
        alternate = canonical.replace(b'"non_attachment_metric":100.0', b'"non_attachment_metric":1e+02')
        path.write_bytes(alternate)
        verified = self.backup("schema25-equivalent-exponent")
        self.assertEqual(backup_tool.verify(verified)["user_version"], 25)
        for spelling in (b"NaN", b"Infinity", b"1e999"):
            with self.subTest(spelling=spelling):
                path.write_bytes(alternate.replace(b"1e+02", spelling))
                output = self.outputs / f"non-finite-{spelling.decode()}"
                with self.assertRaisesRegex(backup_tool.BackupError, "non-finite or overflowing"):
                    backup_tool.backup(self.data, output)
                self.assertFalse(output.exists())

        path.write_bytes(canonical)
        self.conn.execute("UPDATE journal_heads SET digest=?", ("a" * 64,))
        self.conn.commit()
        with self.assertRaisesRegex(backup_tool.BackupError, "journal differs from the database head"):
            backup_tool.backup(self.data, self.outputs / "bad-receipt")

    def test_schema25_queued_document_requires_its_original_object(self):
        _, asset, _ = self._document_fixture("queued")
        original = self.backup("queued-with-asset")
        self.assertEqual(backup_tool.verify(original)["user_version"], 25)
        (self.data / asset).unlink()
        output = self.outputs / "queued-without-asset"
        result = self.run_cli("backup", "--data-dir", str(self.data), "--output", str(output))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("required asset is absent", result.stderr)
        self.assertFalse(output.exists())

    def test_schema25_backup_and_restore_reject_semantic_conflicts_after_rehash(self):
        journal, asset, events = self._document_fixture()
        original = self.backup("verified-document")
        for case in ("source", "snapshot", "duplicate_same", "duplicate_later", "missing_source",
                     "missing_row", "missing_asset", "pending_wrong_purpose", "wrong_ordinal"):
            with self.subTest(case=case):
                changed = self.copy_backup(original, f"broken-{case}")
                revised = json.loads(json.dumps(events))
                with contextlib.closing(sqlite3.connect(changed / "storage.sqlite3")) as conn, conn:
                    if case == "source":
                        revised[1]["payload"]["original_content"] = "contradictory content"
                    if case == "snapshot":
                        conn.execute("UPDATE inputs SET consumed_by=?", (str(uuid.uuid4()),))
                    if case == "duplicate_same":
                        revised[2]["payload"]["input_ids"] *= 2
                    if case == "duplicate_later":
                        later = json.loads(json.dumps(revised[2]))
                        later.update(seq="4", event_id=str(uuid.uuid4()))
                        revised.append(later)
                    if case == "missing_source":
                        revised.pop(1)
                        revised[1]["seq"] = "2"
                        conn.execute("UPDATE inputs SET consumed_by=NULL")
                    if case == "missing_row":
                        conn.execute("DELETE FROM input_documents")
                    if case == "pending_wrong_purpose":
                        revised[2]["payload"]["purpose"] = "auto_approval"
                        conn.execute("UPDATE inputs SET consumed_by=NULL")
                    if case == "wrong_ordinal":
                        conn.execute("UPDATE input_documents SET ordinal=1")
                    self._write_document_journal(changed, journal, revised, conn)
                    self.assertEqual(conn.execute("PRAGMA quick_check").fetchone(), ("ok",))
                    self.assertEqual(conn.execute("PRAGMA foreign_key_check").fetchall(), [])
                if case == "missing_asset":
                    (changed / asset).unlink()
                    (changed / asset).parent.rmdir()
                    manifest = self.manifest(changed)
                    manifest["files"] = [entry for entry in manifest["files"] if entry["path"] != asset]
                    manifest["file_count"] -= 1
                    self.write_manifest(changed, manifest)
                self._rehash_document_backup(changed, {"storage.sqlite3", journal})
                with self.assertRaisesRegex(backup_tool.BackupError, "schema 25 document attachment"):
                    backup_tool.verify(changed)
                restored = self.outputs / f"restore-{case}"
                with self.assertRaisesRegex(backup_tool.BackupError, "schema 25 document attachment"):
                    backup_tool.restore(changed, restored)
                self.assertFalse(restored.exists())

    def test_verify_rejects_hash_path_schema_count_and_extra_files(self) -> None:
        original = self.backup()
        cases = []

        hash_bad = self.copy_backup(original, "hash-bad")
        manifest = self.manifest(hash_bad)
        manifest["files"][0]["sha256"] = "0" * 64
        self.write_manifest(hash_bad, manifest)
        cases.append(("hash", hash_bad))

        path_bad = self.copy_backup(original, "path-bad")
        manifest = self.manifest(path_bad)
        manifest["files"][0]["path"] = "../escape"
        self.write_manifest(path_bad, manifest)
        cases.append(("path", path_bad))

        schema_bad = self.copy_backup(original, "schema-bad")
        manifest = self.manifest(schema_bad)
        manifest["format"] = backup_tool.FORMAT + 1
        self.write_manifest(schema_bad, manifest)
        cases.append(("schema", schema_bad))

        future_bad = self.copy_backup(original, "future-bad")
        manifest = self.manifest(future_bad)
        manifest["user_version"] = 20
        manifest["sqlite"]["user_version"] = 20
        self.write_manifest(future_bad, manifest)
        cases.append(("future", future_bad))

        count_bad = self.copy_backup(original, "count-bad")
        manifest = self.manifest(count_bad)
        manifest["file_count"] += 1
        self.write_manifest(count_bad, manifest)
        cases.append(("count", count_bad))

        extra_bad = self.copy_backup(original, "extra-bad")
        (extra_bad / "unlisted.txt").write_text("extra")
        os.chmod(extra_bad / "unlisted.txt", 0o600)
        cases.append(("extra", extra_bad))

        for label, backup_dir in cases:
            with self.subTest(label=label):
                result = self.run_cli("verify", "--backup", str(backup_dir))
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)

    def test_verify_rejects_symlink_and_content_tamper(self) -> None:
        original = self.backup()
        symlink_bad = self.copy_backup(original, "symlink-bad")
        target = symlink_bad / "sessions/transcript.txt"
        target.unlink()
        target.symlink_to(self.root / "outside.txt")
        result = self.run_cli("verify", "--backup", str(symlink_bad))
        self.assertEqual(result.returncode, 2)

        content_bad = self.copy_backup(original, "content-bad")
        (content_bad / "sessions/transcript.txt").write_text("tampered content")
        result = self.run_cli("verify", "--backup", str(content_bad))
        self.assertEqual(result.returncode, 2)

    def test_existing_outputs_and_restore_failure_never_publish(self) -> None:
        existing = self.outputs / "existing"
        existing.mkdir()
        result = self.run_cli("backup", "--data-dir", str(self.data), "--output", str(existing))
        self.assertEqual(result.returncode, 2)
        self.assertTrue(existing.is_dir())

        backup = self.backup("good")
        restore_existing = self.outputs / "restore-existing"
        restore_existing.mkdir()
        result = self.run_cli("restore", "--backup", str(backup), "--output", str(restore_existing))
        self.assertEqual(result.returncode, 2)
        self.assertTrue(restore_existing.is_dir())

        tampered = self.copy_backup(backup, "tampered")
        (tampered / "sessions/transcript.txt").write_text("bad")
        restore_new = self.outputs / "restore-new"
        result = self.run_cli("restore", "--backup", str(tampered), "--output", str(restore_new))
        self.assertEqual(result.returncode, 2)
        self.assertFalse(restore_new.exists())

    def test_source_symlink_and_special_file_fail_without_output(self) -> None:
        symlink_data = self.root / "symlink-data"
        shutil.copytree(self.data, symlink_data, symlinks=True)
        (symlink_data / "sessions" / "link").symlink_to(self.root / "outside")
        output = self.outputs / "symlink-fail"
        result = self.run_cli("backup", "--data-dir", str(symlink_data), "--output", str(output))
        self.assertEqual(result.returncode, 2)
        self.assertFalse(output.exists())

        hardlink_data = self.root / "hardlink-data"
        shutil.copytree(self.data, hardlink_data)
        os.link(hardlink_data / "sessions" / "transcript.txt", hardlink_data / "sessions" / "copy.txt")
        output = self.outputs / "hardlink-fail"
        result = self.run_cli("backup", "--data-dir", str(hardlink_data), "--output", str(output))
        self.assertEqual(result.returncode, 2)
        self.assertFalse(output.exists())

        if hasattr(os, "mkfifo"):
            fifo_data = self.root / "fifo-data"
            shutil.copytree(self.data, fifo_data)
            os.mkfifo(fifo_data / "sessions" / "pipe")
            output = self.outputs / "fifo-fail"
            result = self.run_cli("backup", "--data-dir", str(fifo_data), "--output", str(output))
            self.assertEqual(result.returncode, 2)
            self.assertFalse(output.exists())

    def test_no_config_manifest_is_null_and_absent_data_is_rejected(self) -> None:
        backup = self.backup("no-config", config=False)
        manifest = self.manifest(backup)
        self.assertIsNone(manifest["config"])
        result = self.run_cli("verify", "--backup", str(backup))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

        missing = self.root / "missing-data"
        result = self.run_cli("backup", "--data-dir", str(missing), "--output", str(self.outputs / "missing"))
        self.assertEqual(result.returncode, 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)
