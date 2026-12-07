#!/usr/bin/env python3
"""Inspect verified cold backups of old global KBs, or stage their contents in a new host store."""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
from pathlib import Path
import shutil
import sqlite3
import sys

import offline_backup

# Each stored global row has its own scope, or belongs to an item/relation in it.
# Merge receipts belong to the source workspace. They stay in their verified backup.
TABLES = {
    "kb_categories": "scope_id=?", "kb_tags": "scope_id=?", "kb_items": "scope_id=?",
    "kb_item_tags": "item_id IN (SELECT id FROM kb_items WHERE scope_id=?)",
    "kb_item_related_labels": "item_id IN (SELECT id FROM kb_items WHERE scope_id=?)",
    "kb_evidence": "scope_id=?", "kb_relations": "scope_id=?",
    "kb_relation_evidence": "relation_id IN (SELECT id FROM kb_relations WHERE scope_id=?)",
    "kb_revisions": "scope_id=?", "kb_change_proposals": "scope_id=?", "kb_audits": "scope_id=?",
    "kb_ops": "scope_id=?",
}


def open_backup(directory: Path, opened: contextlib.ExitStack) -> tuple[sqlite3.Connection, dict]:
    manifest = offline_backup.verify(directory)
    path = (directory / offline_backup.DB_NAME).resolve(strict=True)
    db = opened.enter_context(contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro&immutable=1", uri=True)))
    db.row_factory = sqlite3.Row
    scopes = list(db.execute("SELECT * FROM kb_scopes WHERE kind='global'"))
    if len(scopes) > 1:
        raise ValueError(f"multiple global KB identities in {directory}")
    identity = scopes[0]["scope_id"] if scopes else None
    counts = {table: db.execute(f"SELECT count(*) FROM {table} WHERE {where}", (identity,)).fetchone()[0]
              for table, where in TABLES.items()}
    db_entry = next(e for e in manifest["files"] if e["path"] == offline_backup.DB_NAME)
    jobs = dict(db.execute("SELECT status,count(*) FROM kb_merge_jobs WHERE target_scope_id=? GROUP BY status",
                           (identity,)))
    return db, {"backup": str(directory.resolve()), "sqlite_sha256": db_entry["sha256"],
                "scope_id": identity, "rows": counts, "workspace_merge_jobs": jobs}


def collisions(inputs: list[tuple[sqlite3.Connection, dict]]) -> list[dict]:
    found = {}
    conflicts = []
    for db, data in inputs:
        # Category names are unique among siblings; full name paths preserve nested namespaces.
        queries = {
            "category": """WITH RECURSIVE tree(id, path) AS (
                SELECT id, json_array(name_key) FROM kb_categories WHERE scope_id=?1 AND parent_id IS NULL
                UNION ALL SELECT c.id, json_insert(t.path,'$[#]',c.name_key)
                FROM kb_categories c JOIN tree t ON t.id=c.parent_id WHERE c.scope_id=?1)
                SELECT path,id,NULL FROM tree""",
            "tag": "SELECT name_key,id,NULL FROM kb_tags WHERE scope_id=?",
            "item": "SELECT title,id,body FROM kb_items WHERE scope_id=?",
        }
        for kind, sql in queries.items():
            for name, row_id, body in db.execute(sql, (data["scope_id"],)):
                key = kind, name
                detail = {"backup": data["backup"], "id": row_id}
                if body is not None:
                    detail["body_sha256"] = hashlib.sha256(body.encode("utf-8")).hexdigest()
                previous = found.get(key)
                if previous is not None and previous["backup"] != detail["backup"]:
                    conflicts.append({"kind": kind, "name": name, "first": previous, "other": detail})
                else:
                    found[key] = detail
    return conflicts


def stage(host: tuple[sqlite3.Connection, dict], sources: list[tuple[sqlite3.Connection, dict]],
          target: Path, report: dict) -> None:
    if target.exists():
        raise ValueError("output must be a new directory")
    if not host[1]["scope_id"]:
        raise ValueError("initialize a dedicated workbench global KB before taking the host backup")
    if host[0].execute("SELECT EXISTS(SELECT 1 FROM sessions) OR EXISTS(SELECT 1 FROM kb_items "
                       "WHERE scope_id<>(SELECT scope_id FROM kb_scopes WHERE kind='global'))").fetchone()[0]:
        raise ValueError("the host backup must be from the dedicated global-kb directory")
    out = offline_backup._new_directory(target)
    try:
        path = out / offline_backup.DB_NAME
        path.touch(mode=0o600)
        with contextlib.closing(sqlite3.connect(path)) as result:
            host[0].backup(result)
            result.execute("PRAGMA foreign_keys=ON")
            result.execute("BEGIN IMMEDIATE")
            result.execute("PRAGMA defer_foreign_keys=ON")
            result.execute("CREATE TABLE IF NOT EXISTS workbench_kb_imports("
                           "backup_sha256 TEXT PRIMARY KEY, source_scope_id TEXT NOT NULL)")
            destination = host[1]["scope_id"]
            nonempty = [(db, data) for db, data in sources if any(data["rows"].values())]
            if len(nonempty) == 1 and not any(host[1]["rows"].values()):
                # Preserve the sole predecessor's scope identity and origin timestamp.
                source, data = nonempty[0]
                predecessor = source.execute("SELECT scope_id,created_at,archived FROM kb_scopes WHERE scope_id=?",
                                             (data["scope_id"],)).fetchone()
                result.execute("UPDATE kb_scopes SET scope_id=?,created_at=?,archived=? WHERE scope_id=?",
                               (*predecessor, destination))
                result.execute("UPDATE kb_quota_limits SET scope_id=? WHERE scope_id=?", (data["scope_id"], destination))
                destination = data["scope_id"]
            for source, data in nonempty:
                for table, where in TABLES.items():
                    columns = [r[1] for r in result.execute(f"PRAGMA table_info({table})")]
                    original = [r[1] for r in source.execute(f"PRAGMA table_info({table})")]
                    if columns != original:
                        raise ValueError(f"{table} schema differs; first upgrade a separate copy")
                    idx = columns.index("scope_id") if "scope_id" in columns else None
                    params = ",".join("?" for _ in columns)
                    def values():
                        for row in source.execute(f"SELECT * FROM {table} WHERE {where}", (data["scope_id"],)):
                            value = list(row)
                            if idx is not None:
                                value[idx] = destination
                            yield value
                    result.executemany(f"INSERT INTO {table} VALUES({params})", values())
                limit = source.execute("SELECT bytes FROM kb_quota_limits WHERE scope_id=?", (data["scope_id"],)).fetchone()
                current = result.execute("SELECT bytes FROM kb_quota_limits WHERE scope_id=?", (destination,)).fetchone()
                if limit and current and limit[0] != current[0]:
                    raise ValueError("global scope quota limits differ; select a single source")
                if limit and not current:
                    result.execute("INSERT INTO kb_quota_limits VALUES(?,?)", (destination, limit[0]))
                result.execute("INSERT INTO workbench_kb_imports VALUES(?,?)", (data["sqlite_sha256"], data["scope_id"]))
            # Reconciliation includes ledger rows; the product's KB content quota excludes them.
            estimate = result.execute("SELECT coalesce(sum(bytes),0) FROM kb_quota_entries WHERE scope_id=? "
                                      "AND table_name NOT IN ('kb_audits','kb_ops')", (destination,)).fetchone()[0]
            limit = result.execute("SELECT bytes FROM kb_quota_limits WHERE scope_id=?", (destination,)).fetchone()
            if estimate > (limit[0] if limit else 500 * 1024 * 1024):
                raise ValueError("combined global KB exceeds the existing storage quota")
            for table, where in TABLES.items():
                expected = host[1]["rows"][table] + sum(data["rows"][table] for _, data in nonempty)
                if result.execute(f"SELECT count(*) FROM {table} WHERE {where}", (destination,)).fetchone()[0] != expected:
                    raise ValueError(f"staged {table} count differs from its inputs")
            if result.execute("PRAGMA foreign_key_check").fetchone():
                raise ValueError("global KB foreign-key reconciliation failed")
            result.execute("DELETE FROM kb_index_meta WHERE k=?", ("scope:" + destination,))
            report["target_scope_id"] = destination
            result.commit()
            if result.execute("PRAGMA quick_check").fetchone()[0] != "ok":
                raise ValueError("staged database failed integrity check")
        (out / "host-kb-migration.json").write_text(json.dumps(report, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        os.chmod(out / "host-kb-migration.json", 0o600)
        offline_backup._publish_staging(out, target)
    finally:
        if out.exists():
            shutil.rmtree(out)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host-backup", type=Path, required=True)
    parser.add_argument("--source-backup", type=Path, action="append", required=True)
    parser.add_argument("--output", type=Path, help="stage a new store here; otherwise only inspect")
    args = parser.parse_args()
    with contextlib.ExitStack() as opened:
        host = open_backup(args.host_backup, opened)
        sources = [open_backup(p, opened) for p in args.source_backup]
        present = {host[1]["sqlite_sha256"]}
        if host[0].execute("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='workbench_kb_imports'").fetchone():
            present.update(row[0] for row in host[0].execute("SELECT backup_sha256 FROM workbench_kb_imports"))
        distinct = {}
        duplicate_sources = []
        for source in sources:
            data = source[1]
            digest = data["sqlite_sha256"]
            if digest in distinct:
                duplicate_sources.append(data["backup"])
            else:
                distinct[digest] = source
        pending = [source for digest, source in distinct.items() if digest not in present]
        conflicts = collisions([host, *pending])
        report = {"host": host[1], "sources": [data for _, data in sources], "conflicts": conflicts,
                  "duplicate_sources": duplicate_sources,
                  "already_imported": [data["backup"] for _, data in sources if data["sqlite_sha256"] in present]}
        if args.output and not conflicts:
            stage(host, pending, args.output, report)
        print(json.dumps(report, ensure_ascii=False, indent=2))
        return 2 if conflicts else 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError, sqlite3.Error, offline_backup.BackupError) as error:
        print(str(error), file=sys.stderr)
        sys.exit(1)
