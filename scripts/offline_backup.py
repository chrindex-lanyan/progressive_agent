#!/usr/bin/env python3
"""Offline, consistent backup/restore for a stopped Progressive Agent data dir.

The Core instance must be stopped before backup. This tool takes the same
exclusive instance.lock as Core for the whole backup, copies SQLite through its
online backup API (so uncheckpointed WAL contents are included), and copies only
stable ordinary files with private modes. Credentials and transient exports are
deliberately excluded and recorded in the manifest.

Commands:
  offline_backup.py backup  --data-dir X --output NEW [--config FILE]
  offline_backup.py restore --backup DIR --output NEW_DATA
  offline_backup.py verify  --backup DIR
"""
from __future__ import annotations

import argparse
import base64
import contextlib
import hashlib
import json
import math
import os
import re
import shutil
import sqlite3
import stat
import sys
import uuid
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from typing import Any
from urllib.parse import quote

FORMAT = 2
SCHEMA = f"offline-backup/{FORMAT}"
MAX_SUPPORTED_USER_VERSION = 37
MAX_ATTACHMENT_JOURNAL_BYTES = 128 * 1024 * 1024
MAX_JOURNAL_LINE_BYTES = 1024 * 1024
MAX_DOCUMENT_BYTES = 8 * 1024 * 1024
MAX_ORIGINAL_BYTES = 128 * 1024
MAX_FILES = 10000
MAX_TOTAL_BYTES = 4 * 1024 * 1024 * 1024
MAX_SINGLE_BYTES = 2 * 1024 * 1024 * 1024
MAX_MANIFEST_BYTES = 16 * 1024 * 1024
CHUNK = 1024 * 1024
DB_NAME = "storage.sqlite3"
LOCK_NAME = "instance.lock"
MANIFEST_NAME = "manifest.json"

EXCLUDED_DIRECTORY_NAMES = frozenset({
    "credentials", "provider-credentials", "keys", "provider-keys",
    "logs", "tmp", "temp", "transient", "exports", "export",
})
EXCLUDED_FILE_NAMES = frozenset({
    "ingress-token", ".env", f"{DB_NAME}-wal", f"{DB_NAME}-shm",
    f"{DB_NAME}-journal", LOCK_NAME,
})
EXCLUDED_SUFFIXES = (".key", ".pem", ".secret", ".token")


class BackupError(RuntimeError):
    """A user-facing backup/restore/verify failure."""


def _require(condition: bool, message: str) -> None:
    if not condition:
        raise BackupError(message)


def _hash(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_file(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    total = 0
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as handle:
        opened = os.fstat(handle.fileno())
        _require(stat.S_ISREG(opened.st_mode) and opened.st_nlink == 1, "hash source must be an ordinary file")
        _require(opened.st_size <= MAX_SINGLE_BYTES, "hash source exceeds size limit")
        while chunk := handle.read(min(CHUNK, MAX_SINGLE_BYTES - total + 1)):
            digest.update(chunk)
            total += len(chunk)
            _require(total <= MAX_SINGLE_BYTES, "hash source grew beyond size limit")
        _require(_stamp(opened) == _stamp(os.fstat(handle.fileno())) == _stamp(os.lstat(path)),
                 "hash source changed during read")
    return digest.hexdigest(), total


def _is_sensitive_name(name: str) -> bool:
    lower = name.lower()
    return lower in EXCLUDED_FILE_NAMES or lower.endswith(EXCLUDED_SUFFIXES)


def _validate_rel(path: str, *, allow_manifest: bool = False) -> str:
    _require(isinstance(path, str) and path and not path.startswith("/"), "backup path must be relative")
    _require("\\" not in path, "backup path must use forward slashes")
    pure = PurePosixPath(path)
    _require(not pure.is_absolute(), "backup path must be relative")
    # Validate the original spelling; PurePosixPath removes dot/empty parts.
    for part in path.split("/"):
        _require(part not in ("", ".", ".."), f"unsafe backup path: {path!r}")
    _require(allow_manifest or path != MANIFEST_NAME, "manifest cannot list itself")
    return path


def _source_dir(data_dir: Path) -> Path:
    try:
        info = os.lstat(data_dir)
    except OSError as exc:
        raise BackupError(f"data directory does not exist: {data_dir}") from exc
    _require(not stat.S_ISLNK(info.st_mode), "data directory must not be a symlink")
    _require(stat.S_ISDIR(info.st_mode), "data path is not a directory")
    return data_dir


@contextlib.contextmanager
def _lock_source(data_dir: Path):
    import fcntl  # The live Core uses a POSIX instance lock.

    lock_path = data_dir / LOCK_NAME
    try:
        lock_info = os.lstat(lock_path)
    except OSError as exc:
        raise BackupError("data directory is missing instance.lock") from exc
    _require(not stat.S_ISLNK(lock_info.st_mode), "instance.lock must not be a symlink")
    _require(stat.S_ISREG(lock_info.st_mode), "instance.lock must be an ordinary file")
    _require(lock_info.st_nlink == 1, "instance.lock must not be hard-linked")
    try:
        fd = os.open(lock_path, os.O_RDWR | getattr(os, "O_NOFOLLOW", 0))
    except OSError as exc:
        raise BackupError(f"cannot open instance.lock: {exc}") from exc
    try:
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            raise BackupError("data directory is busy: instance.lock is held by another process") from exc
        except OSError as exc:
            raise BackupError(f"cannot lock data directory: {exc}") from exc
        yield
    finally:
        try:
            fcntl.flock(fd, fcntl.LOCK_UN)
        finally:
            os.close(fd)


def _stamp(info: os.stat_result) -> tuple[int, int, int, int, int, int]:
    return (info.st_dev, info.st_ino, info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _private_parents(root: Path, directory: Path) -> None:
    """Create every missing staging ancestor privately, not just the leaf."""
    relative = directory.relative_to(root)
    current = root
    for component in relative.parts:
        current /= component
        try:
            os.mkdir(current, 0o700)
        except FileExistsError:
            pass
        except OSError as exc:
            raise BackupError(f"cannot create destination directory: {exc}") from exc
        info = os.lstat(current)
        _require(stat.S_ISDIR(info.st_mode) and not stat.S_ISLNK(info.st_mode), "destination parent is not a real directory")
        os.chmod(current, 0o700)


def _copy_file(source: Path, destination: Path, *, root: Path, max_bytes: int = MAX_SINGLE_BYTES) -> tuple[str, int]:
    try:
        link_info = os.lstat(source)
    except OSError as exc:
        raise BackupError(f"cannot stat source file: {exc}") from exc
    _require(not stat.S_ISLNK(link_info.st_mode), f"source file is a symlink: {source.name}")
    _require(stat.S_ISREG(link_info.st_mode), f"source is not an ordinary file: {source.name}")
    _require(link_info.st_nlink == 1, f"source file is hard-linked: {source.name}")
    _require(link_info.st_size <= max_bytes, f"source file is too large: {source.name}")
    try:
        source_fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except OSError as exc:
        raise BackupError(f"cannot open source file: {exc}") from exc
    try:
        opened = os.fstat(source_fd)
        _require(stat.S_ISREG(opened.st_mode), f"source is not an ordinary file: {source.name}")
        _require(opened.st_nlink == 1, f"source file is hard-linked: {source.name}")
        _require(_stamp(link_info) == _stamp(opened), f"source file changed before read: {source.name}")
        _private_parents(root, destination.parent)
        try:
            destination_fd = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        except OSError as exc:
            raise BackupError(f"cannot create destination file: {exc}") from exc
        digest = hashlib.sha256()
        total = 0
        try:
            with os.fdopen(source_fd, "rb", closefd=False) as reader, os.fdopen(
                destination_fd, "wb", closefd=False
            ) as writer:
                while chunk := reader.read(CHUNK):
                    total += len(chunk)
                    _require(total <= max_bytes, f"source file grew beyond limit: {source.name}")
                    digest.update(chunk)
                    writer.write(chunk)
                writer.flush()
                os.fsync(destination_fd)
            after_read = os.fstat(source_fd)
        finally:
            os.close(destination_fd)
        try:
            after_link = os.lstat(source)
        except OSError as exc:
            raise BackupError(f"source file disappeared: {source.name}") from exc
        _require(
            _stamp(opened) == _stamp(after_read) == _stamp(after_link),
            f"source file changed during backup: {source.name}",
        )
        _require(total == opened.st_size, f"source file size changed during backup: {source.name}")
        os.chmod(destination, 0o600)
        destination_hash, destination_size = _sha256_file(destination)
        _require(
            destination_hash == digest.hexdigest() and destination_size == total,
            f"destination copy hash mismatch: {source.name}",
        )
        return digest.hexdigest(), total
    finally:
        os.close(source_fd)


def _validate_db_schema(path: Path) -> int:
    try:
        conn = sqlite3.connect(f"file:{quote(str(path))}?mode=ro", uri=True)
        try:
            version = int(conn.execute("PRAGMA user_version").fetchone()[0])
            check = conn.execute("PRAGMA quick_check").fetchone()
        finally:
            conn.close()
    except sqlite3.Error as exc:
        raise BackupError(f"cannot read SQLite schema: {exc}") from exc
    _require(0 <= version <= MAX_SUPPORTED_USER_VERSION, f"unsupported SQLite user_version {version}")
    _require(check is not None and check[0] == "ok", "SQLite quick_check failed")
    return version



_DOCUMENT_MEDIA_TYPES = {
    "docx": "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "xlsx": "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "pptx": "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "pdf": "application/pdf",
}


def _attachment(condition: bool, message: str) -> None:
    _require(condition, f"schema 25 document attachment: {message}")


def _uuid(value: Any) -> bool:
    return (
        isinstance(value, str)
        and re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", value) is not None
        and value != "00000000-0000-0000-0000-000000000000"
    )


def _digest(value: Any) -> bool:
    return isinstance(value, str) and re.fullmatch(r"[0-9a-f]{64}", value) is not None


def _timestamp(value: Any) -> tuple[datetime, str]:
    # Compare all RFC3339 fractional digits, including submicroseconds.
    match = re.fullmatch(
        r"([0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2})(?:\.([0-9]{1,9}))?(Z|[+-][0-9]{2}:[0-9]{2})",
        value,
    ) if isinstance(value, str) else None
    _attachment(match is not None, "invalid timestamp")
    time, fraction, offset = match.groups()
    return datetime.fromisoformat(time + offset), (fraction or "").rstrip("0")


def _journal_json(raw: bytes | str) -> Any:
    def object_pairs(pairs):
        result = dict(pairs)
        _attachment(len(result) == len(pairs), "duplicate journal key")
        return result

    def finite_number(spelling):
        number = float(spelling)
        _attachment(math.isfinite(number), "non-finite or overflowing journal number")
        return number

    def integer(spelling):
        number = int(spelling)
        if -(1 << 63) <= number < (1 << 64):
            return number
        return finite_number(spelling)

    text = raw.decode("utf-8") if isinstance(raw, bytes) else raw
    return json.loads(
        text, parse_float=finite_number, parse_int=integer, object_pairs_hook=object_pairs,
        parse_constant=finite_number,
    )


def _tool_business_arguments(raw: bytes | str) -> Any:
    # The raw text is bound separately to the provider message and manifest.
    # The optional top-level call purpose is not a business parameter.
    arguments = _journal_json(raw)
    if isinstance(arguments, dict):
        arguments.pop("description", None)
    return arguments


def _same_attachment_json(left: Any, right: Any) -> bool:
    # Python equality collapses Boolean and numeric values, while these
    # durable attachment descriptors have exact JSON field types.
    return json.dumps(left, sort_keys=True) == json.dumps(right, sort_keys=True)


def _attachment_asset(entries: dict, workspace: str, reference: Any, limit: int) -> dict:
    _attachment(isinstance(reference, dict) and set(reference) == {"sha256", "bytes"}, "invalid asset reference")
    digest, size = reference["sha256"], reference["bytes"]
    _attachment(_digest(digest) and type(size) is int and 0 < size <= limit, "invalid asset identity")
    entry = entries.get(f"assets/{workspace}/{digest}")
    _attachment(entry is not None and entry["sha256"] == digest and entry["bytes"] == size,
                "required asset is absent or differs")
    return entry


def _verify_attachment_session(conn: sqlite3.Connection, root: Path, entries: dict, session: str) -> None:
    _attachment(_uuid(session), "invalid session identity")
    row = conn.execute(
        "SELECT s.workspace_id,s.created_at,o.operation_id,o.workspace_id,o.event_id,o.event_json,o.state,"
        "h.seq,h.event_id,h.digest FROM sessions s JOIN operations o ON o.session_id=s.id "
        "JOIN journal_heads h ON h.session_id=s.id WHERE s.id=?",
        (session,),
    ).fetchone()
    _attachment(row is not None, "session has no committed creation and journal head")
    workspace, created, operation, operation_workspace, creation, creation_json, state, head_seq, head_id, head_hash = row
    _attachment(
        _uuid(workspace) and _uuid(operation) and _uuid(creation) and operation_workspace == workspace
        and state == "completed" and type(head_seq) is int and head_seq > 0
        and _uuid(head_id) and _digest(head_hash), "invalid committed session identity",
    )
    expected_creation = _journal_json(creation_json)
    inputs = {}
    document_ids = set()
    for (input_id, ordinal, document_id, upload_id, fmt, digest, size,
         input_session, input_operation, content, input_created, consumed_by, origin) in conn.execute(
        "SELECT d.input_id,d.ordinal,d.document_id,d.upload_id,d.format,d.sha256,d.bytes,"
        "i.session_id,i.operation_id,i.content,i.created_at,i.consumed_by,i.origin "
        "FROM input_documents d LEFT JOIN inputs i ON i.id=d.input_id AND i.session_id=d.session_id "
        "WHERE d.session_id=? ORDER BY d.input_id,d.ordinal",
        (session,),
    ):
        _attachment(
            input_session == session and origin == "user" and _uuid(input_id) and _uuid(input_operation)
            and (consumed_by is None or _uuid(consumed_by)) and isinstance(content, str)
            and len(content.encode("utf-8")) <= MAX_ORIGINAL_BYTES, "invalid attachment input",
        )
        _attachment(
            _uuid(document_id) and _uuid(upload_id) and document_id != upload_id
            and document_id not in document_ids and isinstance(fmt, str) and fmt in _DOCUMENT_MEDIA_TYPES,
            "invalid or repeated document identity",
        )
        document_ids.add(document_id)
        documents = inputs.setdefault(input_id, (input_operation, content, _timestamp(input_created), consumed_by, []))[4]
        _attachment(type(ordinal) is int and ordinal == len(documents) and ordinal < 2,
                    "document ordinal is not contiguous")
        asset = {"sha256": digest, "bytes": size}
        _attachment_asset(entries, workspace, asset, MAX_DOCUMENT_BYTES)
        documents.append({
            "document_id": document_id, "upload_id": upload_id, "format": fmt,
            "media_type": _DOCUMENT_MEDIA_TYPES[fmt], "asset": asset,
        })

    rel = f"sessions/{session}/events.jsonl"
    entry = entries.get(rel)
    _attachment(entry is not None and entry["bytes"] <= MAX_ATTACHMENT_JOURNAL_BYTES,
                "required journal is absent or exceeds its size limit")
    raw_digest = hashlib.sha256()
    sources, consumers, event_ids = {}, {}, set()
    total = 0
    last = None
    fd = os.open(root / rel, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as handle:
        info = os.fstat(handle.fileno())
        _attachment(stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_size == entry["bytes"],
                    "invalid journal file")
        for sequence in range(1, head_seq + 2):
            raw = handle.readline(MAX_JOURNAL_LINE_BYTES + 1)
            if not raw:
                break
            total += len(raw)
            _attachment(len(raw) <= MAX_JOURNAL_LINE_BYTES and raw.endswith(b"\n") and total <= entry["bytes"],
                        "invalid journal line")
            raw_digest.update(raw)
            event = _journal_json(raw)
            _attachment(isinstance(event, dict) and set(event) - {"checksum"} ==
                        {"schema_version", "event_id", "session_id", "seq", "type", "created_at", "payload"},
                        "invalid journal event fields")
            event_id, kind, payload, version = (event[key] for key in ("event_id", "type", "payload", "schema_version"))
            _attachment(
                event["seq"] == str(sequence) and event["session_id"] == session
                and _uuid(event_id) and event_id not in event_ids and isinstance(payload, dict)
                and isinstance(kind, str) and bool(kind) and type(version) is int,
                "invalid journal sequence or identity",
            )
            _timestamp(event["created_at"])
            event_ids.add(event_id)
            # The copied file is bound by its manifest hash. Compare the
            # stored receipt without reimplementing Core's event checksum.
            checksum = event.get("checksum")
            _attachment(
                (version == 2 and _digest(checksum))
                or (version == 1 and sequence == 1 and checksum is None),
                "invalid stored journal checksum",
            )
            last = (sequence, event_id, checksum)
            if sequence == 1:
                frozen = payload.get("session")
                _attachment(
                    kind == "session.created" and event_id == creation
                    and _same_attachment_json(event, expected_creation)
                    and payload.get("operation_id") == operation and event["created_at"] == created
                    and isinstance(frozen, dict) and frozen.get("id") == session
                    and frozen.get("workspace_id") == workspace and frozen.get("created_at") == created,
                    "journal creation differs from the database",
                )
            else:
                _attachment(kind != "session.created", "duplicate session creation")
            if "documents" in payload or event_id in inputs:
                _attachment(kind == "user.message" and event_id in inputs,
                            "journal documents have no matching direct input")
                input_operation, original, input_created, _, documents = inputs[event_id]
                _attachment(
                    payload.get("input_id") == event_id and payload.get("operation_id") == input_operation
                    and payload.get("origin") == "user" and payload.get("timezone") == "UTC"
                    and type(payload.get("rendering_version")) is int and payload["rendering_version"] == 1
                    and _timestamp(payload.get("created_at")) == input_created
                    and _same_attachment_json(payload.get("documents"), documents),
                    "source user.message differs from the database",
                )
                if "original_content" in payload and "original_content_asset" not in payload:
                    content = payload["original_content"]
                elif "original_content_asset" in payload and "original_content" not in payload:
                    original_entry = _attachment_asset(entries, workspace, payload["original_content_asset"], MAX_ORIGINAL_BYTES)
                    fd = os.open(root / original_entry["path"], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                    with os.fdopen(fd, "rb") as original_file:
                        info = os.fstat(original_file.fileno())
                        _attachment(stat.S_ISREG(info.st_mode) and info.st_nlink == 1,
                                    "invalid original input asset")
                        original_bytes = original_file.read(original_entry["bytes"] + 1)
                    _attachment(
                        len(original_bytes) == original_entry["bytes"]
                        and _hash(original_bytes) == original_entry["sha256"], "original input asset differs",
                    )
                    content = original_bytes.decode("utf-8")
                else:
                    raise BackupError("schema 25 document attachment: missing or ambiguous original input")
                _attachment(type(content) is str and content == original, "original input text differs")
                sources[event_id] = sequence
            if kind == "request.snapshot":
                ids = payload.get("input_ids")
                _attachment(isinstance(ids, list) and all(_uuid(item) for item in ids), "invalid snapshot input IDs")
                for input_id in ids:
                    if input_id in inputs:
                        _attachment(
                            input_id not in consumers and payload.get("purpose") == "main"
                            and input_id in sources and sources[input_id] < sequence,
                            "document input snapshot membership differs",
                        )
                        consumers[input_id] = event_id
    _attachment(
        last is not None and last[:2] == (head_seq, head_id)
        and (last[2] is None or last[2] == head_hash) and total == entry["bytes"]
        and raw_digest.hexdigest() == entry["sha256"], "journal differs from the database head",
    )
    for input_id, (_, _, _, consumed_by, _) in inputs.items():
        # A unique verified main snapshot can exist before SQL records consumption.
        _attachment(consumed_by is None or consumers.get(input_id) == consumed_by,
                    "consuming snapshot differs from the database")


def _verify_normalized_root_png(data: bytes, record: dict) -> None:
    """Validate the metadata-free RGB/RGBA8 private normalization format."""
    import struct
    import zlib
    _attachment(len(data) == record["normalized_bytes"]
                and hashlib.sha256(data).hexdigest() == record["normalized_sha256"]
                and data.startswith(b"\x89PNG\r\n\x1a\n"), "private PNG identity differs")
    offset, header, pixels, ended = 8, False, False, False
    compressed = bytearray()
    width, height, channels = 0, 0, 0
    while offset < len(data):
        _attachment(offset + 12 <= len(data), "truncated private PNG chunk")
        size = int.from_bytes(data[offset:offset + 4], "big")
        kind = data[offset + 4:offset + 8]
        end = offset + 12 + size
        _attachment(end <= len(data), "truncated private PNG data")
        body = data[offset + 8:end - 4]
        _attachment(zlib.crc32(kind + body) & 0xffffffff
                    == int.from_bytes(data[end - 4:end], "big"), "private PNG CRC differs")
        if kind == b"IHDR" and not header and offset == 8 and size == 13:
            width, height, depth, color, compression, filtering, interlace = struct.unpack(">IIBBBBB", body)
            _attachment(1 <= width <= 4096 and 1 <= height <= 4096
                        and width == record["width"] and height == record["height"]
                        and depth == 8 and color in (2, 6)
                        and compression == filtering == interlace == 0, "private PNG header differs")
            channels, header = (3 if color == 2 else 4), True
        elif kind == b"IDAT" and header and not ended:
            compressed.extend(body)
            pixels = True
        elif kind == b"IEND" and pixels and size == 0 and end == len(data):
            ended = True
        else:
            _attachment(False, "private PNG has forbidden chunks or trailing bytes")
        offset = end
    _attachment(ended, "private PNG has no final IEND")
    expected = (width * channels + 1) * height
    decoder = zlib.decompressobj()
    try:
        raw = decoder.decompress(compressed, expected + 1)
        _attachment(len(raw) == expected and decoder.eof
                    and not decoder.unused_data and not decoder.unconsumed_tail,
                    "private PNG decoded size differs")
        stride = width * channels + 1
        _attachment(all(raw[row * stride] <= 4 for row in range(height)),
                    "private PNG has invalid row filter")
    except zlib.error as error:
        raise BackupError("invalid private PNG compression") from error


# Schema 32 grants survive a full backup, but are not a new source of assets.
# Keep the table and authorization-cleanup triggers in sync with the Rust migration.
_ATTACHMENT_GRANT_SCHEMA = (
    """CREATE TABLE attachment_grants (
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
)""",
    """CREATE TRIGGER attachment_grants_session_inactive AFTER UPDATE OF lifecycle ON session_metadata
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM attachment_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END""",
    """CREATE TRIGGER attachment_grants_session_retirement AFTER INSERT ON session_retirements BEGIN
    DELETE FROM attachment_grants WHERE source_session_id=NEW.session_id OR consumer_session_id=NEW.session_id;
END""",
    """CREATE TRIGGER attachment_grants_workspace_inactive AFTER UPDATE OF lifecycle ON workspaces
    WHEN NEW.lifecycle<>'active' BEGIN
    DELETE FROM attachment_grants WHERE workspace_id=NEW.id;
END""",
)


def _verify_asset_grants(conn: sqlite3.Connection) -> None:
    # Match SQLite's canonical v37 DDL even when this standalone backup tool runs without the source tree.
    ddl = (sql for _, _, sql in conn.execute("SELECT type,name,sql FROM sqlite_schema WHERE name GLOB 'session_asset_*' ORDER BY name"))
    _require(_hash("\n".join(ddl).encode()) == "f85126f4bb4cb84c1e1c78ce4ca592303e2b12d314053e34b761163cdb5d5386", "asset sharing schema differs")
    invalid, = conn.execute("""SELECT EXISTS(SELECT 1 FROM session_asset_sources a WHERE a.kind='input_image' AND NOT EXISTS (
    SELECT 1 FROM inputs i WHERE i.session_id=a.session_id AND i.id=a.source_id AND i.origin='user'
      AND json_extract(i.images_json,'$['||a.ordinal||'].asset.sha256')=a.sha256
      AND json_extract(i.images_json,'$['||a.ordinal||'].asset.bytes')=a.bytes
      AND json_extract(i.images_json,'$['||a.ordinal||'].media_type')=a.media_type))
 OR EXISTS(SELECT 1 FROM inputs i,json_each(i.images_json) j WHERE i.origin='user' AND NOT EXISTS (
    SELECT 1 FROM session_asset_sources a WHERE a.session_id=i.session_id AND a.kind='input_image' AND a.source_id=i.id AND a.ordinal=j.key))
 OR EXISTS(SELECT 1 FROM session_asset_sources a WHERE a.kind='tool_artifact' AND NOT EXISTS (
    SELECT 1 FROM event_index e WHERE e.session_id=a.session_id AND e.event_id=a.source_id))
 OR EXISTS(SELECT 1 FROM session_asset_grants g WHERE NOT EXISTS (
    SELECT 1 FROM workspaces w JOIN sessions s ON s.id=g.source_session_id AND s.workspace_id=w.id
    JOIN sessions c ON c.id=g.consumer_session_id AND c.workspace_id=w.id
    JOIN session_metadata sm ON sm.session_id=s.id AND sm.lifecycle='active'
    JOIN session_metadata cm ON cm.session_id=c.id AND cm.lifecycle='active'
    JOIN session_asset_sources a ON a.session_id=s.id AND a.kind=g.kind AND a.source_id=g.source_id AND a.ordinal=g.ordinal
    WHERE w.id=g.workspace_id AND w.lifecycle='active' AND s.id<>c.id AND a.sha256=g.sha256 AND a.bytes=g.bytes
      AND g.evidence_id=CASE WHEN a.kind='tool_artifact' THEN a.source_id ELSE (SELECT consumed_by FROM inputs WHERE id=a.source_id AND session_id=a.session_id) END)
    OR EXISTS(SELECT 1 FROM session_retirements r WHERE r.session_id IN(g.source_session_id,g.consumer_session_id)))
 OR EXISTS(SELECT 1 FROM (SELECT workspace_id FROM attachment_grants UNION ALL SELECT workspace_id FROM session_asset_grants) GROUP BY workspace_id HAVING count(*)>128)""").fetchone()
    _require(not invalid, "invalid asset origin or grant binding")


def _verify_attachment_grants(conn: sqlite3.Connection) -> None:
    for expected in _ATTACHMENT_GRANT_SCHEMA:
        name = expected.split()[2]
        found = conn.execute(
            "SELECT sql FROM main.sqlite_schema WHERE name=? AND type=?",
            (name, expected.split()[1].lower()),
        ).fetchone()
        _require(found is not None and found[0] == expected,
                 f"attachment grant schema differs: {name}")
    _require(conn.execute(
        "SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND lower(tbl_name)='attachment_grants' LIMIT 1"
    ).fetchone() is None, "unexpected attachment grant trigger")
    (invalid,) = conn.execute("""SELECT EXISTS(SELECT 1 FROM attachment_grants g
    WHERE g.source_session_id=g.consumer_session_id OR NOT EXISTS (
        SELECT 1 FROM workspaces w
        JOIN sessions s ON s.id=g.source_session_id AND s.workspace_id=w.id
        JOIN sessions c ON c.id=g.consumer_session_id AND c.workspace_id=w.id
        JOIN session_metadata sm ON sm.session_id=s.id AND sm.lifecycle='active'
        JOIN session_metadata cm ON cm.session_id=c.id AND cm.lifecycle='active'
        JOIN input_documents d ON d.session_id=s.id AND d.document_id=g.document_id
        JOIN inputs i ON i.session_id=s.id AND i.id=d.input_id
        WHERE w.id=g.workspace_id AND w.lifecycle='active' AND i.origin='user'
            AND i.consumed_by IS NOT NULL AND i.consumed_by=g.consumed_by AND d.input_id=g.input_id
            AND d.format=g.format AND d.sha256=g.sha256 AND d.bytes=g.bytes
    ) OR EXISTS (SELECT 1 FROM session_retirements r
        WHERE r.session_id IN (g.source_session_id,g.consumer_session_id)))""").fetchone()
    _require(not invalid, "invalid persisted attachment grant binding")
    _require(conn.execute(
        "SELECT 1 FROM attachment_grants GROUP BY workspace_id HAVING COUNT(*)>128 LIMIT 1"
    ).fetchone() is None, "workspace attachment grant limit exceeded")
    for grant_id, creator, created_at in conn.execute(
        "SELECT grant_id,created_by,created_at FROM attachment_grants"
    ):
        _require(_uuid(grant_id) and _uuid(creator), "invalid attachment grant identity")
        _require(isinstance(created_at, str) and re.fullmatch(
            r"[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{6}Z", created_at
        ) and datetime.fromisoformat(created_at.replace("Z", "+00:00")),
                 "invalid attachment grant creation time")


def _verify_document_attachments(root: Path, files: list[dict]) -> None:
    entries = {entry["path"]: entry for entry in files}
    try:
        # This is an isolated SQLite snapshot. Ignore external WAL or
        # rollback sidecars that are never part of the backup manifest.
        conn = sqlite3.connect(f"file:{quote(str(root / DB_NAME))}?mode=ro&immutable=1", uri=True)
        try:
            tables = {"sessions", "operations", "journal_heads", "inputs", "input_documents"}
            _attachment(
                {name for name, in conn.execute(
                    "SELECT name FROM sqlite_schema WHERE type='table'"
                )}.issuperset(tables), "required database tables are absent",
            )
            _attachment(conn.execute(
                "SELECT d.upload_id FROM input_documents d GROUP BY d.upload_id HAVING COUNT(*) > 1 LIMIT 1"
            ).fetchone() is None, "repeated document upload identity")
            sessions = conn.execute(
                "SELECT session_id FROM operations WHERE state='completed' "
                "UNION SELECT session_id FROM input_documents ORDER BY 1"
            )
            for (session,) in sessions:
                _verify_attachment_session(conn, root, entries, session)
            if conn.execute("PRAGMA user_version").fetchone()[0] >= 32:
                _verify_attachment_grants(conn)
            if conn.execute("PRAGMA user_version").fetchone()[0] >= 37:
                _verify_asset_grants(conn)
        finally:
            conn.close()
    except (sqlite3.Error, OSError, ValueError, TypeError, RecursionError) as exc:
        raise BackupError("schema 25 document attachment: cannot verify persisted records") from exc


_ROOT_IMAGE_METHOD = "root.image.read"
_ROOT_IMAGE_FIELDS = {
    "version", "workspace_id", "session_id", "root", "path", "run_id", "step_id",
    "call_id", "primary_result_event_id", "source_sha256", "source_bytes",
    "normalized_sha256", "normalized_bytes", "media_type", "width", "height",
}


def _root_image(condition: bool, message: str) -> None:
    _require(condition, f"private root image: {message}")


def _root_image_record(record: Any, workspace: str, session: str) -> None:
    _root_image(isinstance(record, dict) and set(record) == _ROOT_IMAGE_FIELDS,
                "record fields differ")
    _root_image(type(record["version"]) is int and record["version"] in (1, 2)
                and record["workspace_id"] == workspace and record["session_id"] == session
                and all(_uuid(record[key]) for key in (
                    "workspace_id", "session_id", "run_id", "step_id", "call_id", "primary_result_event_id")),
                "record identity differs")
    source = record["root"]
    _root_image(isinstance(source, dict) and set(source) == {"root_id", "root_path"}
                and _uuid(source["root_id"]) and isinstance(source["root_path"], str),
                "invalid root source")
    path = source["root_path"]
    _root_image(0 < len(path.encode("utf-8")) <= 4096 and path.startswith("/")
                and path.rstrip("/") and "\\" not in path
                and not any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in path)
                and not any(part in (".", "..") for part in path.split("/")),
                "invalid root path")
    root_hash = hashlib.sha256(b"progressive-agent/workspace-root/v1\0"
                               + uuid.UUID(workspace).bytes + path.encode("utf-8")).digest()
    _root_image(source["root_id"] == str(uuid.UUID(bytes=root_hash[:16])), "root identity differs")
    path = record["path"]
    _root_image(isinstance(path, str) and 0 < len(path.encode("utf-8")) <= 4096
                and not path.startswith("/") and "\\" not in path and ":" not in path
                and not any(ord(c) < 32 or 127 <= ord(c) <= 159 for c in path)
                and not any(part in ("", ".", "..") for part in path.split("/")),
                "invalid image path")
    _root_image(all(_digest(record[key]) for key in ("source_sha256", "normalized_sha256"))
                and all(type(record[key]) is int and 1 <= record[key] <= 1048576
                        for key in ("source_bytes", "normalized_bytes"))
                and record["media_type"] == "image/png"
                and all(type(record[key]) is int and 1 <= record[key] <= 4096 for key in ("width", "height")),
                "invalid normalized metadata")


@contextlib.contextmanager
def _root_reader(root: Path, entry: dict, limit: int, *, private: bool = False):
    """Hold no-follow directory handles throughout a bounded manifest read."""
    _root_image(0 < entry["bytes"] <= limit, "entry size exceeds limit")
    parts = _validate_rel(entry["path"]).split("/")
    directory = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for component in parts[:-1]:
            child = os.open(component, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
            os.close(directory)
            directory = child
            if private:
                info = os.fstat(directory)
                _root_image(info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o700,
                            "private directory mode or owner differs")
        fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
        with os.fdopen(fd, "rb") as handle:
            before = os.fstat(handle.fileno())
            _root_image(stat.S_ISREG(before.st_mode) and before.st_nlink == 1
                        and before.st_size == entry["bytes"], "entry is not a bounded ordinary file")
            if private:
                _root_image(before.st_uid == os.geteuid() and stat.S_IMODE(before.st_mode) == 0o600,
                            "private file mode or owner differs")
            yield handle
            named = os.stat(parts[-1], dir_fd=directory, follow_symlinks=False)
            _root_image(_stamp(before) == _stamp(os.fstat(handle.fileno())) == _stamp(named),
                        "entry changed during read")
    finally:
        os.close(directory)


def _root_bytes(root: Path, entry: dict, limit: int, *, private: bool = False) -> bytes:
    with _root_reader(root,entry,limit,private=private) as handle:
        raw = handle.read(limit + 1)
    _root_image(len(raw) == entry["bytes"] and _hash(raw) == entry["sha256"],
                "entry differs from manifest")
    return raw


def _root_json_asset(root: Path, entries: dict, workspace: str, reference: Any) -> Any:
    entry = _attachment_asset(entries, workspace, reference, 16 * 1024 * 1024)
    raw = _root_bytes(root,entry,16 * 1024 * 1024)
    _root_image(len(raw) == entry["bytes"] and _hash(raw) == entry["sha256"], "asset bytes differ")
    return _journal_json(raw)


def _root_message(root: Path, entries: dict, workspace: str, payload: dict) -> dict:
    _root_image(("message" in payload) != ("message_asset" in payload), "ambiguous model message")
    value = payload["message"] if "message" in payload else _root_json_asset(
        root, entries, workspace, payload["message_asset"])
    _root_image(isinstance(value, dict), "invalid model message")
    return value


def _verify_root_image_history(root: Path, entries: dict, workspace: str, session: str,
                               history: list[dict], format_version: int) -> int:
    events = {event["event_id"]: event for event in history}
    responses, intents, starts, audits, results, records = {}, {}, {}, {}, {}, {}
    def unique(index, key, value):
        _root_image(_uuid(key) and key not in index, "duplicate image evidence")
        index[key] = value
    for event in history:
        payload, kind = event["payload"], event["type"]
        if kind == "model.response":
            slots = payload.get("call_slots")
            if slots is None and "call_slots_asset" in payload:
                slots = _root_json_asset(root, entries, workspace, payload["call_slots_asset"])
            _root_image(isinstance(slots, list), "missing call manifest")
            rooted = [slot for slot in slots if isinstance(slot, dict) and slot.get("name") == _ROOT_IMAGE_METHOD]
            if rooted:
                _root_image(format_version == 2, "legacy backup contains image call")
                message = _root_message(root, entries, workspace, payload)
                calls = message.get("tool_calls", [])
                _root_image(message.get("role") == "assistant" and isinstance(calls, list)
                            and len(slots) == len(calls), "actual model message differs")
                for index, (slot, call) in enumerate(zip(slots, calls)):
                    if slot.get("name") != _ROOT_IMAGE_METHOD:
                        continue
                    _root_image(slot.get("index") == index and type(slot.get("index")) is int
                                and slot.get("provider_tool_name") == "root_image_read"
                                and isinstance(slot.get("provider_tool_id"), str)
                                and 0 < len(slot["provider_tool_id"].encode("utf-8")) <= 1024
                                and call.get("id") == slot["provider_tool_id"]
                                and call.get("function", {}).get("name") == slot["provider_tool_name"]
                                and call.get("function", {}).get("arguments") == slot.get("raw_arguments"),
                                "image call manifest differs")
                    unique(responses, slot.get("call_id"), (event, slot, len(slots)))
        if kind == "tool.intent" and payload.get("plan", {}).get("name") == _ROOT_IMAGE_METHOD:
            unique(intents, payload.get("call_id"), event)
        if kind == "tool.started":
            unique(starts, payload.get("call_id"), event)
        permissions = payload.get("source_permissions", [])
        image_permission = isinstance(permissions, list) and any(
            isinstance(row, dict) and row.get("access") == "image_read" for row in permissions)
        if image_permission or payload.get("method") == _ROOT_IMAGE_METHOD:
            _root_image(format_version == 2 and kind == "audit.note", "wrong image audit kind")
            allowed = {"action", "version", "workspace_id", "consumer_session_id", "source_session_ids",
                       "source_permissions", "cross_read_authorizations", "grant_ids", "write_grant_id",
                       "run_id", "step_id", "call_id", "method", "result_bytes", "result_sha256"}
            _root_image(set(payload) <= allowed and payload.get("version") == 7
                        and type(payload.get("version")) is int
                        and payload.get("action") == "session_history_read"
                        and payload.get("method") == _ROOT_IMAGE_METHOD
                        and payload.get("workspace_id") == workspace
                        and payload.get("consumer_session_id") == session
                        and payload.get("source_session_ids") == []
                        and payload.get("cross_read_authorizations") is None
                        and payload.get("write_grant_id") is None
                        and isinstance(payload.get("grant_ids"), list) and len(payload["grant_ids"]) == 1
                        and _uuid(payload["grant_ids"][0])
                        and all(_uuid(payload.get(key)) for key in ("run_id", "step_id", "call_id"))
                        and type(payload.get("result_bytes")) is int and 0 < payload["result_bytes"] <= 65536
                        and _digest(payload.get("result_sha256"))
                        and isinstance(permissions, list) and len(permissions) == 1 and isinstance(permissions[0], dict)
                        and (set(permissions[0]) == {"root", "access"}
                             or (set(permissions[0]) == {"root", "access", "owner_session_id"}
                                 and permissions[0]["owner_session_id"] == session))
                        and permissions[0]["access"] == "image_read",
                        "invalid image audit")
            # Validate even an orphan audit source without granting it authority.
            root_source = permissions[0]["root"]
            fake = dict(version=1,workspace_id=workspace,session_id=session,root=root_source,path="x",
                        run_id=payload["run_id"],step_id=payload["step_id"],call_id=payload["call_id"],
                        primary_result_event_id=event["event_id"],source_sha256="0"*64,source_bytes=1,
                        normalized_sha256="0"*64,normalized_bytes=1,media_type="image/png",width=1,height=1)
            _root_image_record(fake, workspace, session)
            unique(audits, payload["call_id"], event)
        if kind == "tool.result":
            results.setdefault(payload.get("call_id"), []).append(event)
        if "root_image" in payload:
            _root_image(format_version == 2 and kind == "tool.result", "invalid private record event")
            record = payload["root_image"]
            _root_image_record(record, workspace, session)
            _root_image(record["primary_result_event_id"] == event["event_id"]
                        and payload.get("primary_result_event_id") == event["event_id"]
                        and payload.get("call_id") == record["call_id"], "primary result identity differs")
            unique(records, record["call_id"], (event, record))
        if kind == "tool.result" and isinstance(payload.get("message", {}).get("content"), str):
            try:
                outcome = _journal_json(payload["message"]["content"])
            except (ValueError, TypeError):
                outcome = {}
            if isinstance(outcome, dict) and isinstance(outcome.get("result"), dict) and "root_image" in outcome["result"]:
                _root_image("root_image" in payload, "missing root image sidecar")
    for call in set(responses) | set(intents) | set(audits):
        rows = results.get(call, [])
        _root_image(len(rows) <= 1, "duplicate rooted primary result")
        if rows and rows[0]["payload"].get("status") == "completed":
            _root_image(call in records, "completed rooted result has no record")
    for call, (event, record) in records.items():
        _root_image(call in responses and call in intents and call in starts and call in audits,
                    "missing mandatory image evidence")
        response, slot, slot_count = responses[call]
        _root_image(slot_count == 1 and slot["index"] == 0, "completed image requires sole slot")
        intent, started, audit = intents[call], starts[call], audits[call]
        snapshot = events.get(response["payload"].get("snapshot_event_id"))
        _root_image(snapshot is not None and snapshot["type"] == "request.snapshot", "missing source snapshot")
        p, sp = event["payload"], snapshot["payload"]
        message = p.get("message")
        _root_image("message_asset" not in p and isinstance(message, dict)
                    and message.get("role") == "tool" and message.get("tool_call_id") == slot["provider_tool_id"]
                    and p.get("provider_tool_id") == slot["provider_tool_id"]
                    and p.get("status") == "completed" and p.get("effect") == "read"
                    and p.get("run_id") == record["run_id"] and p.get("step_id") == record["step_id"]
                    and p.get("tool_layer_failure") is False and p.get("format_error") is False,
                    "invalid completed result")
        outcome = _journal_json(message.get("content"))
        expected = {"status":"completed","effect":"read","result":{"root_image":record},"artifacts":[]}
        _root_image(_same_attachment_json(outcome, expected), "inline private result differs")
        compact = json.dumps(expected["result"], ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode("utf-8")
        a = audit["payload"]
        primary = record["version"] == 2
        permission = {"root": record["root"], "access": "image_read"}
        if primary:
            permission["owner_session_id"] = session
        _root_image(a["result_bytes"] == len(compact) and a["result_sha256"] == _hash(compact)
                    and _same_attachment_json(a["source_permissions"][0], permission)
                    and (not primary or a["grant_ids"] == [record["root"]["root_id"]]),
                    "mandatory audit result differs")
        for evidence in (snapshot, response, intent, started, audit):
            _root_image(evidence["payload"].get("run_id") == record["run_id"]
                        and evidence["payload"].get("step_id") == record["step_id"],
                        "execution identity differs")
        plan = intent["payload"].get("plan", {})
        args = _tool_business_arguments(slot.get("raw_arguments"))
        expected_args = {"path": record["path"]}
        if not primary:
            expected_args["root_id"] = record["root"]["root_id"]
        _root_image(_same_attachment_json(args, expected_args)
                    and plan.get("name") == _ROOT_IMAGE_METHOD and plan.get("risk") == "allow"
                    and plan.get("call_id") == call and _same_attachment_json(plan.get("arguments"), args)
                    and _digest(plan.get("plan_hash"))
                    and plan["plan_hash"] == intent["payload"].get("plan_hash") == started["payload"].get("plan_hash")
                    and slot.get("primary_result_event_id") == event["event_id"]
                    and sp.get("purpose") == response["payload"].get("purpose") == "main",
                    "frozen image call differs")
        tools = _root_json_asset(root, entries, workspace, sp.get("tools_asset"))
        registry = _root_json_asset(root, entries, workspace, sp.get("tool_registry_asset"))
        _root_image(isinstance(tools, list) and isinstance(registry, list), "invalid frozen tools")
        names = {tool.get("function", {}).get("name"): tool for tool in tools}
        # Canonical runtime mapping for underscore-rich tools is not a string replacement.
        # Only the required rooted identity is compared here; Rust remains the full manifest authority.
        _root_image(sp.get("tool_name_mapping", {}).get("root_image_read") == _ROOT_IMAGE_METHOD
                    and len([tool for tool in tools if tool.get("function", {}).get("name") == "root_image_read"]) == 1
                    and len([tool for tool in registry if tool.get("function", {}).get("name") == _ROOT_IMAGE_METHOD]) == 1,
                    "frozen image tool is absent")
        if primary:
            required = names["root_image_read"]["function"].get("parameters", {}).get("required")
            _root_image(required in (["path"], ["path", "description"]),
                        "frozen tool did not expose a primary image read")
        ordered = [int(e["seq"]) for e in (snapshot,response,intent,started,audit,event)]
        _root_image(ordered == sorted(set(ordered)), "private evidence order differs")
        path = f"root-images/v1/{workspace}/{session}/{call}.png"
        entry = entries.get(path)
        _root_image(entry is not None and entry["sha256"] == record["normalized_sha256"]
                    and entry["bytes"] == record["normalized_bytes"], "private PNG missing from manifest")
        _verify_normalized_root_png(_root_bytes(root,entry,1048576,private=True), record)
    completed_ids = {record["primary_result_event_id"]: int(event["seq"])
                     for event, record in records.values()}
    for event in history:
        marker = event["payload"].get("root_image_projection")
        if marker is None:
            continue
        payload = event["payload"]
        _root_image(event["type"] == "request.snapshot" and payload.get("purpose") == "main" and isinstance(marker, dict)
                    and set(marker) == {"version","result_event_ids","request_bytes"}
                    and type(marker["version"]) is int and marker["version"] == 1
                    and type(marker["request_bytes"]) is int and 0 < marker["request_bytes"] < (1 << 64)
                    and isinstance(marker["result_event_ids"], list) and marker["result_event_ids"]
                    and len(set(marker["result_event_ids"])) == len(marker["result_event_ids"])
                    and all(_uuid(eid) and eid in completed_ids and completed_ids[eid] < int(event["seq"])
                            for eid in marker["result_event_ids"])
                    and "request_body_asset" not in payload and _digest(payload.get("request_sha256")),
                    "invalid private projection descriptor")
    return len(records)



# Schema27 SSH text dependencies. No credentials or network are read here.
def _ssh_source(value, workspace):
    import ipaddress, re, base64
    if isinstance(value,dict) and ("execute" not in value or "write" not in value):
        value=dict(value,execute=value.get("execute",False),write=value.get("write",False))
    fields={"workspace_id","connection_id","configuration_sha256","host","port","user","host_key_sha256","scope","execute","write"}
    _require(isinstance(value,dict) and set(value)==fields,"SSH source fields differ")
    _require(value["workspace_id"]==workspace and _uuid(workspace),"SSH source workspace differs")
    identifier=lambda v:isinstance(v,str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_-]{0,63}",v) is not None
    _require(identifier(value["connection_id"]) and identifier(value["user"])
             and _digest(value["configuration_sha256"])
             and value["scope"] in ("account_readonly","account_readwrite")
             and type(value["execute"]) is bool and type(value["write"]) is bool
             and (not value["write"] or value["scope"]=="account_readwrite")
             and type(value["port"]) is int and 1<=value["port"]<=65535,"SSH source identity invalid")
    host=value["host"]
    _require(isinstance(host,str) and len(host)<=253,"SSH host invalid")
    try:ipaddress.ip_address(host)
    except ValueError:
        _require(all(re.fullmatch(r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?",p)
                     for p in host.split(".")),"SSH host invalid")
    fingerprint=value["host_key_sha256"]
    _require(isinstance(fingerprint,str) and fingerprint.startswith("SHA256:"),"SSH fingerprint invalid")
    try:
        raw=base64.b64decode(fingerprint[7:]+"=",validate=True)
    except (ValueError,base64.binascii.Error) as error:raise BackupError("SSH fingerprint invalid") from error
    _require(len(raw)==32 and base64.b64encode(raw).decode().rstrip("=")==fingerprint[7:],"SSH fingerprint invalid")
    return json.dumps(value,sort_keys=True,separators=(",",":"),ensure_ascii=False)

def _ssh_path(value):
    return (isinstance(value,str) and value.startswith("/") and len(value.encode("utf-8"))<=4096
            and "\\" not in value and not any(ord(c)<32 or 127<=ord(c)<=159 for c in value)
            and (value=="/" or all(p not in ("",".","..") for p in value.split("/")[1:])))

def _ssh_result(method,value,workspace):
    from datetime import datetime
    _require(isinstance(value,dict) and len(json.dumps(value,separators=(",",":"),ensure_ascii=False).encode())<=65536,
             "SSH result exceeds bound")
    if method=="ssh.sources":
        _require(set(value)=={"sources"} and isinstance(value["sources"],list) and 1<=len(value["sources"])<=8,
                 "SSH sources invalid")
        sources=[_ssh_source(v,workspace) for v in value["sources"]]
        _require(len(sources)==len(set(sources)),"SSH source duplicate")
        return set(sources)
    if method=="ssh.write":
        fields={"source","path","canonical_path_observed","observed_at","bytes","sha256","created","attributes"}
        _require(set(value)==fields,"SSH write result fields differ")
        source=_ssh_source(value["source"],workspace)
        _require(json.loads(source)["write"] is True,"SSH write source is not write-capable")
        _require(_ssh_path(value["path"]) and _ssh_path(value["canonical_path_observed"])
                 and isinstance(value["observed_at"],str) and len(value["observed_at"])<=64,"SSH write path/time invalid")
        try:
            parsed_time=datetime.fromisoformat(value["observed_at"].replace("Z","+00:00"))
            _require(parsed_time.tzinfo is not None,"SSH write timestamp timezone absent")
        except ValueError as error:raise BackupError("SSH write timestamp invalid") from error
        _require(type(value["bytes"]) is int and 0<=value["bytes"]<=65536 and _digest(value["sha256"])
                 and type(value["created"]) is bool,"SSH write bounds invalid")
        attributes=value["attributes"]
        _require(isinstance(attributes,dict) and set(attributes) in ({"type","size"},{"type","size","mtime"})
                 and attributes["type"]=="file" and attributes["size"]==value["bytes"],"SSH write attributes invalid")
        if "mtime" in attributes:_require(type(attributes["mtime"]) is int and 0<=attributes["mtime"]<=0xffffffff,"SSH write mtime invalid")
        return {source}
    if method=="ssh.exec":
        fields={"source","command","observed_at","exit_code","stdout","stderr","stdout_truncated","stderr_truncated"}
        _require(set(value)==fields,"SSH exec result fields differ")
        source=_ssh_source(value["source"],workspace)
        _require(json.loads(source)["execute"] is True,"SSH exec source is not execute-capable")
        _require(isinstance(value["command"],str) and 0<len(value["command"].encode())<=16384
                 and "\0" not in value["command"],"SSH exec command invalid")
        _require(isinstance(value["observed_at"],str) and len(value["observed_at"])<=64,"SSH exec time invalid")
        try:
            parsed_time=datetime.fromisoformat(value["observed_at"].replace("Z","+00:00"))
            _require(parsed_time.tzinfo is not None,"SSH exec timestamp timezone absent")
        except ValueError as error:raise BackupError("SSH exec timestamp invalid") from error
        _require(type(value["exit_code"]) is int and -(2**31)<=value["exit_code"]<2**31,"SSH exec exit code invalid")
        _require(isinstance(value["stdout"],str) and len(value["stdout"].encode())<=48*1024,"SSH exec stdout invalid")
        _require(isinstance(value["stderr"],str) and len(value["stderr"].encode())<=8*1024,"SSH exec stderr invalid")
        _require(type(value["stdout_truncated"]) is bool and type(value["stderr_truncated"]) is bool,"SSH exec truncation invalid")
        return {source}
    common={"source","path","canonical_path_observed","observed_at"}
    fields=common|({"text","bytes","sha256","attributes"} if method=="ssh.read" else {"entries","truncated"})
    _require(method in ("ssh.read","ssh.list") and set(value)==fields,"SSH result fields differ")
    source=_ssh_source(value["source"],workspace)
    _require(_ssh_path(value["path"]) and _ssh_path(value["canonical_path_observed"])
             and isinstance(value["observed_at"],str) and len(value["observed_at"])<=64,"SSH path/time invalid")
    try:
        parsed_time=datetime.fromisoformat(value["observed_at"].replace("Z","+00:00"))
        _require(parsed_time.tzinfo is not None,"SSH timestamp timezone absent")
    except ValueError as error:raise BackupError("SSH timestamp invalid") from error
    if method=="ssh.read":
        _require(isinstance(value["text"],str) and "\0" not in value["text"],"SSH text invalid")
        raw=value["text"].encode("utf-8");attributes=value["attributes"]
        _require(type(value["bytes"]) is int and value["bytes"]==len(raw)<=65536 and value["sha256"]==_hash(raw),
                 "SSH text digest differs")
        _require(isinstance(attributes,dict) and set(attributes) in ({"type","size"},{"type","size","mtime"})
                 and attributes["type"]=="file" and type(attributes["size"]) is int
                 and attributes["size"]==len(raw),"SSH file attributes invalid")
        if "mtime" in attributes:_require(type(attributes["mtime"]) is int and 0<=attributes["mtime"]<=0xffffffff,"SSH mtime invalid")
    else:
        _require(type(value["truncated"]) is bool and isinstance(value["entries"],list) and len(value["entries"])<=256,
                 "SSH listing invalid")
        names=set()
        for entry in value["entries"]:
            _require(isinstance(entry,dict) and {"name","type"}<=set(entry)<={"name","type","size","mtime"},
                     "SSH entry fields differ")
            name=entry["name"]
            _require(isinstance(name,str) and 0<len(name.encode("utf-8"))<=4096 and name not in (".","..")
                     and "/" not in name and not any(ord(c)<32 or 127<=ord(c)<=159 for c in name)
                     and name not in names and entry["type"] in
                     ("file","directory","symlink","fifo","character_device","block_device","socket"),"SSH entry invalid")
            names.add(name)
            for key,maximum in (("size",0xffffffffffffffff),("mtime",0xffffffff)):
                if key in entry:_require(type(entry[key]) is int and 0<=entry[key]<=maximum,"SSH attribute invalid")
    return {source}

def _verify_ssh_history(root,entries,workspace,session,history,db_version):
    methods={"ssh.sources","ssh.read","ssh.list","ssh.exec","ssh.write"}
    events={e["event_id"]:e for e in history}
    calls,intents,starts,audits,results={},{},{},{},{}
    def unique(index,key,value):
        _require(_uuid(key) and key not in index,"SSH duplicate identity")
        index[key]=value
    for event in history:
        p=event["payload"];kind=event["type"]
        if kind=="model.response":
            slots=p.get("call_slots")
            if slots is None and "call_slots_asset" in p:slots=_root_json_asset(root,entries,workspace,p["call_slots_asset"])
            _require(isinstance(slots,list),"SSH model slots absent")
            if not any(isinstance(s,dict) and s.get("name") in methods for s in slots):continue
            message=_root_message(root,entries,workspace,p)
            actual=message.get("tool_calls")
            _require(message.get("role")=="assistant" and isinstance(actual,list) and len(actual)==len(slots),
                     "SSH actual call manifest differs")
            for index,(slot,call) in enumerate(zip(slots,actual)):
                _require(slot.get("index")==index and type(slot.get("index")) is int
                         and call.get("id")==slot.get("provider_tool_id")
                         and call.get("type")=="function"
                         and call.get("function",{}).get("name")==slot.get("provider_tool_name")
                         and call.get("function",{}).get("arguments")==slot.get("raw_arguments"),"SSH actual call differs")
                if slot.get("name") in methods:unique(calls,slot["call_id"],(event,slot))
        elif kind=="tool.intent" and p.get("plan",{}).get("name") in methods:unique(intents,p.get("call_id"),event)
        elif kind=="tool.started":
            key=p.get("call_id")
            if _uuid(key):starts.setdefault(key,[]).append(event)
        elif kind=="tool.result":
            key=p.get("call_id")
            if _uuid(key):results.setdefault(key,[]).append(event)
        elif kind=="audit.note" and p.get("action")=="session_history_read":
            permissions=p.get("source_permissions")
            if p.get("method") not in methods and not (isinstance(permissions,list) and any(isinstance(v,dict) and "ssh" in v for v in permissions)):continue
            fields={"action","version","workspace_id","consumer_session_id","source_session_ids","source_permissions",
                    "grant_ids","run_id","step_id","call_id","method","result_bytes","result_sha256"}
            _require(set(p)==fields and db_version>=27 and p["version"]==8 and type(p["version"]) is int
                     and p["workspace_id"]==workspace and p["consumer_session_id"]==session
                     and p["method"] in methods and p["source_session_ids"]==[]
                     and all(_uuid(p[k]) for k in ("run_id","step_id","call_id"))
                     and isinstance(permissions,list) and 1<=len(permissions)<=8,"SSH audit schema invalid")
            grant_ids=p["grant_ids"]
            _require(isinstance(grant_ids,list) and len(grant_ids)==len(permissions)
                     and len(set(grant_ids))==len(grant_ids) and all(_uuid(v) for v in grant_ids),"SSH audit grants invalid")
            sources=[]
            for permission in permissions:
                _require(isinstance(permission,dict) and set(permission)=={"ssh","access"} and permission["access"]=="ssh_read",
                         "SSH audit access invalid")
                sources.append(_ssh_source(permission["ssh"],workspace))
            _require(len(sources)==len(set(sources)) and type(p["result_bytes"]) is int and 0<p["result_bytes"]<=65536
                     and _digest(p["result_sha256"]),"SSH audit result invalid")
            unique(audits,p["call_id"],(event,set(sources)))
    for call,rows in results.items():
        for factual in rows:
            p=factual["payload"]
            completed=p.get("status")=="completed" and p.get("effect") in ("read","write")
            _require(not (completed and (call in audits or call in intents)) or call in calls,
                     "SSH completed result has no SSH call")
            message=_root_message(root,entries,workspace,p)
            try:value=_journal_json(message["content"].encode())
            except (ValueError,TypeError,KeyError):continue
            data=value.get("result") if isinstance(value,dict) else None
            typed=isinstance(data,dict) and (
                isinstance(data.get("source"),dict) and "configuration_sha256" in data["source"]
                or isinstance(data.get("sources"),list) and any(
                    isinstance(source,dict) and "configuration_sha256" in source for source in data["sources"]))
            _require(not typed or (completed and call in calls),"SSH typed result lost its call binding")
    count=0
    for call,(response,slot) in calls.items():
        for factual in results.get(call,[]):
            message=_root_message(root,entries,workspace,factual["payload"])
            try:value=_journal_json(message["content"].encode())
            except (ValueError,TypeError,KeyError):continue
            data=value.get("result") if isinstance(value,dict) else None
            claims=isinstance(data,dict) and any(k in data for k in ("text","entries","sources"))
            _require(not claims or (factual["payload"].get("status")=="completed" and factual["payload"].get("effect")=="read"),
                     "SSH read body relabelled as non-read")
        completed=[r for r in results.get(call,[]) if r["payload"].get("status")=="completed" and r["payload"].get("effect") in ("read","write")]
        if not completed:continue
        _require(len(completed)==1 and len(results[call])==1 and call in audits and call in intents
                 and len(starts.get(call,[]))==1,"SSH completed evidence missing")
        result=completed[0];audit,sources=audits[call];intent=intents[call];started=starts[call][0]
        rp=result["payload"];ap=audit["payload"];sp=response["payload"];ip=intent["payload"]
        snapshot=events.get(sp.get("snapshot_event_id"))
        _require(snapshot is not None and snapshot["type"]=="request.snapshot"
                 and snapshot["payload"].get("purpose")=="main","SSH main snapshot absent")
        message=_root_message(root,entries,workspace,rp);outcome=_journal_json(message["content"].encode())
        effect="write" if slot["name"] in ("ssh.exec","ssh.write") else "read"
        _require(isinstance(outcome,dict) and set(outcome)=={"status","effect","result","artifacts"}
                 and outcome["status"]=="completed" and outcome["effect"]==effect and outcome["artifacts"]==[]
                 and rp.get("effect")==effect and rp.get("tool_layer_failure") is False and rp.get("format_error") is False
                 and result["event_id"]==rp.get("primary_result_event_id")==slot.get("primary_result_event_id")
                 and rp.get("provider_tool_id")==message.get("tool_call_id")==slot.get("provider_tool_id")
                 and message.get("role")=="tool" and ap["method"]==slot["name"],"SSH result identity differs")
        for p in (snapshot["payload"],sp,ip,started["payload"]):
            _require(p.get("run_id")==ap["run_id"] and p.get("step_id")==ap["step_id"],"SSH run/step differs")
        plan=ip["plan"]
        _require(plan.get("name")==slot["name"] and _digest(ip.get("plan_hash"))
                 and plan.get("plan_hash")==ip["plan_hash"]==started["payload"].get("plan_hash"),"SSH plan differs")
        actual_sources=_ssh_result(slot["name"],outcome["result"],workspace)
        raw=json.dumps(outcome["result"],sort_keys=True,separators=(",",":"),ensure_ascii=False).encode()
        _require(actual_sources==sources and ap["result_bytes"]==len(raw) and ap["result_sha256"]==_hash(raw),
                 "SSH audit/result differs")
        arguments=_tool_business_arguments(slot["raw_arguments"])
        if slot["name"]=="ssh.sources":_require(arguments=={} and plan.get("arguments")=={},"SSH sources args invalid")
        elif slot["name"]=="ssh.write":
            _require(isinstance(arguments,dict)
                     and set(arguments) in ({"connection_id","path","content"},
                                            {"connection_id","path","content","create_new"})
                     and _ssh_path(arguments["path"]) and isinstance(arguments["content"],str)
                     and len(arguments["content"].encode("utf-8"))<=65536 and "\0" not in arguments["content"],
                     "SSH write arguments differ")
            create_new=arguments.get("create_new",False)
            normalized={"connection_id":arguments["connection_id"],"path":arguments["path"],
                        "content":arguments["content"],"create_new":create_new}
            _require(type(create_new) is bool and plan.get("arguments")==normalized
                     and outcome["result"]["path"]==arguments["path"]
                     and outcome["result"]["sha256"]==_hash(arguments["content"].encode("utf-8"))
                     and outcome["result"]["bytes"]==len(arguments["content"].encode("utf-8"))
                     and (not create_new or outcome["result"]["created"] is True)
                     and outcome["result"]["source"]["connection_id"]==arguments["connection_id"]
                     and plan.get("ssh")==outcome["result"]["source"],"SSH write args/source differ")
        elif slot["name"]=="ssh.exec":
            _require(isinstance(arguments,dict) and set(arguments)=={"connection_id","command"}
                     and isinstance(arguments["command"],str) and 0<len(arguments["command"].encode())<=16384
                     and "\0" not in arguments["command"] and plan.get("arguments")==arguments
                     and outcome["result"]["command"]==arguments["command"]
                     and outcome["result"]["source"]["connection_id"]==arguments["connection_id"]
                     and plan.get("ssh")==outcome["result"]["source"],"SSH exec args/source differ")
        else:
            _require(isinstance(arguments,dict) and set(arguments)=={"connection_id","path"}
                     and _ssh_path(arguments["path"]) and plan.get("arguments")==arguments
                     and outcome["result"]["path"]==arguments["path"]
                     and outcome["result"]["source"]["connection_id"]==arguments["connection_id"]
                     and plan.get("ssh")==outcome["result"]["source"],"SSH read args/source differ")
        tools=_root_json_asset(root,entries,workspace,snapshot["payload"]["tools_asset"])
        registry=_root_json_asset(root,entries,workspace,snapshot["payload"]["tool_registry_asset"])
        wire=slot["name"].replace(".","_")
        _require(slot["provider_tool_name"]==wire and snapshot["payload"].get("tool_name_mapping",{}).get(wire)==slot["name"]
                 and sum(t.get("function",{}).get("name")==wire for t in tools)==1
                 and sum(t.get("function",{}).get("name")==slot["name"] for t in registry)==1,"SSH tool unexposed")
        sequence=[int(e["seq"]) for e in (snapshot,response,intent,started,audit,result)]
        _require(all(a<b for a,b in zip(sequence,sequence[1:])),"SSH evidence order differs")
        count+=1
    return count


def _verify_root_images(root: Path, files: list[dict], format_version: int) -> int:
    entries = {entry["path"]: entry for entry in files}
    private = [entry for entry in files if entry["path"].split("/")[0] == "root-images"]
    _root_image(format_version == 2 or not private, "legacy backup contains private namespace")
    evidence_sessions = set()
    for entry in files:
        if not entry["path"].startswith("sessions/") or not entry["path"].endswith("/events.jsonl"):
            continue
        with _root_reader(root,entry,MAX_SINGLE_BYTES) as handle:
            digest,total = hashlib.sha256(),0
            while line := handle.readline(MAX_JOURNAL_LINE_BYTES + 1):
                _root_image(len(line) <= MAX_JOURNAL_LINE_BYTES, "private journal line exceeds limit")
                digest.update(line); total += len(line)
                _root_image(total <= entry["bytes"], "private journal grew during scan")
                event = _journal_json(line)
                _root_image(isinstance(event,dict) and isinstance(event.get("payload"),dict),
                            "invalid private journal event")
                payload = event["payload"]
                permissions = payload.get("source_permissions")
                message = payload.get("message", {})
                if event.get("type") == "team.mode.changed" and message is None:
                    # A mode change with no tool-visibility notice has no message body.
                    message = {}
                if ("root_image" in payload or "root_image_projection" in payload or payload.get("method") == _ROOT_IMAGE_METHOD
                        or isinstance(payload.get("plan"),dict) and payload["plan"].get("name") == _ROOT_IMAGE_METHOD
                        or isinstance(permissions,list) and any(isinstance(row,dict)
                            and row.get("access") == "image_read" for row in permissions)
                        or isinstance(payload.get("call_slots"),list) and any(isinstance(row,dict)
                            and (row.get("name") == _ROOT_IMAGE_METHOD or str(row.get("name","")).startswith("ssh.")) for row in payload["call_slots"])
                        or "configuration_sha256" in str(message.get("content", ""))
                        or str(payload.get("method","")).startswith("ssh.")
                        or str(payload.get("plan",{}).get("name","")).startswith("ssh.")
                        or isinstance(permissions,list) and any(isinstance(row,dict) and "ssh" in row for row in permissions)):
                    evidence_sessions.add(entry["path"].split("/")[1])
            _root_image(total == entry["bytes"] and digest.hexdigest() == entry["sha256"],
                        "private journal differs from manifest")
    if not evidence_sessions and not private:
        return 0
    _root_image(format_version == 2, "legacy backup contains image evidence")
    conn = sqlite3.connect(f"file:{quote(str(root / DB_NAME))}?mode=ro&immutable=1", uri=True)
    try:
        for entry in private:
            parts = entry["path"].split("/")
            _root_image(len(parts) == 5 and parts[:2] == ["root-images","v1"]
                        and _uuid(parts[2]) and _uuid(parts[3]) and parts[4].endswith(".png")
                        and _uuid(parts[4][:-4]) and 0 < entry["bytes"] <= 1048576,
                        "invalid private namespace")
            evidence_sessions.add(parts[3])
            owner = conn.execute("SELECT workspace_id FROM sessions WHERE id=? UNION "
                                 "SELECT workspace_id FROM session_retirements WHERE session_id=?",
                                 (parts[3], parts[3])).fetchall()
            _root_image(owner == [(parts[2],)], "private file owner differs")
        count = 0
        seen_sessions=set()
        for session, workspace, head_seq, head_id, head_digest in conn.execute(
            "SELECT s.id,s.workspace_id,h.seq,h.event_id,h.digest FROM sessions s "
            "JOIN journal_heads h ON h.session_id=s.id ORDER BY s.id"
        ):
            if session not in evidence_sessions:
                continue
            seen_sessions.add(session)
            path = f"sessions/{session}/events.jsonl"
            entry = entries.get(path)
            _root_image(entry is not None and entry["bytes"] <= MAX_ATTACHMENT_JOURNAL_BYTES,
                        "missing bounded private journal")
            raw = _root_bytes(root,entry,MAX_ATTACHMENT_JOURNAL_BYTES)
            _root_image(len(raw) == entry["bytes"] and _hash(raw) == entry["sha256"], "private journal bytes differ")
            history = [_journal_json(line) for line in raw.splitlines()]
            _root_image(history and len({event["event_id"] for event in history}) == len(history)
                        and all(event["session_id"] == session and _uuid(event["event_id"])
                                and event["seq"] == str(i+1) and isinstance(event["payload"], dict)
                                for i,event in enumerate(history))
                        and history[-1]["seq"] == str(head_seq) and history[-1]["event_id"] == head_id
                        and history[-1].get("checksum") == head_digest, "private journal identity differs")
            count += _verify_root_image_history(root, entries, workspace, session, history, format_version)
            _verify_ssh_history(root,entries,workspace,session,history,int(conn.execute("PRAGMA user_version").fetchone()[0]))
        tombstones = {session for session, in conn.execute("SELECT session_id FROM session_retirements")}
        _root_image(evidence_sessions <= seen_sessions | tombstones, "private evidence has no durable session")
        return count
    except (sqlite3.Error, OSError, ValueError, TypeError, KeyError, RecursionError) as error:
        raise BackupError("private root image: cannot verify persisted records") from error
    finally:
        conn.close()


def _backup_sqlite(source: Path, destination: Path) -> tuple[int, str, int]:
    try:
        info = os.lstat(source)
    except OSError as exc:
        raise BackupError(f"missing {DB_NAME}") from exc
    _require(not stat.S_ISLNK(info.st_mode), "storage.sqlite3 must not be a symlink")
    _require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "storage.sqlite3 must be an ordinary file")
    _validate_db_schema(source)
    destination.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    try:
        fd = os.open(destination, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        os.close(fd)
    except OSError as exc:
        raise BackupError(f"cannot create SQLite backup file: {exc}") from exc
    source_conn = None
    destination_conn = None
    try:
        source_conn = sqlite3.connect(f"file:{quote(str(source))}?mode=ro", uri=True)
        destination_conn = sqlite3.connect(str(destination))
        source_conn.backup(destination_conn)
        # The source database header carries WAL mode. Switch the completed
        # destination back to DELETE so the backup directory has no WAL/SHM
        # sidecars and can be verified as one self-contained SQLite file.
        destination_conn.execute("PRAGMA journal_mode=DELETE")
        version = int(destination_conn.execute("PRAGMA user_version").fetchone()[0])
        destination_conn.commit()
    except sqlite3.Error as exc:
        raise BackupError(f"SQLite backup failed: {exc}") from exc
    finally:
        if destination_conn is not None:
            destination_conn.close()
        if source_conn is not None:
            source_conn.close()
    for suffix in ("-wal", "-shm", "-journal"):
        sidecar = destination.with_name(destination.name + suffix)
        try:
            sidecar.unlink()
        except FileNotFoundError:
            pass
        except OSError as exc:
            raise BackupError(f"cannot remove SQLite sidecar: {exc}") from exc
    try:
        os.chmod(destination, 0o600)
        digest, size = _sha256_file(destination)
    except OSError as exc:
        raise BackupError(f"cannot hash SQLite backup: {exc}") from exc
    _require(version <= MAX_SUPPORTED_USER_VERSION, f"unsupported SQLite user_version {version}")
    return version, digest, size


def _scan_source(data_dir: Path) -> tuple[list[tuple[str, Path]], list[str]]:
    files: list[tuple[str, Path]] = []
    excluded: list[str] = []

    def walk(directory: Path, prefix: str) -> None:
        try:
            entries = list(os.scandir(directory))
        except OSError as exc:
            raise BackupError(f"cannot read source directory: {exc}") from exc
        for entry in sorted(entries, key=lambda item: item.name):
            rel = f"{prefix}/{entry.name}" if prefix else entry.name
            try:
                info = entry.stat(follow_symlinks=False)
            except OSError as exc:
                raise BackupError(f"cannot stat source entry: {exc}") from exc
            if stat.S_ISLNK(info.st_mode):
                raise BackupError(f"source path is a symlink: {rel}")
            if stat.S_ISDIR(info.st_mode):
                if entry.name.lower() in EXCLUDED_DIRECTORY_NAMES:
                    excluded.append(rel)
                    continue
                walk(Path(entry.path), rel)
                continue
            if not stat.S_ISREG(info.st_mode):
                raise BackupError(f"source path is a special file: {rel}")
            if prefix == "" and entry.name == DB_NAME:
                continue
            if (entry.name.lower() in EXCLUDED_DIRECTORY_NAMES or _is_sensitive_name(entry.name)
                    or (prefix == "" and entry.name == MANIFEST_NAME)):
                excluded.append(rel)
                continue
            _require(info.st_nlink == 1, f"source file is hard-linked: {rel}")
            _require(info.st_size <= MAX_SINGLE_BYTES, f"source file is too large: {rel}")
            files.append((rel, Path(entry.path)))

    walk(data_dir, "")
    return files, sorted(set(excluded))


def _new_directory(output: Path) -> Path:
    parent = output.parent
    _require(parent.exists() and parent.is_dir(), "output parent directory does not exist")
    _require(not parent.is_symlink(), "output parent must not be a symlink")
    if os.path.lexists(output):
        raise BackupError("output already exists; refusing to overwrite")
    staging = parent / f".{output.name}.staging-{uuid.uuid4().hex}"
    try:
        os.mkdir(staging, 0o700)
        os.chmod(staging, 0o700)
    except OSError as exc:
        raise BackupError(f"cannot create staging directory: {exc}") from exc
    return staging


def _publish_staging(staging: Path, output: Path) -> None:
    if os.path.lexists(output):
        raise BackupError("output already exists; refusing to overwrite")
    try:
        os.rename(staging, output)
    except OSError as exc:
        raise BackupError(f"cannot publish output atomically: {exc}") from exc


def _write_json(path: Path, value: Any) -> None:
    data = (json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode("utf-8")
    _require(len(data) <= MAX_MANIFEST_BYTES, "backup manifest exceeds size limit")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(fd, "wb", closefd=False) as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
    finally:
        os.close(fd)
    os.chmod(path, 0o600)


def _config_file(config: Path | None) -> tuple[Path, str] | None:
    if config is None:
        return None
    try:
        info = os.lstat(config)
    except OSError as exc:
        raise BackupError(f"config file does not exist: {config}") from exc
    _require(not stat.S_ISLNK(info.st_mode), "config must not be a symlink")
    _require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "config must be an ordinary file")
    _require(config.name not in ("", ".", ".."), "invalid config filename")
    _require(not _is_sensitive_name(config.name), "refusing to back up a credential-like config")
    return config, f"config/{config.name}"


def backup(data_dir: Path, output: Path, config: Path | None = None) -> dict[str, Any]:
    data_dir = _source_dir(data_dir)
    with _lock_source(data_dir):
        files, excluded = _scan_source(data_dir)
        _require(len(files) + 1 <= MAX_FILES, "too many source files")
        estimated = sum(os.lstat(path).st_size for _, path in files)
        _require(estimated <= MAX_TOTAL_BYTES, "source files exceed total byte limit")
        config_entry = _config_file(config)
        staging = _new_directory(output)
        published = False
        try:
            entries: list[dict[str, Any]] = []
            total_bytes = 0
            for rel, source in files:
                destination = staging / PurePosixPath(rel)
                digest, size = _copy_file(source, destination, root=staging)
                entries.append({"path": rel, "sha256": digest, "bytes": size})
                total_bytes += size
            version, db_digest, db_bytes = _backup_sqlite(data_dir / DB_NAME, staging / DB_NAME)
            entries.append({"path": DB_NAME, "sha256": db_digest, "bytes": db_bytes})
            total_bytes += db_bytes
            config_info = None
            if config_entry is not None:
                source, rel = config_entry
                digest, size = _copy_file(source, staging / PurePosixPath(rel), root=staging)
                entries.append({"path": rel, "sha256": digest, "bytes": size})
                total_bytes += size
                config_info = {"path": rel, "sha256": digest, "bytes": size}
            _require(len(entries) <= MAX_FILES, "too many backup files")
            _require(total_bytes <= MAX_TOTAL_BYTES, "backup exceeds total byte limit")
            entries.sort(key=lambda item: item["path"])
            _require(len({entry["path"] for entry in entries}) == len(entries), "duplicate backup path")
            manifest = {
                "format": FORMAT,
                "schema": SCHEMA,
                "created_at": datetime.now(timezone.utc).isoformat(),
                "user_version": version,
                "sqlite": {
                    "path": DB_NAME,
                    "user_version": version,
                    "sha256": db_digest,
                    "bytes": db_bytes,
                },
                "files": entries,
                "file_count": len(entries),
                "total_bytes": total_bytes,
                "excluded": excluded,
                "config": config_info,
                "limits": {
                    "files": MAX_FILES,
                    "total_bytes": MAX_TOTAL_BYTES,
                    "single_bytes": MAX_SINGLE_BYTES,
                    "manifest_bytes": MAX_MANIFEST_BYTES,
                },
            }
            if version >= 25:
                _verify_document_attachments(staging, entries)
            _verify_root_images(staging, entries, FORMAT)
            _write_json(staging / MANIFEST_NAME, manifest)
            _publish_staging(staging, output)
            published = True
            return manifest
        finally:
            if not published and staging.exists():
                shutil.rmtree(staging, ignore_errors=True)


def _manifest(backup_dir: Path) -> tuple[Path, dict[str, Any]]:
    _require(backup_dir.exists() and backup_dir.is_dir() and not backup_dir.is_symlink(), "backup must be a real directory")
    manifest_path = backup_dir / MANIFEST_NAME
    try:
        info = os.lstat(manifest_path)
    except OSError as exc:
        raise BackupError("backup manifest is missing") from exc
    _require(not stat.S_ISLNK(info.st_mode), "backup manifest must not be a symlink")
    _require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "backup manifest must be an ordinary file")
    _require(stat.S_IMODE(info.st_mode) == 0o600, "backup manifest must be mode 0600")
    _require(info.st_size <= MAX_MANIFEST_BYTES, "backup manifest exceeds size limit")
    try:
        fd = os.open(manifest_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as handle:
            opened = os.fstat(handle.fileno())
            _require(_stamp(opened) == _stamp(info), "backup manifest changed before read")
            content = handle.read(MAX_MANIFEST_BYTES + 1)
            _require(len(content) <= MAX_MANIFEST_BYTES, "backup manifest exceeds size limit")
            _require(_stamp(os.fstat(handle.fileno())) == _stamp(opened), "backup manifest changed during read")
        manifest = json.loads(content.decode("utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise BackupError(f"cannot read backup manifest: {exc}") from exc
    _require(isinstance(manifest, dict), "backup manifest must be an object")
    allowed = {
        "format", "schema", "created_at", "user_version", "sqlite", "files",
        "file_count", "total_bytes", "excluded", "config", "limits",
    }
    _require(set(manifest) <= allowed, "backup manifest has unknown fields")
    for field in ("format", "schema", "created_at", "user_version", "sqlite", "files",
                  "file_count", "total_bytes", "excluded"):
        _require(field in manifest, f"backup manifest is missing {field}")
    _require(
        type(manifest.get("format")) is int and manifest["format"] in (1, FORMAT),
        "unsupported backup format",
    )
    _require(manifest.get("schema") == f"offline-backup/{manifest['format']}", "unsupported backup schema")
    _require(manifest["format"] != 1 or manifest.get("user_version", 0) <= 25,
             "private image schema requires offline-backup/2")
    _require(isinstance(manifest.get("created_at"), str), "invalid backup creation time")
    version = manifest.get("user_version")
    _require(isinstance(version, int) and not isinstance(version, bool), "invalid SQLite user_version")
    _require(0 <= version <= MAX_SUPPORTED_USER_VERSION, f"unsupported SQLite user_version {version}")
    return manifest_path, manifest


def verify(backup_dir: Path) -> dict[str, Any]:
    _, manifest = _manifest(backup_dir)
    files = manifest.get("files")
    _require(isinstance(files, list) and files, "backup manifest has no files")
    _require(len(files) <= MAX_FILES, "backup exceeds file count limit")
    _require(
        isinstance(manifest.get("file_count"), int)
        and not isinstance(manifest.get("file_count"), bool)
        and manifest.get("file_count") == len(files),
        "backup file count mismatch",
    )
    _require(isinstance(manifest.get("total_bytes"), int) and not isinstance(manifest.get("total_bytes"), bool), "invalid backup total bytes")
    _require(0 <= manifest["total_bytes"] <= MAX_TOTAL_BYTES, "backup exceeds total byte limit")
    seen: set[str] = set()
    total = 0
    for entry in files:
        _require(isinstance(entry, dict), "backup file entry is invalid")
        _require(set(entry) == {"path", "sha256", "bytes"}, "backup file entry has unknown fields")
        rel = _validate_rel(entry.get("path"))
        _require(rel not in seen, "duplicate backup path")
        seen.add(rel)
        digest = entry.get("sha256")
        _require(
            isinstance(digest, str)
            and len(digest) == 64
            and all(c in "0123456789abcdef" for c in digest),
            "invalid backup hash",
        )
        size = entry.get("bytes")
        _require(isinstance(size, int) and not isinstance(size, bool) and size >= 0, "invalid backup byte count")
        _require(size <= MAX_SINGLE_BYTES, "backup file exceeds size limit")
        total += size
        _require(total <= MAX_TOTAL_BYTES, "backup exceeds total byte limit")
        path = backup_dir / PurePosixPath(rel)
        try:
            info = os.lstat(path)
        except OSError as exc:
            raise BackupError(f"backup file is missing: {rel}") from exc
        _require(not stat.S_ISLNK(info.st_mode), f"backup file is a symlink: {rel}")
        _require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, f"backup file is not ordinary: {rel}")
        _require(stat.S_IMODE(info.st_mode) == 0o600, f"backup file must be mode 0600: {rel}")
        _require(info.st_size == size, f"backup file size mismatch: {rel}")
        actual_digest, actual_size = _sha256_file(path)
        _require(actual_digest == digest and actual_size == size, f"backup hash mismatch: {rel}")
    _require(total == manifest.get("total_bytes"), "backup total byte count mismatch")
    sqlite_info = manifest.get("sqlite")
    _require(isinstance(sqlite_info, dict), "backup SQLite metadata is missing")
    _require(set(sqlite_info) == {"path", "user_version", "sha256", "bytes"}, "backup SQLite metadata has unknown fields")
    _require(sqlite_info.get("path") == DB_NAME, "backup SQLite path must be storage.sqlite3")
    _require(sqlite_info.get("path") in seen, "backup SQLite file is absent from files")
    _require(sqlite_info.get("user_version") == manifest.get("user_version"), "SQLite version metadata mismatch")
    db_entries = [entry for entry in files if entry["path"] == sqlite_info.get("path")]
    _require(len(db_entries) == 1, "backup SQLite file entry mismatch")
    _require(sqlite_info.get("sha256") == db_entries[0]["sha256"], "SQLite hash metadata mismatch")
    _require(sqlite_info.get("bytes") == db_entries[0]["bytes"], "SQLite byte metadata mismatch")
    actual_version = _validate_db_schema(backup_dir / DB_NAME)
    _require(actual_version == manifest["user_version"], "SQLite user_version mismatch")
    config = manifest.get("config")
    if config is not None:
        _require(isinstance(config, dict), "invalid config metadata")
        _require(set(config) == {"path", "sha256", "bytes"}, "config metadata has unknown fields")
        _require(config.get("path") in seen, "config file is absent from files")
        config_entries = [entry for entry in files if entry["path"] == config.get("path")]
        _require(len(config_entries) == 1, "config file entry mismatch")
        _require(config.get("bytes") == config_entries[0]["bytes"], "config byte count mismatch")
        _require(config.get("sha256") == config_entries[0]["sha256"], "config hash metadata mismatch")
    excluded = manifest.get("excluded")
    _require(isinstance(excluded, list) and all(isinstance(item, str) for item in excluded), "invalid excluded list")
    for item in excluded:
        _validate_rel(item, allow_manifest=True)
    expected_dirs: set[str] = set()
    for rel in seen:
        parent = PurePosixPath(rel).parent
        while str(parent) != ".":
            expected_dirs.add(parent.as_posix())
            parent = parent.parent
    for root, directories, names in os.walk(backup_dir, followlinks=False):
        root_rel = Path(root).relative_to(backup_dir).as_posix()
        for directory in directories:
            path = Path(root) / directory
            _require(not os.path.islink(path), f"backup contains a symlink directory: {directory}")
            rel = path.relative_to(backup_dir).as_posix()
            _require(rel in expected_dirs, f"backup contains an unlisted directory: {rel}")
        for name in names:
            path = Path(root) / name
            rel = path.relative_to(backup_dir).as_posix()
            if rel == MANIFEST_NAME:
                continue
            _require(rel in seen, f"backup contains an unlisted file: {rel}")
            _require(not _is_sensitive_name(name), f"backup contains a credential-like file: {rel}")
            info = os.lstat(path)
            _require(
                stat.S_ISREG(info.st_mode) and info.st_nlink == 1,
                f"backup entry is not an ordinary file: {rel}",
            )
    if actual_version >= 25:
        _verify_document_attachments(backup_dir, files)
    _verify_root_images(backup_dir, files, manifest["format"])
    return manifest


def restore(backup_dir: Path, output: Path) -> None:
    # Use exactly the validated paths and hashes even if the source manifest
    # is replaced after verification. Each copy still checks the frozen hash.
    manifest = verify(backup_dir)
    staging = _new_directory(output)
    published = False
    try:
        for entry in manifest["files"]:
            rel = entry["path"]
            source = backup_dir / PurePosixPath(rel)
            destination = staging / PurePosixPath(rel)
            digest, size = _copy_file(source, destination, root=staging)
            _require(digest == entry["sha256"] and size == entry["bytes"], f"backup changed during restore: {rel}")
        if manifest["user_version"] >= 25:
            _verify_document_attachments(staging, manifest["files"])
        _verify_root_images(staging, manifest["files"], manifest["format"])
        _write_json(staging / MANIFEST_NAME, manifest)
        _publish_staging(staging, output)
        published = True
    finally:
        if not published and staging.exists():
            shutil.rmtree(staging, ignore_errors=True)


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    b = sub.add_parser("backup", help="create a consistent offline backup")
    b.add_argument("--data-dir", required=True, type=Path)
    b.add_argument("--output", required=True, type=Path)
    b.add_argument("--config", type=Path)
    r = sub.add_parser("restore", help="restore a verified backup to a new directory")
    r.add_argument("--backup", required=True, type=Path)
    r.add_argument("--output", required=True, type=Path)
    v = sub.add_parser("verify", help="verify a backup without restoring")
    v.add_argument("--backup", required=True, type=Path)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = _parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "backup":
            manifest = backup(args.data_dir, args.output, args.config)
            print(f"backup: {args.output} files={manifest['file_count']} bytes={manifest['total_bytes']}")
        elif args.command == "restore":
            restore(args.backup, args.output)
            print(f"restore: {args.output}")
        else:
            manifest = verify(args.backup)
            print(f"verify: {args.backup} files={manifest['file_count']} user_version={manifest['user_version']}")
    except BackupError as exc:
        print(f"offline_backup: {exc}", file=sys.stderr)
        return 2
    except OSError as exc:
        print(f"offline_backup: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
