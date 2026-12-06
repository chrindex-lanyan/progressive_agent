#!/usr/bin/env python3
"""Verify a Linux RC archive and exercise a clean packaged Core/WebUI start.

This script is deliberately stdlib-only.  It verifies the archive before and
after extraction, then starts only the extracted Core.  The packaged WebUI is
discovered by the Core from plugins/webui/webui; no source-tree ingress override is
passed.  Provider inference is served by a loopback fixture only.

The acceptance report is written under --output.  The output directory must be
new and empty.  The script never creates commits or tags and never reads a real
provider credential.
"""
from __future__ import annotations

import argparse
import contextlib
import hashlib
import http.client
import json
import os
import re
import secrets
import shutil
import signal
import stat
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import traceback
import uuid
from dataclasses import dataclass, field
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path, PurePosixPath
from typing import Any, Iterable, Mapping, Sequence
from urllib.parse import urlsplit

if __package__:
    from . import pack_release
else:
    import pack_release

PRODUCT = "progressive_agent"
EXPECTED_TARGET = "x86_64-unknown-linux-musl"
RC_TARGET_PLATFORMS = {
    EXPECTED_TARGET: ("linux", "linux-musl"),
    "x86_64-unknown-linux-gnu": ("linux-gnu",),
}
HEX40 = re.compile(r"^[0-9a-f]{40}$")
HEX64 = re.compile(r"^[0-9a-fA-F]{64}$")
UUID_RE = re.compile(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$", re.I)
REQUIRED_FILES = (
    "progressive-agent",
    "README.md",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "config/example.toml",
    "Cargo.lock",
    "MANIFEST.json",
    "SHA256SUMS",
    "plugins/webui/webui",
    "plugins/python-deepseek/run.py",
    "plugins/python-documents/run.py",
    "plugins/python-documents/requirements.txt",
    "scripts/setup_documents.py",
    "plugins/python-pdf-preview/run.py",
)
EXECUTABLE_FILES = frozenset({"progressive-agent", "plugins/webui/webui"})
BANNED_COMPONENTS = frozenset({
    ".git", ".svn", ".hg", "tmp", "temp", ".tmp", ".cache", "cache", "target",
    "node_modules", "__pycache__", ".venv", "venv", "home", "data", "workspace",
    "ingress-token", "provider-keys", "provider-credentials", "credentials",
    "id_rsa", "id_ed25519", ".env", "license-cache", "third-party-licenses",
})
BANNED_SUFFIXES = frozenset({".pem", ".p12", ".pfx", ".key", ".kdbx", ".sqlite", ".db"})
TEXT_SUFFIXES = frozenset({".md", ".txt", ".toml", ".json", ".lock", ".py", ".sh", ".html", ".mjs", ".css", ".yml", ".yaml", ".cfg", ".ini"})
# Bounds are checked before any extraction. A release archive is far below
# these limits; this only stops hostile member counts or declared sizes.
MAX_ARCHIVE_MEMBERS = 4096
MAX_ARCHIVE_UNPACKED_BYTES = 2 * 1024 * 1024 * 1024
SECRET_SCAN_CHUNK = 1024 * 1024
SECRET_SCAN_OVERLAP = 64 * 1024
SECRET_PATTERNS = (
    re.compile(rb"-----BEGIN (?:RSA |EC |OPENSSH |DSA )?PRIVATE KEY-----"),
    re.compile(rb"-----BEGIN OPENSSH PRIVATE KEY-----"),
    re.compile(rb"PA_DEBUG_UI_TOKEN\s*=\s*[^\s#]+"),
    re.compile(rb"PA_PROVIDER_API_KEY\s*=\s*[^\s#]+"),
    re.compile(rb"\bBearer\s+[A-Za-z0-9._~+/=-]{16,}"),
    re.compile(rb"\bsk-[A-Za-z0-9_-]{16,}"),
    re.compile(rb"\bsk-ant-[A-Za-z0-9_-]{16,}"),
    re.compile(rb"\bxox[baprs]-[A-Za-z0-9-]{10,}"),
    re.compile(rb"https?://[^/\s:@]+:[^/\s@]+@"),
    re.compile(rb"[\"']api[_-]?key[\"']\s*:\s*[\"'][^\"'\s]{16,}[\"']", re.I),
)
SENSITIVE_QUERY = re.compile(r"(?i)(token|key|secret|password|authorization)=([^&\s]+)")
# One pass over large release binaries instead of one pass per pattern.
SECRET_COMBINED = re.compile(b"|".join(b"(?:" + pattern.pattern + b")" for pattern in SECRET_PATTERNS))
class AcceptanceError(RuntimeError):
    """A release or clean-start acceptance assertion failed."""


class RpcFailure(AcceptanceError):
    """Structured JSON-RPC failure, including code and non-secret data."""

    def __init__(self, method: str, code: Any, data: Any = None) -> None:
        super().__init__(f"RPC {method} failed with code {code}")
        self.method = method
        self.code = code
        self.data = data


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def normalize_expected_version(value: str) -> tuple[str, str]:
    try:
        return pack_release.normalize_rc_version(value.removeprefix("v"))
    except pack_release.PackError as error:
        raise AcceptanceError("expected-version must be a non-stable semver RC such as v0.2.0-rc.1") from error


def require_clean_output(path: Path) -> Path:
    path = path.expanduser()
    if path.is_symlink():
        raise AcceptanceError("--output must not be a symlink")
    if path.exists():
        if not path.is_dir():
            raise AcceptanceError("--output exists and is not a directory")
        if any(path.iterdir()):
            raise AcceptanceError("--output must be a new empty directory")
    else:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.mkdir(mode=0o700)
    mode = stat.S_IMODE(path.stat().st_mode)
    if mode & 0o077:
        raise AcceptanceError("--output must be private (0700 or stricter)")
    return path.resolve()


def _check_archive_bounds(members: Sequence[tarfile.TarInfo]) -> tuple[int, int]:
    if len(members) > MAX_ARCHIVE_MEMBERS:
        raise AcceptanceError(f"archive contains too many members: {len(members)}")
    total = 0
    for member in members:
        if member.size < 0:
            raise AcceptanceError("archive contains a negative member size")
        if member.isfile():
            total += int(member.size)
            if total > MAX_ARCHIVE_UNPACKED_BYTES:
                raise AcceptanceError("archive declared unpacked size exceeds the acceptance limit")
    return len(members), total


def inspect_archive(archive: Path) -> tuple[tarfile.TarFile, list[tarfile.TarInfo], str, tuple[int, int]]:
    if not archive.is_file() or archive.is_symlink():
        raise AcceptanceError("--archive must be a regular file")
    try:
        handle = tarfile.open(archive, mode="r:gz")
    except (OSError, tarfile.TarError) as exc:
        raise AcceptanceError(f"archive cannot be opened: {type(exc).__name__}") from exc
    roots: set[str] = set()
    names: set[str] = set()
    real: list[tarfile.TarInfo] = []
    root_dirs: list[str] = []
    count = 0
    total = 0
    try:
        # Stream headers instead of materializing getmembers() first. The
        # member and declared-byte limits fail as soon as a hostile archive
        # crosses them, before later members or payloads are consumed.
        for member in handle:
            count += 1
            if count > MAX_ARCHIVE_MEMBERS:
                raise AcceptanceError(f"archive contains too many members: {count}")
            if member.size < 0:
                raise AcceptanceError("archive contains a negative member size")
            if member.isfile():
                total += int(member.size)
                if total > MAX_ARCHIVE_UNPACKED_BYTES:
                    raise AcceptanceError("archive declared unpacked size exceeds the acceptance limit")
            name = member.name
            if not name or "\x00" in name or "\\" in name or name.startswith("/"):
                raise AcceptanceError(f"archive contains an unsafe path: {name!r}")
            if member.issym() or member.islnk():
                raise AcceptanceError(f"archive contains a link entry: {name}")
            if member.ischr() or member.isblk() or member.isfifo() or not (member.isfile() or member.isdir()):
                if member.type in (tarfile.XHDTYPE, tarfile.XGLTYPE):
                    continue
                raise AcceptanceError(f"archive contains a non-file/directory entry: {name}")
            raw = name.rstrip("/")
            parts = PurePosixPath(raw).parts
            if not parts or any(part in ("", ".", "..") for part in parts):
                raise AcceptanceError(f"archive path is not normalized: {name!r}")
            if raw in names:
                raise AcceptanceError(f"archive contains a duplicate path: {raw}")
            names.add(raw)
            roots.add(parts[0])
            if member.isdir() and raw == parts[0]:
                root_dirs.append(raw)
            real.append(member)
        if not real:
            raise AcceptanceError("archive is empty")
        if len(roots) != 1:
            raise AcceptanceError("archive must contain exactly one top-level package directory")
        root = next(iter(roots))
        if not root_dirs or root_dirs[0] != root:
            raise AcceptanceError("archive top-level package is not a directory entry")
        for member in real:
            raw = member.name.rstrip("/")
            lowered = [part.lower() for part in PurePosixPath(raw).parts]
            if any(part in BANNED_COMPONENTS for part in lowered):
                raise AcceptanceError(f"archive contains a forbidden temporary/secret path: {raw}")
            suffix = PurePosixPath(raw).suffix.lower()
            if suffix in BANNED_SUFFIXES:
                raise AcceptanceError(f"archive contains a forbidden key/credential file: {raw}")
    except AcceptanceError:
        handle.close()
        raise
    except (OSError, tarfile.TarError) as exc:
        handle.close()
        raise AcceptanceError(f"archive cannot be read safely: {type(exc).__name__}") from exc
    return handle, real, root, (count, total)


def extract_archive(handle: tarfile.TarFile, members: Sequence[tarfile.TarInfo], output: Path, root: str) -> Path:
    package = output / root
    for member in members:
        raw = member.name.rstrip("/")
        rel = PurePosixPath(raw).relative_to(root) if raw != root else PurePosixPath()
        target = package.joinpath(*rel.parts) if rel.parts else package
        if member.isdir():
            target.mkdir(mode=0o700, parents=True, exist_ok=True)
            continue
        if not target.parent.is_dir():
            target.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        source = handle.extractfile(member)
        if source is None:
            raise AcceptanceError(f"archive file has no payload: {raw}")
        with target.open("wb") as sink:
            shutil.copyfileobj(source, sink)
        os.chmod(target, 0o600)
    for member in sorted(members, key=lambda item: len(PurePosixPath(item.name.rstrip("/")).parts), reverse=True):
        raw = member.name.rstrip("/")
        rel = PurePosixPath(raw).relative_to(root) if raw != root else PurePosixPath()
        target = package.joinpath(*rel.parts) if rel.parts else package
        mode = stat.S_IMODE(member.mode) & 0o777
        if member.isdir():
            os.chmod(target, mode if mode else 0o755)
        else:
            os.chmod(target, mode if mode else 0o644)
    return package


def _safe_relative(path: Path, root: Path) -> str:
    relative = path.relative_to(root).as_posix()
    if not relative or relative == ".":
        raise AcceptanceError("package contains an empty relative path")
    return relative


def _walk_package(package: Path) -> tuple[dict[str, Path], set[str]]:
    files: dict[str, Path] = {}
    dirs: set[str] = set()
    if package.is_symlink() or not package.is_dir():
        raise AcceptanceError("extracted package root is not a real directory")
    for current, directories, names in os.walk(package, followlinks=False):
        current_path = Path(current)
        for name in list(directories):
            item = current_path / name
            if item.is_symlink():
                raise AcceptanceError(f"extracted package contains a symlink: {_safe_relative(item, package)}")
            rel = _safe_relative(item, package)
            lowered = [part.lower() for part in PurePosixPath(rel).parts]
            if any(part in BANNED_COMPONENTS for part in lowered):
                raise AcceptanceError(f"extracted package contains a forbidden path: {rel}")
            dirs.add(rel)
        for name in sorted(names):
            item = current_path / name
            if item.is_symlink():
                raise AcceptanceError(f"extracted package contains a symlink: {_safe_relative(item, package)}")
            if not item.is_file():
                raise AcceptanceError(f"extracted package contains a non-regular entry: {_safe_relative(item, package)}")
            rel = _safe_relative(item, package)
            lowered = [part.lower() for part in PurePosixPath(rel).parts]
            if any(part in BANNED_COMPONENTS for part in lowered):
                raise AcceptanceError(f"extracted package contains a forbidden path: {rel}")
            if PurePosixPath(rel).suffix.lower() in BANNED_SUFFIXES:
                raise AcceptanceError(f"extracted package contains a forbidden credential file: {rel}")
            files[rel] = item
    return files, dirs


def _scan_bytes(label: str, data: bytes) -> None:
    if SECRET_COMBINED.search(data):
        raise AcceptanceError(f"secret-like content found in {label}")


def _scan_stream(label: str, source: Any, limit: int | None = None) -> int:
    tail = b""
    total = 0
    while True:
        chunk = source.read(SECRET_SCAN_CHUNK)
        if not chunk:
            break
        total += len(chunk)
        if limit is not None and total > limit:
            raise AcceptanceError(f"member exceeds its declared size: {label}")
        _scan_bytes(label, tail + chunk)
        tail = (tail + chunk)[-SECRET_SCAN_OVERLAP:]
    _scan_bytes(label, tail)
    return total


def _secret_scan(files: Mapping[str, Path]) -> dict[str, int]:
    scanned = 0
    for rel, path in files.items():
        try:
            with path.open("rb") as handle:
                _scan_stream(f"package file {rel}", handle)
        except OSError as exc:
            raise AcceptanceError(f"cannot read package file for secret scan: {rel}") from exc
        scanned += 1
    return {"scanned_files": scanned}


def _read_json_file(path: Path, label: str) -> Any:
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise AcceptanceError(f"{label} is not valid JSON") from exc
    return value


def _parse_sums(path: Path) -> dict[str, str]:
    try:
        lines = path.read_text(encoding="ascii").splitlines()
    except (OSError, UnicodeError) as exc:
        raise AcceptanceError("SHA256SUMS is not readable ASCII") from exc
    result: dict[str, str] = {}
    for line in lines:
        if not line:
            continue
        match = re.fullmatch(r"([0-9a-fA-F]{64})  (.+)", line)
        if match is None:
            raise AcceptanceError("SHA256SUMS contains a malformed line")
        digest, rel = match.group(1).lower(), match.group(2)
        if rel in result:
            raise AcceptanceError(f"SHA256SUMS contains a duplicate path: {rel}")
        result[rel] = digest
    if not result:
        raise AcceptanceError("SHA256SUMS is empty")
    return result


def validate_package(package: Path, expected_head: str, expected_version: str,
                     scan_secrets: bool = True, *, expected_target: str = EXPECTED_TARGET) -> dict[str, Any]:
    supported_platforms = RC_TARGET_PLATFORMS.get(expected_target)
    if supported_platforms is None:
        raise AcceptanceError("unsupported expected RC target")
    normalized, release_version = normalize_expected_version(expected_version)
    if not HEX40.fullmatch(expected_head):
        raise AcceptanceError("--expected-head must be a full 40-character lowercase Git SHA")
    files, dirs = _walk_package(package)
    for rel in REQUIRED_FILES:
        if rel not in files:
            raise AcceptanceError(f"required package file is missing: {rel}")
    for rel in EXECUTABLE_FILES:
        mode = stat.S_IMODE(files[rel].stat().st_mode)
        if mode != 0o755:
            raise AcceptanceError(f"required executable mode is not 0755: {rel}")
    allowed_exec = set(EXECUTABLE_FILES)
    for rel, path in files.items():
        mode = stat.S_IMODE(path.stat().st_mode)
        if mode & 0o022:
            raise AcceptanceError(f"package file is group/world writable: {rel}")
        if mode & 0o111 and rel not in allowed_exec:
            raise AcceptanceError(f"unexpected executable package file: {rel}")
    for rel in dirs:
        mode = stat.S_IMODE((package / rel).stat().st_mode)
        if mode & 0o022:
            raise AcceptanceError(f"package directory is group/world writable: {rel}")

    manifest = _read_json_file(files["MANIFEST.json"], "MANIFEST.json")
    if not isinstance(manifest, dict):
        raise AcceptanceError("MANIFEST.json must be a JSON object")
    if manifest.get("schema_version") != 1 or manifest.get("product") != PRODUCT:
        raise AcceptanceError("MANIFEST.json product/schema_version is unexpected")
    if manifest.get("version_source") != "explicit_rc":
        raise AcceptanceError("MANIFEST.json version_source must be explicit_rc")
    if manifest.get("release_version") != release_version or manifest.get("normalized_version") != normalized:
        raise AcceptanceError("MANIFEST.json release version does not match --expected-version")
    if manifest.get("head_commit") != expected_head:
        raise AcceptanceError("MANIFEST.json head_commit does not match --expected-head")
    if manifest.get("dirty") is not False or manifest.get("dirty_entry_count") != 0:
        raise AcceptanceError("MANIFEST.json reports a dirty worktree")
    if manifest.get("git_tag") is not None or manifest.get("tag_commit") is not None:
        raise AcceptanceError("MANIFEST.json must not claim a Git tag for an explicit RC")
    if manifest.get("exact_tag_source") is not False:
        raise AcceptanceError("MANIFEST.json exact_tag_source must be false for an explicit RC")
    if manifest.get("debug") is not False:
        raise AcceptanceError("RC acceptance requires a non-debug release archive")
    if manifest.get("target") != expected_target or manifest.get("target_triple") != expected_target:
        raise AcceptanceError(f"MANIFEST.json target and target_triple must be exactly {expected_target}")
    if manifest.get("plat") not in supported_platforms or manifest.get("arch") != "x86_64":
        raise AcceptanceError("MANIFEST.json platform/architecture does not match the expected RC target")
    if manifest.get("package_directory") != package.name:
        raise AcceptanceError("MANIFEST.json package_directory does not match the extracted root")
    expected_package = "release-" + release_version + "-" + PRODUCT
    if package.name != expected_package:
        raise AcceptanceError("extracted package root does not match the explicit RC version")
    archive_name = manifest.get("archive")
    if not isinstance(archive_name, str) or not archive_name.endswith(".tar.gz"):
        raise AcceptanceError("MANIFEST.json archive name is invalid")
    expected_archive_name = expected_package + "-" + str(manifest.get("target", "")) + ".tar.gz"
    if archive_name != expected_archive_name:
        raise AcceptanceError("MANIFEST.json archive name does not match the canonical package root/target")

    manifest_files = manifest.get("files")
    manifest_hashes = manifest.get("file_sha256")
    if not isinstance(manifest_files, list) or not isinstance(manifest_hashes, dict):
        raise AcceptanceError("MANIFEST.json files/file_sha256 is missing")
    listed: dict[str, dict[str, Any]] = {}
    for entry in manifest_files:
        if not isinstance(entry, dict) or not isinstance(entry.get("path"), str):
            raise AcceptanceError("MANIFEST.json contains a malformed file entry")
        rel = entry["path"]
        if rel in listed:
            raise AcceptanceError(f"MANIFEST.json contains a duplicate file entry: {rel}")
        listed[rel] = entry
    actual_checked = set(files) - {"MANIFEST.json", "SHA256SUMS"}
    if set(listed) != actual_checked:
        missing = sorted(actual_checked - set(listed))
        extra = sorted(set(listed) - actual_checked)
        raise AcceptanceError(f"MANIFEST.json file list differs from package (missing={missing[:3]}, extra={extra[:3]})")
    if set(manifest_hashes) != set(listed):
        raise AcceptanceError("MANIFEST.json file_sha256 keys differ from files")
    for rel, entry in listed.items():
        digest = _sha256(files[rel])
        if entry.get("sha256") != digest or manifest_hashes.get(rel) != digest:
            raise AcceptanceError(f"MANIFEST.json digest mismatch: {rel}")
        if entry.get("size") != files[rel].stat().st_size:
            raise AcceptanceError(f"MANIFEST.json size mismatch: {rel}")
        expected_mode = entry.get("mode")
        actual_mode = f"{stat.S_IMODE(files[rel].stat().st_mode):04o}"
        if expected_mode != actual_mode:
            raise AcceptanceError(f"MANIFEST.json mode mismatch: {rel}")
    if "MANIFEST.json" in listed or "SHA256SUMS" in listed:
        raise AcceptanceError("MANIFEST.json must not list itself or SHA256SUMS")

    sums = _parse_sums(files["SHA256SUMS"])
    expected_sum_paths = set(files) - {"SHA256SUMS"}
    if set(sums) != expected_sum_paths:
        raise AcceptanceError("SHA256SUMS does not cover exactly the package files (excluding itself)")
    for rel, digest in sums.items():
        if digest != _sha256(files[rel]):
            raise AcceptanceError(f"SHA256SUMS digest mismatch: {rel}")
    secret_stats = _secret_scan(files) if scan_secrets else {"scanned_files": 0}
    return {
        "manifest": manifest,
        "files": sorted(files),
        "directories": sorted(dirs),
        "secret_scanned_files": secret_stats["scanned_files"],
        "release_version": release_version,
        "normalized_version": normalized,
        "target": manifest.get("target"),
        "archive_name": archive_name,
    }


def verify_archive(archive: Path, output: Path, expected_head: str, expected_version: str,
                   *, expected_target: str = EXPECTED_TARGET) -> dict[str, Any]:
    if expected_target not in RC_TARGET_PLATFORMS:
        raise AcceptanceError("unsupported expected RC target")
    output = require_clean_output(output)
    archive = archive.expanduser()
    if not archive.is_absolute():
        archive = Path.cwd() / archive
    if archive.is_symlink():
        raise AcceptanceError("--archive must not be a symlink")
    input_basename = archive.name
    archive = archive.resolve()
    handle, members, root, archive_stats = inspect_archive(archive)
    try:
        package = extract_archive(handle, members, output, root)
    finally:
        handle.close()
    details = validate_package(package, expected_head, expected_version, expected_target=expected_target)
    if input_basename != details["manifest"].get("archive"):
        raise AcceptanceError("input archive basename does not match MANIFEST.json archive")
    # Re-validate the extracted tree after extraction: links are checked from
    # lstat again rather than trusting the tar metadata path above.
    validate_package(package, expected_head, expected_version, scan_secrets=False, expected_target=expected_target)
    details.update({
        "archive": archive,
        "archive_sha256": _sha256(archive),
        "package_root": package,
        "output": output,
        "archive_member_count": archive_stats[0],
        "archive_declared_bytes": archive_stats[1],
    })
    return details


# Keep the deterministic loopback tool catalog inside the stated fixture budget.
FIXTURE_CONTEXT_WINDOW = 65_536
FIXTURE_CONTEXT_BUDGET = 131_072


PROFILE_TAGS = {
    "open_ai": "OPEN_AI",
    "deep_seek": "DEEP_SEEK",
    "open_ai_responses": "OPEN_AI_RESPONSES",
    "anthropic_messages": "ANTHROPIC_MESSAGES",
}
PROFILE_PATHS = {
    "open_ai": "/chat/completions",
    "deep_seek": "/chat/completions",
    "open_ai_responses": "/responses",
    "anthropic_messages": "/messages",
}
ANTHROPIC_VERSION = "2023-06-01"


class FixtureHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, _format: str, *_args: object) -> None:
        return

    def _json(self, status: int, value: object) -> None:
        payload = json.dumps(value, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Connection", "close")
        self.end_headers()
        with contextlib.suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(payload)
            self.wfile.flush()
        self.close_connection = True

    def _authorized(self) -> bool:
        state = self.server.state  # type: ignore[attr-defined]
        if state.profile == "anthropic_messages":
            return (
                secrets.compare_digest(self.headers.get("x-api-key", ""), state.key)
                and secrets.compare_digest(self.headers.get("anthropic-version", ""), ANTHROPIC_VERSION)
            )
        return secrets.compare_digest(self.headers.get("Authorization", ""), "Bearer " + state.key)

    def _reject(self) -> None:
        state = self.server.state  # type: ignore[attr-defined]
        with state.lock:
            state.auth_failures += 1
        self._json(401, {"error": "unauthorized"})

    def do_GET(self) -> None:
        state = self.server.state  # type: ignore[attr-defined]
        parsed = urlsplit(self.path)
        if parsed.path != "/v1/models":
            with state.lock:
                state.unexpected += 1
            self._json(404, {"error": "not found"})
            return
        if not self._authorized():
            self._reject()
            return
        with state.lock:
            state.management_gets += 1
        if state.profile == "anthropic_messages":
            data = [{"id": item, "display_name": item, "type": "model"} for item in state.models]
            self._json(200, {"data": data, "has_more": False, "last_id": state.models[-1]})
        else:
            self._json(200, {"object": "list", "data": [{"id": item} for item in state.models]})

    def do_POST(self) -> None:
        state = self.server.state  # type: ignore[attr-defined]
        parsed = urlsplit(self.path)
        if parsed.path != "/v1" + PROFILE_PATHS[state.profile]:
            with state.lock:
                state.unexpected += 1
            self._json(404, {"error": "not found"})
            return
        if not self._authorized():
            self._reject()
            return
        try:
            size = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            size = 0
        if size <= 0 or size > 2_000_000:
            with state.lock:
                state.unexpected += 1
            self._json(413, {"error": "body too large"})
            return
        try:
            body = json.loads(self.rfile.read(size))
            text = json.dumps(body, separators=(",", ":"))
        except (UnicodeError, json.JSONDecodeError):
            with state.lock:
                state.unexpected += 1
            self._json(400, {"error": "invalid json"})
            return
        with state.lock:
            state.inference_posts += 1
            state.request_kinds.append(self._classify(body))
        tag = PROFILE_TAGS[state.profile]
        if state.tool_result_present(body):
            with state.lock:
                state.tool_result_posts += 1
            self._send_final(tag)
            return
        if "RC_TOOL_" + tag in text:
            with state.lock:
                state.tool_turns += 1
            self._send_tool_call(tag)
            return
        with state.lock:
            state.text_turns += 1
        self._send_text(tag)

    def _classify(self, body: Mapping[str, Any]) -> str:
        state = self.server.state  # type: ignore[attr-defined]
        if state.tool_result_present(body):
            return "tool_result"
        text = json.dumps(body, separators=(",", ":"))
        if "RC_TOOL_" + PROFILE_TAGS[state.profile] in text:
            return "tool_request"
        return "text_request"

    def _sse(self, event: str | None, value: Mapping[str, Any]) -> None:
        if event:
            self.wfile.write(("event: " + event + "\n").encode("utf-8"))
        self.wfile.write(("data: " + json.dumps(value, separators=(",", ":")) + "\n\n").encode("utf-8"))
        self.wfile.flush()

    def _start_sse(self) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True

    def _send_text(self, tag: str, prefix: str = "RC_TEXT_OK_") -> None:
        state = self.server.state  # type: ignore[attr-defined]
        body = prefix + tag
        self._start_sse()
        if state.profile in ("open_ai", "deep_seek"):
            if state.profile == "deep_seek":
                # DeepSeek thinking is enabled by default when a catalog
                # template leaves it unset. A tool-bearing history must carry
                # reasoning_content on assistant messages, so the fixture
                # emits a bounded reasoning delta too.
                self._sse(None, {
                    "id": "fixture-chat", "object": "chat.completion.chunk", "model": "fixture-model",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "fixture reasoning"},
                                 "finish_reason": None}],
                })
            chunk = {
                "id": "fixture-chat", "object": "chat.completion.chunk", "model": "fixture-model",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": body}, "finish_reason": None}],
            }
            self._sse(None, chunk)
            self._sse(None, {"id": "fixture-chat", "object": "chat.completion.chunk", "model": "fixture-model",
                             "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})
            self.wfile.write(b"data: [DONE]\n\n")
        elif state.profile == "open_ai_responses":
            self._responses_text(body)
        else:
            self._anthropic_text(body)
        self.wfile.flush()

    def _send_tool_call(self, tag: str) -> None:
        state = self.server.state  # type: ignore[attr-defined]
        arguments = json.dumps({"path": "doc.txt"}, separators=(",", ":"))
        self._start_sse()
        if state.profile in ("open_ai", "deep_seek"):
            if state.profile == "deep_seek":
                self._sse(None, {
                    "id": "fixture-chat", "object": "chat.completion.chunk", "model": "fixture-model",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "fixture reasoning"},
                                 "finish_reason": None}],
                })
            chunk = {
                "id": "fixture-chat", "object": "chat.completion.chunk", "model": "fixture-model",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": None, "tool_calls": [{
                    "index": 0, "id": "call_read", "type": "function",
                    "function": {"name": "file_read", "arguments": arguments},
                }]}, "finish_reason": None}],
            }
            self._sse(None, chunk)
            self._sse(None, {"id": "fixture-chat", "object": "chat.completion.chunk", "model": "fixture-model",
                             "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]})
            self.wfile.write(b"data: [DONE]\n\n")
        elif state.profile == "open_ai_responses":
            self._responses_tool(arguments)
        else:
            self._anthropic_tool(arguments)
        self.wfile.flush()

    def _responses_text(self, body: str) -> None:
        message = {"type": "message", "id": "msg_1", "role": "assistant", "content": []}
        self._sse("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": message})
        self._sse("response.output_text.delta", {"type": "response.output_text.delta", "item_id": "msg_1",
                                                 "output_index": 0, "content_index": 0, "delta": body})
        self._sse("response.output_text.done", {"type": "response.output_text.done", "item_id": "msg_1",
                                                "output_index": 0, "content_index": 0, "text": body})
        final_item = {"type": "message", "id": "msg_1", "role": "assistant",
                      "content": [{"type": "output_text", "text": body}]}
        self._sse("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": final_item})
        self._sse("response.completed", {"type": "response.completed", "response": {
            "id": "resp_1", "status": "completed", "output": [final_item],
            "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5},
        }})

    def _responses_tool(self, arguments: str) -> None:
        item = {"type": "function_call", "id": "fc_1", "call_id": "call_read", "name": "file_read",
                "arguments": ""}
        self._sse("response.output_item.added", {"type": "response.output_item.added", "output_index": 0, "item": item})
        self._sse("response.function_call_arguments.delta", {"type": "response.function_call_arguments.delta",
                                                             "item_id": "fc_1", "output_index": 0,
                                                             "delta": arguments})
        self._sse("response.function_call_arguments.done", {"type": "response.function_call_arguments.done",
                                                            "item_id": "fc_1", "output_index": 0,
                                                            "arguments": arguments})
        final_item = {"type": "function_call", "id": "fc_1", "call_id": "call_read", "name": "file_read",
                      "arguments": arguments, "status": "completed"}
        self._sse("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": final_item})
        self._sse("response.completed", {"type": "response.completed", "response": {
            "id": "resp_tool", "status": "completed", "output": [final_item],
            "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5},
        }})

    def _anthropic_start(self) -> None:
        self._sse("message_start", {"type": "message_start", "message": {
            "id": "msg_wire", "type": "message", "role": "assistant", "content": [],
            "model": "fixture-model", "usage": {"input_tokens": 3, "output_tokens": 1},
        }})

    def _anthropic_text(self, body: str) -> None:
        self._anthropic_start()
        self._sse("content_block_start", {"type": "content_block_start", "index": 0,
                                          "content_block": {"type": "text", "text": ""}})
        self._sse("content_block_delta", {"type": "content_block_delta", "index": 0,
                                          "delta": {"type": "text_delta", "text": body}})
        self._sse("content_block_stop", {"type": "content_block_stop", "index": 0})
        self._sse("message_delta", {"type": "message_delta",
                                    "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                                    "usage": {"output_tokens": 2}})
        self._sse("message_stop", {"type": "message_stop"})

    def _anthropic_tool(self, arguments: str) -> None:
        self._anthropic_start()
        self._sse("content_block_start", {"type": "content_block_start", "index": 0,
                                          "content_block": {"type": "tool_use", "id": "toolu_read",
                                                             "name": "file_read", "input": {}}})
        self._sse("content_block_delta", {"type": "content_block_delta", "index": 0,
                                          "delta": {"type": "input_json_delta", "partial_json": arguments}})
        self._sse("content_block_stop", {"type": "content_block_stop", "index": 0})
        self._sse("message_delta", {"type": "message_delta",
                                    "delta": {"stop_reason": "tool_use", "stop_sequence": None},
                                    "usage": {"output_tokens": 2}})
        self._sse("message_stop", {"type": "message_stop"})

    def _send_final(self, tag: str) -> None:
        self._send_text(tag, "RC_TOOL_OK_")


@dataclass
class FixtureState:
    profile: str
    key: str
    models: tuple[str, ...]
    management_gets: int = 0
    inference_posts: int = 0
    auth_failures: int = 0
    unexpected: int = 0
    text_turns: int = 0
    tool_turns: int = 0
    tool_result_posts: int = 0
    request_kinds: list[str] = field(default_factory=list)
    lock: threading.Lock = field(default_factory=threading.Lock)

    def tool_result_present(self, body: Mapping[str, Any]) -> bool:
        if self.profile in ("open_ai", "deep_seek"):
            messages = body.get("messages")
            return isinstance(messages, list) and any(
                isinstance(item, dict) and item.get("role") == "tool" for item in messages
            )
        if self.profile == "open_ai_responses":
            items = body.get("input")
            return isinstance(items, list) and any(
                isinstance(item, dict) and item.get("type") == "function_call_output" for item in items
            )
        messages = body.get("messages")
        if not isinstance(messages, list):
            return False
        for item in messages:
            if not isinstance(item, dict):
                continue
            content = item.get("content")
            if isinstance(content, list) and any(
                isinstance(block, dict) and block.get("type") == "tool_result" for block in content
            ):
                return True
        return False


class LoopbackProvider:
    """Strict loopback HTTP fixture for all four provider wire profiles."""

    def __init__(self, profile: str, key: str | None = None,
                 models: Sequence[str] = ("fixture-model", "fixture-model-alt")) -> None:
        if profile not in PROFILE_TAGS:
            raise AcceptanceError("unknown fixture profile")
        self.state = FixtureState(profile=profile, key=key or ("fixture-" + secrets.token_hex(16)),
                                  models=tuple(models))
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), FixtureHandler)
        self.server.daemon_threads = True
        self.server.block_on_close = False
        self.server.state = self.state  # type: ignore[attr-defined]
        self.thread = threading.Thread(target=self.server.serve_forever, name="rc-provider-fixture", daemon=True)
        self._started = False
        self._stopped = False

    @property
    def key(self) -> str:
        return self.state.key

    @property
    def base_url(self) -> str:
        host, port = self.server.server_address[:2]
        return f"http://{host}:{port}/v1"

    def start(self) -> "LoopbackProvider":
        self.thread.start()
        self._started = True
        return self

    def stop(self) -> None:
        if getattr(self, "_stopped", False):
            return
        errors: list[str] = []
        if getattr(self, "_started", False):
            try:
                self.server.shutdown()
            except Exception as exc:  # noqa: BLE001 - cleanup must aggregate every failure
                errors.append(f"fixture {self.state.profile} shutdown failed: {type(exc).__name__}")
        try:
            self.server.server_close()
        except Exception as exc:  # noqa: BLE001
            errors.append(f"fixture {self.state.profile} server_close failed: {type(exc).__name__}")
        self.thread.join(timeout=3)
        if self.thread.is_alive():
            errors.append(f"fixture {self.state.profile} thread did not exit")
        if errors:
            raise AcceptanceError("; ".join(errors))
        self._stopped = True

    def counts(self) -> dict[str, int]:
        with self.state.lock:
            return {
                "management_gets": self.state.management_gets,
                "inference_posts": self.state.inference_posts,
                "auth_failures": self.state.auth_failures,
                "unexpected": self.state.unexpected,
                "text_turns": self.state.text_turns,
                "tool_turns": self.state.tool_turns,
                "tool_result_posts": self.state.tool_result_posts,
            }

    def assert_strict(self) -> None:
        counts = self.counts()
        if counts["auth_failures"] or counts["unexpected"]:
            raise AcceptanceError(f"fixture {self.state.profile} saw rejected/unexpected requests: {counts}")


def write_acceptance_config(root: Path, token: str) -> tuple[Path, dict[str, Path]]:
    """Create fresh 0700 dirs and a config that never overrides ingress discovery."""
    root = root.resolve()
    dirs = {
        "config": root / "config",
        "data": root / "data",
        "workspace": root / "workspace",
        "home": root / "home",
        "tmp": root / "tmp",
        "cache": root / "cache",
    }
    for name, path in dirs.items():
        path.mkdir(mode=0o700, parents=True, exist_ok=False)
        os.chmod(path, 0o700)
    workspace_file = dirs["workspace"] / "doc.txt"
    workspace_file.write_text("before\n", encoding="utf-8")
    os.chmod(workspace_file, 0o600)
    config = f"""data_dir = {json.dumps(str(dirs['data']))}
workspace_dir = {json.dumps(str(dirs['workspace']))}
log_level = "info"

[ingress]
env_allowlist = ["PATH", "HOME", "PA_DEBUG_UI_TOKEN"]
startup_timeout_ms = 180000
shutdown_timeout_ms = 5000
restart_attempts = 0

[ingress.config]
bind = "127.0.0.1"
port = 0
token_env = "PA_DEBUG_UI_TOKEN"

[runtime]
max_steps = 32
max_tool_calls = 32
max_requests = 64
max_turn_seconds = 120
context_budget_tokens = {FIXTURE_CONTEXT_BUDGET}
model_retry_limit = 0

[runtime.compaction]
enabled = false

[tools]
timeout_ms = 30000
preview_bytes = 16384
max_output_bytes = 1048576
max_file_bytes = 8388608
"""
    path = dirs["config"] / "acceptance.toml"
    path.write_text(config, encoding="utf-8")
    os.chmod(path, 0o600)
    if "command" in config or "PA_INGRESS_CONFIG_JSON" in config:
        raise AcceptanceError("acceptance config must not override packaged ingress discovery")
    if token in config:
        raise AcceptanceError("acceptance config must not contain the ingress token")
    return path, dirs


def acceptance_env(dirs: Mapping[str, Path], token: str) -> dict[str, str]:
    return {
        "PATH": "/usr/local/bin:/usr/bin:/bin",
        "HOME": str(dirs["home"]),
        "TMPDIR": str(dirs["tmp"]),
        "XDG_CACHE_HOME": str(dirs["cache"]),
        "LANG": "C.UTF-8",
        "PYTHONNOUSERSITE": "1",
        "PIP_NO_INDEX": "1",
        "PIP_DISABLE_PIP_VERSION_CHECK": "1",
        "PA_DEBUG_UI_TOKEN": token,
    }


class RpcClient:
    """Minimal authenticated WebUI HTTP client for acceptance RPCs."""

    def __init__(self, endpoint: str, token: str) -> None:
        parsed = urlsplit(endpoint)
        if parsed.scheme != "http" or parsed.hostname not in ("127.0.0.1", "localhost"):
            raise AcceptanceError("WebUI endpoint is not loopback HTTP")
        if parsed.port is None:
            raise AcceptanceError("WebUI endpoint has no port")
        self.host = parsed.hostname
        self.port = parsed.port
        self.base_path = parsed.path.rstrip("/")
        self.token = token
        self.cookie: str | None = None
        self.cookie_name = "pa_session"
        self.workspace_id: str | None = None
        self.request_id = 0
        self.calls: list[str] = []

    def _request(self, method: str, path: str, value: object | None = None,
                 extra: Mapping[str, str] | None = None) -> tuple[int, http.client.HTTPMessage, bytes]:
        headers = {"Accept": "application/json"}
        body: bytes | None = None
        if value is not None:
            body = json.dumps(value, separators=(",", ":")).encode("utf-8")
            headers["Content-Type"] = "application/json"
        if self.cookie:
            headers["Cookie"] = self.cookie_name + "=" + self.cookie
        if extra:
            headers.update(extra)
        connection = http.client.HTTPConnection(self.host, self.port, timeout=30)
        try:
            connection.request(method, self.base_path + path, body=body, headers=headers)
            response = connection.getresponse()
            payload = response.read()
            return response.status, response.headers, payload
        finally:
            connection.close()

    def login(self) -> None:
        status, headers, body = self._request("POST", "/api/login", {"token": self.token})
        if status != 200:
            raise AcceptanceError("WebUI login was rejected")
        cookie = headers.get("Set-Cookie", "")
        first = cookie.split(";", 1)[0]
        name, separator, value = first.partition("=")
        if name not in ("pa_session", "pa_workbench_session") or not separator or not UUID_RE.fullmatch(value):
            raise AcceptanceError("WebUI login did not return a valid session cookie")
        self.cookie = value
        self.cookie_name = name
        if name == "pa_workbench_session":
            result = self.rpc("workbench.list")
            rows = result.get("workspaces") if isinstance(result, dict) else None
            default = [row.get("id") for row in rows if isinstance(row, dict) and row.get("default") is True] if isinstance(rows, list) else []
            if len(default) != 1 or not isinstance(default[0], str) or not UUID_RE.fullmatch(default[0]):
                raise AcceptanceError("workbench did not return exactly one default workspace")
            opened = self.rpc("workbench.open", {"workspace_id": default[0]})
            if not isinstance(opened, dict) or not isinstance(opened.get("workspace"), dict) or opened["workspace"].get("id") != default[0]:
                raise AcceptanceError("workbench did not open the declared default workspace")
            self.workspace_id = default[0]

    def static(self, path: str) -> bytes:
        status, _headers, body = self._request("GET", path)
        if status != 200:
            raise AcceptanceError(f"WebUI static route returned {status}: {path}")
        return body

    def health(self) -> dict[str, Any]:
        status, _headers, body = self._request("GET", "/healthz")
        try:
            value = json.loads(body)
        except (UnicodeError, json.JSONDecodeError) as exc:
            raise AcceptanceError("WebUI health response is not JSON") from exc
        if status != 200 or not isinstance(value, dict) or value.get("ready") is not True:
            raise AcceptanceError("WebUI health is not ready")
        return value

    def rpc(self, method: str, params: Mapping[str, Any] | None = None) -> Any:
        self.request_id += 1
        request_id = self.request_id
        payload = {"jsonrpc": "2.0", "id": request_id, "method": method, "params": dict(params or {})}
        scope = {"X-PA-Workspace": self.workspace_id} if self.workspace_id and not method.startswith("workbench.") else None
        status, _headers, body = self._request("POST", "/rpc", payload, scope)
        self.calls.append(method)
        if status != 200:
            raise AcceptanceError(f"RPC {method} returned HTTP {status}")
        try:
            value = json.loads(body)
        except (UnicodeError, json.JSONDecodeError) as exc:
            raise AcceptanceError(f"RPC {method} returned invalid JSON") from exc
        if not isinstance(value, dict) or value.get("id") != request_id or value.get("jsonrpc") != "2.0":
            raise AcceptanceError(f"RPC {method} returned a mismatched envelope")
        if "error" in value:
            error = value["error"] if isinstance(value["error"], dict) else {}
            raise RpcFailure(method, error.get("code"), error.get("data"))
        if "result" not in value:
            raise AcceptanceError(f"RPC {method} returned no result")
        return value["result"]


class CoreProcess:
    """Own one Core process group and never signal unrelated PIDs."""

    def __init__(self, core: Path, config: Path, cwd: Path, env: Mapping[str, str]) -> None:
        self.core = core
        self.config = config
        self.cwd = cwd
        self.env = dict(env)
        self.process = subprocess.Popen(
            [str(core), "--config", str(config)],
            cwd=str(cwd), env=self.env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.pid = self.process.pid
        self.endpoint: str | None = None
        self.lines: list[str] = []
        self.reader_error: Exception | None = None
        self.lock = threading.Lock()
        self.reader = threading.Thread(target=self._read, name="rc-core-log", daemon=True)
        self.reader.start()

    def _read(self) -> None:
        assert self.process.stdout is not None
        try:
            for raw in self.process.stdout:
                line = raw[:8192].decode("utf-8", "replace").rstrip("\n")
                with self.lock:
                    self.lines.append(line)
                    if len(self.lines) > 4000:
                        del self.lines[:1000]
                for match in re.finditer(r"(?:endpoint=|WebUI ready at\s+)(http://127\.0\.0\.1:[0-9]+)", line):
                    self.endpoint = match.group(1)
        except (OSError, ValueError) as exc:
            self.reader_error = exc

    def wait_ready(self, timeout: float) -> RpcClient:
        deadline = time.monotonic() + timeout
        client: RpcClient | None = None
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise AcceptanceError(f"Core exited before readiness with code {self.process.returncode}")
            with self.lock:
                endpoint = self.endpoint
            if endpoint:
                client = RpcClient(endpoint, self.env["PA_DEBUG_UI_TOKEN"])
                try:
                    client.health()
                    client.login()
                    return client
                except (OSError, http.client.HTTPException, AcceptanceError):
                    client = None
            time.sleep(0.2)
        raise AcceptanceError("Core/WebUI did not become ready before timeout")

    # Test seams: deterministic failure tests set these to zero and inject
    # _group_members / _signal_group / process doubles. They are attributes so
    # production cleanup always has bounded, explicit timeouts.
    term_timeout: float = 8.0
    kill_timeout: float = 5.0
    poll_interval: float = 0.05
    reader_timeout: float = 3.0

    @staticmethod
    def _group_members(pgid: int) -> dict[int, str]:
        """Return {pid: state} for the process group, via Linux /proc.

        This is deliberately group-wide: the leader may be a zombie while a
        child still runs, so a leader-only check is not sufficient evidence.
        """
        try:
            entries = os.listdir("/proc")
        except OSError as exc:
            raise AcceptanceError("cannot inspect /proc for owned process cleanup") from exc
        found: dict[int, str] = {}
        for entry in entries:
            if not entry.isdigit():
                continue
            try:
                stat_text = Path("/proc", entry, "stat").read_bytes()
            except (FileNotFoundError, ProcessLookupError):
                continue
            except OSError as exc:
                raise AcceptanceError("cannot read /proc process state for owned cleanup") from exc
            close = stat_text.rfind(b")")
            fields = stat_text[close + 2:].split() if close >= 0 else []
            if len(fields) < 3:
                raise AcceptanceError("cannot parse /proc process state for owned cleanup")
            state, pgrp = os.fsdecode(fields[0]), fields[2]
            try:
                group = int(pgrp)
            except ValueError as exc:
                raise AcceptanceError("cannot parse /proc process group for owned cleanup") from exc
            if group == pgid:
                found[int(entry)] = state
        return found

    def _live_members(self) -> dict[int, str]:
        return {pid: state for pid, state in self._group_members(self.pid).items() if state != "Z"}

    def _signal_group(self, sig: int) -> None:
        try:
            os.killpg(self.pid, sig)
        except ProcessLookupError:
            return
        except PermissionError as exc:
            raise AcceptanceError("permission denied while stopping owned Core process group") from exc
        except OSError as exc:
            raise AcceptanceError("cannot signal owned Core process group") from exc

    def _wait_leader(self) -> None:
        try:
            self.process.wait(timeout=max(0.0, self.kill_timeout))
        except subprocess.TimeoutExpired as exc:
            raise AcceptanceError("owned Core leader did not exit after SIGKILL") from exc
        except OSError as exc:
            raise AcceptanceError("cannot wait for owned Core leader") from exc

    def stop(self) -> None:
        if getattr(self, "_stopped", False):
            return
        errors: list[str] = []
        if getattr(self, "reader_error", None) is not None:
            errors.append("owned Core log reader failed before cleanup")

        # A reader or /proc pre-check failure must never skip termination. Keep
        # attempting every owned resource and report all failures at the end.
        live: dict[int, str] | None = None
        try:
            live = self._live_members()
        except Exception as exc:  # noqa: BLE001 - cleanup continues best effort
            errors.append(f"cannot inspect owned Core process group: {exc}")
        if live is None or live:
            try:
                self._signal_group(signal.SIGTERM)
            except Exception as exc:  # noqa: BLE001
                errors.append(f"cannot SIGTERM owned Core process group: {exc}")
            if live is not None:
                deadline = time.monotonic() + max(0.0, self.term_timeout)
                while time.monotonic() < deadline:
                    try:
                        live = self._live_members()
                    except Exception as exc:  # noqa: BLE001
                        errors.append(f"cannot recheck owned Core process group: {exc}")
                        live = None
                        break
                    if not live:
                        break
                    if self.poll_interval > 0:
                        time.sleep(self.poll_interval)
        if live is None or live:
            try:
                self._signal_group(signal.SIGKILL)
            except Exception as exc:  # noqa: BLE001
                errors.append(f"cannot SIGKILL owned Core process group: {exc}")
            if live is not None:
                deadline = time.monotonic() + max(0.0, self.kill_timeout)
                while time.monotonic() < deadline:
                    try:
                        live = self._live_members()
                    except Exception as exc:  # noqa: BLE001
                        errors.append(f"cannot recheck owned Core process group: {exc}")
                        live = None
                        break
                    if not live:
                        break
                    if self.poll_interval > 0:
                        time.sleep(self.poll_interval)
                if live:
                    errors.append("owned Core process group is still alive after SIGKILL")

        try:
            self._wait_leader()
        except Exception as exc:  # noqa: BLE001
            errors.append(f"cannot reap owned Core leader: {exc}")
        try:
            remaining = self._group_members(self.pid)
            if remaining:
                errors.append("owned Core process group did not disappear")
        except Exception as exc:  # noqa: BLE001
            errors.append(f"cannot verify owned Core process group cleanup: {exc}")
        try:
            self.reader.join(timeout=self.reader_timeout)
            if self.reader.is_alive():
                errors.append("owned Core log reader failed to exit")
        except Exception as exc:  # noqa: BLE001
            errors.append(f"cannot join owned Core log reader: {exc}")
        if self.process.stdout is not None:
            try:
                self.process.stdout.close()
            except Exception as exc:  # noqa: BLE001
                errors.append(f"owned Core log pipe could not be closed: {exc}")
        if errors:
            raise AcceptanceError("; ".join(errors))
        self._stopped = True


def _require(condition: bool, message: str) -> None:
    if not condition:
        raise AcceptanceError(message)


def wait_until(description: str, predicate: Any, timeout: float = 60.0, interval: float = 0.2) -> Any:
    deadline = time.monotonic() + timeout
    last_error: Exception | None = None
    while time.monotonic() < deadline:
        try:
            value = predicate()
            if value:
                return value
        except (OSError, http.client.HTTPException, AcceptanceError) as exc:
            last_error = exc
        time.sleep(interval)
    if last_error is not None:
        raise AcceptanceError(f"timed out waiting for {description}: {last_error}") from last_error
    raise AcceptanceError(f"timed out waiting for {description}")


def _catalog_models(result: Mapping[str, Any]) -> dict[str, Any]:
    catalog = result.get("catalog")
    if not isinstance(catalog, dict) or not isinstance(catalog.get("providers"), dict):
        raise AcceptanceError("provider.settings.get returned no catalog")
    return catalog




def _canonical_hash(value: Any) -> str:
    encoded = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def snapshot_provider_state(data_dir: Path, get: Mapping[str, Any]) -> dict[str, Any]:
    """Capture full read-only provider/catalog/credential evidence.

    Only hashes and counts are retained; key contents never enter the snapshot
    or report. The complete catalog object is hashed canonically so a silent
    field write cannot hide behind an unchanged revision.
    """
    catalog = _catalog_models(get)
    catalog_file = data_dir / "provider-catalog.json"
    try:
        catalog_bytes = catalog_file.read_bytes()
    except OSError as exc:
        raise AcceptanceError("provider-catalog.json is missing or unreadable") from exc
    keys_dir = data_dir / "provider-keys"
    if keys_dir.is_symlink() or not keys_dir.is_dir():
        raise AcceptanceError("managed provider credential directory is missing")
    key_hashes: dict[str, str] = {}
    for item in sorted(keys_dir.iterdir(), key=lambda value: value.name):
        if item.is_symlink() or not item.is_file():
            raise AcceptanceError("managed provider credential directory contains a non-regular entry")
        key_hashes[item.name] = _sha256(item)
    return {
        "catalog_sha256": _canonical_hash(catalog),
        "catalog_default_sha256": _canonical_hash(catalog.get("default")),
        "revision": get.get("revision"),
        "settings_file_sha256": hashlib.sha256(catalog_bytes).hexdigest(),
        "settings_file_size": len(catalog_bytes),
        "key_hashes": key_hashes,
    }


def require_snapshot_unchanged(before: Mapping[str, Any], after: Mapping[str, Any], label: str) -> None:
    if before != after:
        changed = sorted(set(before) | set(after))
        changed = [name for name in changed if before.get(name) != after.get(name)]
        raise AcceptanceError(f"{label} changed provider/catalog/credential state: {changed}")


def build_initial_catalog(get: Mapping[str, Any], fixtures: Mapping[str, LoopbackProvider]) -> tuple[dict[str, Any], dict[str, str]]:
    defaults = get.get("defaults")
    if not isinstance(defaults, dict) or not isinstance(defaults.get("provider"), dict) or not isinstance(defaults.get("model"), dict):
        raise AcceptanceError("provider.settings.get returned no provider/model defaults")
    catalog = json.loads(json.dumps(get.get("catalog") or {"default": None, "providers": {}}))
    if not isinstance(catalog.get("providers"), dict):
        raise AcceptanceError("provider catalog providers is not an object")
    catalog["providers"] = {}
    credentials: dict[str, str] = {}
    provider_ids = {
        "open_ai": "rc-openai",
        "deep_seek": "rc-deepseek",
        "open_ai_responses": "rc-responses",
        "anthropic_messages": "rc-anthropic",
    }
    for profile, provider_id in provider_ids.items():
        fixture = fixtures[profile]
        provider = json.loads(json.dumps(defaults["provider"]))
        provider.update({
            "name": "RC loopback " + profile,
            "enabled": True,
            "profile": profile,
            "base_url": fixture.base_url,
            "api_key_env": "",
            "api_key_file": "",
            "connect_timeout_ms": 3000,
            "idle_timeout_ms": 5000,
            "total_timeout_ms": 10000,
            "headers": {},
            "proxy": None,
            "models": {},
        })
        model = json.loads(json.dumps(defaults["model"]))
        model.update({
            "wire_model": "fixture-model",
            "label": "RC fixture model",
            "enabled": True,
            "context_window": FIXTURE_CONTEXT_WINDOW,
            "max_output_tokens": 2048,
            "output_tokens": 512,
            "vision": False,
            "vision_enabled": False,
            "thinking": False,
            "thinking_levels": [],
            "default_thinking_level": None,
            "thinking_level_map": {},
            "tools": True,
        })
        provider["models"] = {"fixture-model": model}
        catalog["providers"][provider_id] = provider
        credentials[provider_id] = fixture.key
    catalog["default"] = {"provider_id": "rc-openai", "model_id": "fixture-model"}
    return catalog, credentials


def save_provider_catalog(rpc: RpcClient, catalog: Mapping[str, Any], expected_revision: Any,
                          credentials: Mapping[str, str] | None = None) -> dict[str, Any]:
    params: dict[str, Any] = {"catalog": dict(catalog)}
    if expected_revision is not None:
        params["expected_revision"] = expected_revision
    if credentials:
        params["credentials"] = dict(credentials)
    result = rpc.rpc("provider.settings.save", params)
    if not isinstance(result, dict):
        raise AcceptanceError("provider.settings.save returned a non-object")
    return result


def managed_key_check(data_dir: Path, fixtures: Mapping[str, LoopbackProvider]) -> dict[str, Any]:
    directory = data_dir / "provider-keys"
    if not directory.is_dir() or directory.is_symlink():
        raise AcceptanceError("managed provider credential directory is missing")
    if stat.S_IMODE(directory.stat().st_mode) & 0o077:
        raise AcceptanceError("managed provider credential directory is not private")
    files = [item for item in directory.iterdir() if item.is_file()]
    if len(files) < len(fixtures):
        raise AcceptanceError("provider.settings.save did not persist all managed credentials")
    values: dict[str, str] = {}
    for item in files:
        if stat.S_IMODE(item.stat().st_mode) != 0o600:
            raise AcceptanceError("managed provider credential file is not 0600")
        values[item.name] = item.read_text(encoding="utf-8")
    for fixture in fixtures.values():
        if fixture.key not in values.values():
            raise AcceptanceError("managed provider credential does not match the fixture key")
    return {"directory": str(directory), "file_count": len(files), "mode": "0600"}


def discover_models(rpc: RpcClient, provider_id: str) -> dict[str, Any]:
    result = rpc.rpc("provider.models.discover", {"provider_id": provider_id})
    if not isinstance(result, dict) or not isinstance(result.get("models"), list):
        raise AcceptanceError("provider.models.discover returned no models list")
    return result


def merge_discovered_model(get: Mapping[str, Any], catalog: Mapping[str, Any], candidate: Mapping[str, Any]) -> dict[str, Any]:
    defaults = get.get("defaults")
    if not isinstance(defaults, dict) or not isinstance(defaults.get("model"), dict):
        raise AcceptanceError("provider.settings.get returned no model template")
    suggested = candidate.get("suggested_id")
    wire = candidate.get("wire_model")
    if not isinstance(suggested, str) or not suggested or not isinstance(wire, str) or not wire:
        raise AcceptanceError("discovery candidate has no suggested_id/wire_model")
    merged = json.loads(json.dumps(catalog))
    provider_id = "rc-openai"
    provider = merged.get("providers", {}).get(provider_id)
    if not isinstance(provider, dict) or not isinstance(provider.get("models"), dict):
        raise AcceptanceError("local catalog has no open_ai provider to merge a candidate")
    if suggested in provider["models"]:
        raise AcceptanceError("discovery candidate suggested_id already exists")
    definition = json.loads(json.dumps(defaults["model"]))
    definition.update({
        "wire_model": wire,
        "label": candidate.get("display_name") or suggested,
        "enabled": True,
        "context_window": FIXTURE_CONTEXT_WINDOW,
        "max_output_tokens": 2048,
        "output_tokens": 512,
        "vision": False,
        "vision_enabled": False,
        "thinking": False,
        "thinking_levels": [],
        "default_thinking_level": None,
        "thinking_level_map": {},
        "tools": True,
    })
    provider["models"][suggested] = definition
    return merged


def _session_id(result: Mapping[str, Any]) -> str:
    for value in (result, result.get("state"), result.get("session")):
        if isinstance(value, dict):
            session = value.get("session", value)
            if isinstance(session, dict) and isinstance(session.get("id"), str):
                return session["id"]
    raise AcceptanceError("session.create returned no session id")


def _transcript(rpc: RpcClient, session_id: str) -> list[dict[str, Any]]:
    result = rpc.rpc("session.transcript", {"session_id": session_id, "after_seq": "0", "limit": 128})
    messages = result.get("messages") if isinstance(result, dict) else None
    return [item for item in messages if isinstance(item, dict)] if isinstance(messages, list) else []


def _message_texts(messages: Sequence[Mapping[str, Any]]) -> list[str]:
    texts: list[str] = []
    for item in messages:
        message = item.get("message")
        if not isinstance(message, dict):
            continue
        for key in ("content", "display_content"):
            value = item.get(key) if key == "display_content" else message.get(key)
            if isinstance(value, str):
                texts.append(value)
        if isinstance(item.get("display_content"), str):
            texts.append(item["display_content"])
    return texts


def wait_turn(rpc: RpcClient, session_id: str, marker: str, timeout: float = 60.0) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    def observe() -> tuple[list[dict[str, Any]], dict[str, Any]] | str | None:
        state = rpc.rpc("session.state", {"session_id": session_id})
        if not isinstance(state, dict):
            return None
        pending = state.get("pending_approval_id")
        if isinstance(pending, str):
            return "read-only RC fixture unexpectedly requested tool approval"
        messages = _transcript(rpc, session_id)
        if marker in "\n".join(_message_texts(messages)) and state.get("active_run_id") is None:
            return messages, state
        controls = state.get("controls")
        if isinstance(controls, dict) and controls.get("needs_review"):
            return "session entered needs_review instead of completing a fixture turn"
        return None
    result = wait_until(f"session turn {marker}", observe, timeout=timeout)
    # Terminal tool states are not transient RPC errors to be retried.
    if isinstance(result, str):
        raise AcceptanceError(result)
    return result


def create_session(rpc: RpcClient, title: str, selection: Mapping[str, str]) -> str:
    result = rpc.rpc("session.create", {
        "title": title,
        "operation_id": str(uuid.uuid4()),
        "selection": {"provider_id": selection["provider_id"], "model_id": selection["model_id"]},
    })
    session_id = _session_id(result)

    def configured() -> bool:
        state = rpc.rpc("session.state", {"session_id": session_id})
        if not isinstance(state, dict):
            return False
        configuration = state.get("configuration")
        return isinstance(configuration, dict) and configuration.get("ready") is True

    wait_until("session configuration", configured, timeout=20)
    return session_id


def run_turn(rpc: RpcClient, session_id: str, text: str, marker: str) -> list[dict[str, Any]]:
    baseline = len(_transcript(rpc, session_id))
    rpc.rpc("session.submit", {
        "session_id": session_id, "text": text, "operation_id": str(uuid.uuid4()),
    })
    messages, _state = wait_turn(rpc, session_id, marker)
    if len(messages) <= baseline:
        raise AcceptanceError("session turn produced no new transcript records")
    return messages


PROVIDER_IDS = {
    "open_ai": "rc-openai",
    "deep_seek": "rc-deepseek",
    "open_ai_responses": "rc-responses",
    "anthropic_messages": "rc-anthropic",
}


def _sanitize(text: str, secrets_to_hide: Sequence[str]) -> str:
    result = text
    for secret in secrets_to_hide:
        if secret:
            result = result.replace(secret, "[REDACTED]")
    # Fixture keys are generated as fixture-<hex>. Redact them even when a
    # cleanup helper raised before the explicit key list was assembled.
    result = re.sub(r"\bfixture-[0-9a-f]{16,}\b", "[REDACTED]", result, flags=re.IGNORECASE)
    result = re.sub(r"\brc-fake-[0-9a-f]{16,}\b", "[REDACTED]", result, flags=re.IGNORECASE)
    result = re.sub(r"(?i)authorization:\s*bearer\s+\S+", "Authorization: Bearer [REDACTED]", result)
    result = re.sub(r"(?i)x-api-key:\s*\S+", "x-api-key: [REDACTED]", result)
    result = SENSITIVE_QUERY.sub(lambda m: m.group(1) + "=[REDACTED]", result)
    return result


def _write_private(path: Path, text: str) -> None:
    path.write_text(text, encoding="utf-8")
    os.chmod(path, 0o600)


def _run_runtime(package: Path, output: Path, details: Mapping[str, Any], token: str) -> dict[str, Any]:
    runtime_root = output / "runtime"
    runtime_root.mkdir(mode=0o700)
    os.chmod(runtime_root, 0o700)
    config, dirs = write_acceptance_config(runtime_root, token)
    env = acceptance_env(dirs, token)
    fixtures: dict[str, LoopbackProvider] = {}
    core: CoreProcess | None = None
    client: RpcClient | None = None
    secrets_to_hide = [token]
    report: dict[str, Any] = {
        "scope": "packaged Core + packaged native WebUI + loopback provider fixtures",
        "config": str(config),
        "runtime_root": str(runtime_root),
        "dir_modes": {name: oct(stat.S_IMODE(path.stat().st_mode)) for name, path in dirs.items()},
        "profiles": {},
        "browser": "delegated_to_lead",
    }
    log_text = ""
    result: dict[str, Any] | None = None
    failure: Exception | None = None
    cleanup_errors: list[str] = []
    try:
        # Start fixtures incrementally inside the guarded region so a partial
        # startup is always cleaned up by the same finally path.
        for profile in PROFILE_TAGS:
            fixture = LoopbackProvider(profile)
            fixtures[profile] = fixture
            fixture.start()
            secrets_to_hide.append(fixture.key)
        core = CoreProcess(package / "progressive-agent", config, package, env)
        client = core.wait_ready(240)
        report["core_pid"] = core.pid
        report["endpoint"] = core.endpoint
        # Handshake and packaged static files over the real HTTP ingress.
        html = client.static("/")
        _require(b"login" in html.lower() or b"pa_webui" in html.lower(), "packaged WebUI index did not contain the login UI")
        client.static("/static/app.mjs")
        client.static("/static/styles.css")
        health = client.health()
        info = client.rpc("system.info")
        provider_get = client.rpc("provider.settings.get")
        workspace_method = "workspace.get" if client.workspace_id else "workspace.settings.get"
        _require(isinstance(info, dict), "system.info is not an object")
        capabilities = info.get("capabilities")
        if not isinstance(capabilities, list):
            capabilities = []
        for needed in ("session.create", "session.submit", "provider.settings.get", "provider.settings.save",
                       "provider.models.discover", workspace_method):
            _require(needed in capabilities, f"system.info does not advertise {needed}")
        _require(isinstance(provider_get, dict), "provider.settings.get is not an object")
        workspace_get = client.rpc(workspace_method)
        _require(isinstance(workspace_get, dict), f"{workspace_method} is not an object")
        if client.workspace_id:
            binding = workspace_get.get("workspace")
            _require(isinstance(binding, dict) and binding.get("workspace_id") == client.workspace_id,
                     "workspace.get does not identify the selected workbench worker")
            paths = [binding.get("workspace_dir")]
        else:
            paths = [workspace_get.get(section, {}).get("workspace_dir")
                     for section in ("effective", "current")]
        expected_workspace = str(dirs["workspace"].resolve())
        _require(all(isinstance(path, str) and os.path.realpath(path) == expected_workspace for path in paths),
                 f"{workspace_method} does not identify the fresh acceptance path")
        report["handshake"] = {"health": health.get("version"), "capabilities_advertised": True,
                               "static": ["/", "/static/app.mjs", "/static/styles.css"],
                               "rpc": ["system.info", "provider.settings.get", workspace_method]}
        report["ingress_source"] = "packaged_auto_discovery"
        _require("command = " not in config.read_text(encoding="utf-8"), "acceptance config overrides ingress command")
        _require("PA_INGRESS_CONFIG_JSON" not in os.environ, "acceptance environment overrides ingress config")
        _require(os.environ.get("PA_PROVIDER_API_KEY") is None, "acceptance must not inherit a real provider key")

        catalog, credentials = build_initial_catalog(provider_get, fixtures)
        revision_before = provider_get.get("revision")
        save_result = save_provider_catalog(client, catalog, revision_before, credentials)
        saved_get = client.rpc("provider.settings.get")
        saved_catalog = _catalog_models(saved_get)
        _require(set(saved_catalog["providers"]) == set(PROVIDER_IDS.values()), "saved catalog does not contain all four providers")
        _require(saved_catalog.get("default") == catalog["default"], "saved catalog default changed")
        report["provider_catalog"] = {
            "source": saved_get.get("source"),
            "revision": saved_get.get("revision"),
            "providers": sorted(saved_catalog["providers"]),
            "default": saved_catalog.get("default"),
            "credentials_supported": saved_get.get("credentials_supported") is True,
        }
        report["managed_credentials"] = managed_key_check(dirs["data"], fixtures)

        # Explicit discovery is the only management GET. It must not mutate
        # catalog bytes, revision, credentials, or defaults.
        discovery: dict[str, Any] = {}
        save_calls_before = client.calls.count("provider.settings.save")
        for profile, provider_id in PROVIDER_IDS.items():
            before = client.rpc("provider.settings.get")
            before_catalog = _catalog_models(before)
            before_revision = before.get("revision")
            before_snapshot = snapshot_provider_state(dirs["data"], before)
            model_count = len(before_catalog["providers"][provider_id]["models"])
            before_inference = fixtures[profile].counts()["inference_posts"]
            result = discover_models(client, provider_id)
            after = client.rpc("provider.settings.get")
            after_catalog = _catalog_models(after)
            after_snapshot = snapshot_provider_state(dirs["data"], after)
            _require(after.get("revision") == before_revision, "discovery changed provider settings revision")
            _require(len(after_catalog["providers"][provider_id]["models"]) == model_count,
                     "discovery auto-added a model")
            _require(before_catalog.get("default") == after_catalog.get("default"),
                     "discovery changed the default selection")
            require_snapshot_unchanged(before_snapshot, after_snapshot, "discovery " + profile)
            _require(fixtures[profile].counts()["management_gets"] == 1,
                     "discovery did not perform exactly one management GET")
            _require(fixtures[profile].counts()["inference_posts"] == before_inference,
                     "discovery performed inference")
            discovery[profile] = {
                "provider_id": provider_id,
                "models": [item.get("wire_model") for item in result["models"]],
                "suggested_ids": [item.get("suggested_id") for item in result["models"]],
                "revision_unchanged": True,
                "catalog_unchanged": True,
                "default_unchanged": True,
                "revision": before_revision,
                "catalog_sha256": before_snapshot["catalog_sha256"],
                "catalog_default_sha256": before_snapshot["catalog_default_sha256"],
                "settings_file_sha256": before_snapshot["settings_file_sha256"],
                "settings_file_sha256_after": after_snapshot["settings_file_sha256"],
                "settings_file_size": before_snapshot["settings_file_size"],
                "managed_key_hashes": before_snapshot["key_hashes"],
                "managed_key_hashes_after": after_snapshot["key_hashes"],
            }
        _require(client.calls.count("provider.settings.save") == save_calls_before,
                 "discovery auto-saved provider settings")

        candidate = None
        for item in client.rpc("provider.models.discover", {"provider_id": "rc-openai"}).get("models", []):
            if isinstance(item, dict) and item.get("wire_model") == "fixture-model-alt":
                candidate = item
                break
        _require(candidate is not None, "discovery fixture did not return fixture-model-alt")
        local_get = client.rpc("provider.settings.get")
        local_catalog = _catalog_models(local_get)
        merged_catalog = merge_discovered_model(local_get, local_catalog, candidate)
        expected_revision = local_get.get("revision")
        default_before = json.loads(json.dumps(local_catalog.get("default")))
        merge_result = save_provider_catalog(client, merged_catalog, expected_revision, None)
        merged_get = client.rpc("provider.settings.get")
        merged_catalog_after = _catalog_models(merged_get)
        _require(merged_get.get("revision") != expected_revision, "explicit candidate save did not advance revision")
        _require(merged_catalog_after.get("default") == default_before, "explicit candidate save changed the default")
        _require(candidate["suggested_id"] in merged_catalog_after["providers"]["rc-openai"]["models"],
                 "explicit candidate was not added to the local catalog")
        authoritative_snapshot = snapshot_provider_state(dirs["data"], merged_get)
        stale_error: RpcFailure | None = None
        try:
            save_provider_catalog(client, local_catalog, expected_revision, None)
        except RpcFailure as exc:
            stale_error = exc
        _require(stale_error is not None, "stale expected_revision save was accepted")
        _require(stale_error.code == -32020, "stale save did not return CONFLICT (-32020)")
        stale_data = stale_error.data if isinstance(stale_error.data, dict) else {}
        _require(stale_data.get("code") == "provider_settings_revision_mismatch",
                 "stale save did not return provider_settings_revision_mismatch")
        stale_get = client.rpc("provider.settings.get")
        stale_snapshot = snapshot_provider_state(dirs["data"], stale_get)
        require_snapshot_unchanged(authoritative_snapshot, stale_snapshot, "stale CAS rejection")
        _require(stale_get.get("revision") == merged_get.get("revision"),
                 "stale CAS rejection changed provider revision")
        report["discovery"] = discovery
        report["explicit_discovery"] = {
            "provider_id": "rc-openai",
            "candidate_wire_model": candidate["wire_model"],
            "candidate_suggested_id": candidate["suggested_id"],
            "default_unchanged": True,
            "save_revision_before": expected_revision,
            "save_revision_after": merged_get.get("revision"),
            "save_result_revision": merge_result.get("revision"),
            "stale_cas": {
                "rpc_code": stale_error.code,
                "data_code": stale_data.get("code"),
                "revision": authoritative_snapshot["revision"],
                "catalog_sha256": authoritative_snapshot["catalog_sha256"],
                "settings_file_sha256": authoritative_snapshot["settings_file_sha256"],
                "settings_file_sha256_after": stale_snapshot["settings_file_sha256"],
                "managed_key_hashes": authoritative_snapshot["key_hashes"],
                "managed_key_hashes_after": stale_snapshot["key_hashes"],
                "revision_after": stale_snapshot["revision"],
                "unchanged": True,
            },
        }

        # Each profile gets independent text and tool sessions. Keeping the
        # tool turn on a fresh session avoids carrying unrelated history into
        # the tool schema budget while still exercising the tool round-trip.
        for profile, provider_id in PROVIDER_IDS.items():
            fixture = fixtures[profile]
            tag = PROFILE_TAGS[profile]
            text_session_id = create_session(client, "RC text " + profile,
                                              {"provider_id": provider_id, "model_id": "fixture-model"})
            text_messages = run_turn(
                client, text_session_id,
                "RC_TEXT_" + tag + " Reply with the fixture text marker.",
                "RC_TEXT_OK_" + tag,
            )
            tool_session_id = create_session(client, "RC tool " + profile,
                                             {"provider_id": provider_id, "model_id": "fixture-model"})
            tool_messages = run_turn(
                client, tool_session_id,
                "RC_TOOL_" + tag + " Read doc.txt with the file_read tool, then answer.",
                "RC_TOOL_OK_" + tag,
            )
            counts = fixture.counts()
            _require(counts["text_turns"] == 1, f"{profile} text turn count differs")
            _require(counts["tool_turns"] == 1, f"{profile} tool request count differs")
            _require(counts["tool_result_posts"] == 1, f"{profile} tool result was not returned to the provider")
            _require(counts["inference_posts"] == 3, f"{profile} inference POST count differs")
            tool_records = [
                item for item in tool_messages
                if isinstance(item.get("message"), dict) and item["message"].get("role") == "tool"
            ]
            _require(bool(tool_records), f"{profile} transcript has no tool result")
            tool_text = json.dumps(tool_records, ensure_ascii=False)
            _require("before" in tool_text, f"{profile} tool result does not contain the file content")
            _require(any("RC_TEXT_OK_" + tag in text for text in _message_texts(text_messages)),
                     f"{profile} text final marker missing")
            report["profiles"][profile] = {
                "text_session_id": text_session_id,
                "tool_session_id": tool_session_id,
                "provider_id": provider_id,
                "text_marker": "RC_TEXT_OK_" + tag,
                "tool_marker": "RC_TOOL_OK_" + tag,
                "tool_records": len(tool_records),
                "counts": counts,
            }
            fixture.assert_strict()
            _require(fixture.counts()["auth_failures"] == 0, f"{profile} fixture saw auth failures")

        # Restart the same owned process group and verify persistence and
        # network-free replay. The fixture counters must not move.
        client.rpc("provider.settings.get")
        before_restart = {profile: fixtures[profile].counts() for profile in fixtures}
        core.stop()
        with core.lock:
            first_log_text = "\n".join(core.lines)
        _write_private(output / "core-first.log", _sanitize(first_log_text, secrets_to_hide))
        report["first_core_log"] = "core-first.log"
        report["first_core_stopped"] = True
        core = CoreProcess(package / "progressive-agent", config, package, env)
        client = core.wait_ready(240)
        report["restart_core_pid"] = core.pid
        restart_get = client.rpc("provider.settings.get")
        restart_catalog = _catalog_models(restart_get)
        _require(restart_catalog.get("default") == default_before, "restart changed the default model")
        _require(candidate["suggested_id"] in restart_catalog["providers"]["rc-openai"]["models"],
                 "restart lost the explicit discovered model")
        session_list = client.rpc("session.list", {"lifecycle": "active", "limit": 100})
        sessions = session_list.get("sessions") if isinstance(session_list, dict) else None
        _require(isinstance(sessions, list), "session.list after restart returned no sessions")
        session_ids = {item.get("id") for item in sessions if isinstance(item, dict)}
        for profile, record in report["profiles"].items():
            for kind in ("text", "tool"):
                session_id = record[kind + "_session_id"]
                _require(session_id in session_ids, f"restart lost {profile} {kind} session")
                messages = _transcript(client, session_id)
                texts = "\n".join(_message_texts(messages))
                marker = record[kind + "_marker"]
                _require(marker in texts, f"restart lost {profile} {kind} transcript")
                replay = client.rpc("session.replay", {"session_id": session_id})
                _require(isinstance(replay, dict), "session.replay returned a non-object")
                _require(replay.get("network_called") is False, "replay called the network")
                _require(replay.get("tools_called") is False, "replay called tools")
                _require(replay.get("replayable") is True, "replay is not replayable")
                replay_requests = replay.get("requests")
                expected_requests = 1 if kind == "text" else 2
                _require(isinstance(replay_requests, list), "replay returned no requests array")
                _require(len(replay_requests) == expected_requests,
                         f"{profile} {kind} replay request count differs: expected {expected_requests}")
                _require(all(isinstance(item, dict) and item.get("matches") is True for item in replay_requests),
                         f"{profile} {kind} replay request digest did not match")
                record.setdefault("replay", {})[kind] = {
                    "network_called": False, "tools_called": False, "replayable": True,
                    "request_count": len(replay_requests), "all_matches": True,
                }
        for profile in fixtures:
            after = fixtures[profile].counts()
            _require(after == before_restart[profile], "restart/replay changed provider fixture counters")
        report["restart"] = {
            "catalog_revision": restart_get.get("revision"),
            "default_unchanged": True,
            "sessions_restored": len(report["profiles"]) * 2,
            "transcripts_restored": True,
            "replay_network_free": True,
            "fixture_counts_unchanged": True,
        }
        report["provider_fixture_counts"] = {profile: fixtures[profile].counts() for profile in fixtures}
        report["status"] = "passed"
        result = report
    except Exception as exc:  # noqa: BLE001 - failure is reported after cleanup
        failure = exc
    finally:
        # Cleanup never suppresses a failure. Every owned Core attempt and
        # every fixture gets its own try, so one error cannot skip the rest.
        log_name = "core.log"
        if core is not None:
            try:
                core.stop()
            except Exception as exc:  # noqa: BLE001
                cleanup_errors.append(_sanitize(f"core cleanup failed: {type(exc).__name__}: {exc}", secrets_to_hide))
            with core.lock:
                log_text = "\n".join(core.lines)
            log_name = "core-restart.log" if report.get("restart_core_pid") is not None else "core.log"
            report["core_log"] = log_name
        for profile, fixture in fixtures.items():
            try:
                fixture.stop()
            except Exception as exc:  # noqa: BLE001
                cleanup_errors.append(_sanitize(f"fixture {profile} cleanup failed: {type(exc).__name__}: {exc}", secrets_to_hide))
        if core is not None:
            try:
                _write_private(output / log_name, _sanitize(log_text, secrets_to_hide))
            except OSError as exc:
                cleanup_errors.append(_sanitize(f"core log write failed: {type(exc).__name__}: {exc}", secrets_to_hide))
        if cleanup_errors:
            report["cleanup_errors"] = list(cleanup_errors)
            report["status"] = "failed"
        if failure is not None:
            message = _sanitize(str(failure), secrets_to_hide)
            if cleanup_errors:
                message += "; cleanup: " + "; ".join(cleanup_errors)
            raise AcceptanceError(message) from None
        if result is None:
            result = report
    return result


def run_acceptance(archive: Path, output: Path, expected_head: str, expected_version: str,
                   token: str | None = None, *, expected_target: str = EXPECTED_TARGET) -> tuple[int, dict[str, Any]]:
    output = require_clean_output(output)
    token = token or ("rc-fake-" + secrets.token_hex(24))
    report: dict[str, Any] = {
        "schema_version": 1,
        "started_at_utc": datetime.now(timezone.utc).replace(microsecond=0).isoformat(),
        "archive": str(archive.resolve()),
        "output": str(output),
        "expected_head": expected_head,
        "expected_version": expected_version,
        "expected_target": expected_target,
        "status": "failed",
        "failure": None,
        "browser": "delegated_to_lead",
        "limitations": [
            "Browser/Firefox behavior is not exercised by this script; Lead runs the browser acceptance separately.",
            "This script never reads a real provider credential or the tmp DeepSeek key.",
        ],
    }
    try:
        details = verify_archive(archive, output, expected_head, expected_version, expected_target=expected_target)
        report["archive_checks"] = {
            "sha256": details["archive_sha256"],
            "package_root": details["package_root"].name,
            "release_version": details["release_version"],
            "normalized_version": details["normalized_version"],
            "target": details["target"],
            "file_count": len(details["files"]),
            "directory_count": len(details["directories"]),
            "member_count": details["archive_member_count"],
            "declared_unpacked_bytes": details["archive_declared_bytes"],
            "secret_scanned_files": details["secret_scanned_files"],
            "manifest_version_source": details["manifest"].get("version_source"),
            "exact_head": details["manifest"].get("head_commit"),
            "dirty": details["manifest"].get("dirty"),
            "sha256sums_verified": True,
            "manifest_file_hashes_verified": True,
        }
        runtime_report = _run_runtime(details["package_root"], output, details, token)
        report["runtime"] = runtime_report
        _require(runtime_report.get("status") == "passed", "runtime cleanup or acceptance did not pass")
        report["status"] = "passed"
    except Exception as exc:  # noqa: BLE001 - boundary report must be complete
        report["failure"] = {
            "type": type(exc).__name__,
            "message": _sanitize(str(exc), [token]),
            "trace_tail": _sanitize("".join(traceback.format_exception_only(type(exc), exc)).strip(), [token]),
        }
    finally:
        report["finished_at_utc"] = datetime.now(timezone.utc).replace(microsecond=0).isoformat()
        safe = _sanitize(json.dumps(report, ensure_ascii=False, indent=2, sort_keys=True), [token])
        try:
            _write_private(output / "acceptance-report.json", safe + "\n")
        except OSError:
            # If the report cannot be written, fail closed rather than claim a
            # successful acceptance.
            report["status"] = "failed"
            report["failure"] = {"type": "OSError", "message": "acceptance report could not be written"}
    return (0 if report["status"] == "passed" else 1), report


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="release_rc_acceptance.py",
        description=(
            "Verify a Linux x86_64 RC archive, extract it into a new empty "
            "directory, and exercise a clean packaged Core/WebUI start with four "
            "strict loopback provider profiles."
        ),
    )
    parser.add_argument("--archive", required=True, type=Path, help="RC tar.gz archive")
    parser.add_argument("--output", required=True, type=Path, help="new empty extraction/output directory")
    parser.add_argument("--expected-head", required=True, help="full 40-character clean HEAD commit")
    parser.add_argument("--expected-version", required=True,
                        help="explicit RC version, for example v0.2.0-rc.1")
    parser.add_argument("--expected-target", choices=tuple(RC_TARGET_PLATFORMS), default=EXPECTED_TARGET,
                        help="expected Rust target triple (defaults to x86_64 musl)")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    code, report = run_acceptance(args.archive, args.output, args.expected_head, args.expected_version,
                                  expected_target=args.expected_target)
    if code == 0:
        print(f"acceptance passed; report: {args.output.resolve() / 'acceptance-report.json'}")
    else:
        failure = report.get("failure") or {}
        print(f"acceptance failed: {failure.get('type', 'AcceptanceError')}: {failure.get('message', 'unknown failure')}",
              file=sys.stderr)
    return code


if __name__ == "__main__":
    raise SystemExit(main())
