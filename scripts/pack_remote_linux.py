#!/usr/bin/env python3
"""Delegate Linux release packaging (`./pack.sh`) to a remote Linux host over SSH.

Syncs the exact local Git snapshot (via incremental `git bundle` + optional
CRLF-normalized working-tree overlay for non-RC dirty builds) into an isolated
temporary directory on the remote Linux host, reuses existing Cargo target
caches without modifying the remote repository, runs `./pack.sh`, downloads the
built archives/AppImages + `.sha256` sidecars into the local output directory,
and verifies every SHA-256 checksum locally.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import io
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
from typing import Sequence

CHUNK_SIZE = 1024 * 1024
TEXT_EXTS = {
    ".rs",
    ".toml",
    ".lock",
    ".py",
    ".sh",
    ".ps1",
    ".json",
    ".md",
    ".mjs",
    ".js",
    ".html",
    ".css",
    ".txt",
    ".yml",
    ".yaml",
    ".sql",
}
TEXT_NAMES = {".gitignore"}
ARTIFACT_SUFFIXES = (
    ".tar.gz",
    ".tar.gz.sha256",
    ".AppImage",
    ".AppImage.sha256",
)


class RemotePackError(RuntimeError):
    """User-facing error during remote Linux packaging."""


@dataclass(frozen=True)
class RemoteLinuxOptions:
    host: str
    package: str = "all"
    platform: str = "linux"
    arch: str | None = None
    debug: bool = False
    rc_version: str | None = None
    remote_repo: str | None = None


@dataclass(frozen=True)
class DownloadedArtifact:
    path: Path
    sha256: str


def _validate_ssh_host(host: str) -> str:
    cleaned = host.strip()
    if (
        not cleaned
        or cleaned.startswith("-")
        or any(ch.isspace() or ord(ch) < 32 for ch in cleaned)
    ):
        raise RemotePackError(f"invalid --linux-host value: {host!r}")
    return cleaned


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(CHUNK_SIZE)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def _git_capture(root: Path, args: Sequence[str], desc: str) -> str:
    try:
        proc = subprocess.run(
            ["git", "-c", "core.quotepath=false", *args],
            cwd=str(root),
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as exc:
        raise RemotePackError(f"{desc}: cannot run git: {exc}") from exc
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise RemotePackError(f"{desc} failed (exit {proc.returncode}): {detail}")
    return proc.stdout


def _is_ancestor(root: Path, ancestor: str, descendant: str) -> bool:
    if not ancestor or len(ancestor) < 7:
        return False
    proc = subprocess.run(
        ["git", "merge-base", "--is-ancestor", ancestor, descendant],
        cwd=str(root),
        capture_output=True,
        check=False,
    )
    return proc.returncode == 0


def _ssh_capture(host: str, remote_cmd: str, desc: str) -> str:
    try:
        proc = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", host, remote_cmd],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except OSError as exc:
        raise RemotePackError(f"{desc}: cannot run ssh: {exc}") from exc
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip()
        raise RemotePackError(f"{desc} on {host} failed (exit {proc.returncode}): {detail}")
    return proc.stdout


def _probe_remote_repo(host: str, configured_repo: str | None) -> tuple[str | None, list[str]]:
    """Inspect whether the remote host has an existing repo to share objects and caches."""
    if configured_repo:
        probe_script = (
            f"REPO={shlex.quote(configured_repo)}; "
            'if [ -d "$REPO/.git" ] || [ -f "$REPO/.git" ]; then '
            'REPO=$(cd -- "$REPO" && pwd -P); '
            'printf "REPO=%s\\n" "$REPO"; '
            'git -C "$REPO" rev-parse --verify HEAD 2>/dev/null | sed "s/^/OID=/"; '
            'git -C "$REPO" rev-parse --verify main 2>/dev/null | sed "s/^/OID=/"; '
            "else printf 'MISSING_REPO\\n'; fi"
        )
    else:
        # A migrated checkout may still live under its old parent. Check the
        # origin before reusing any other same-name directory as a build cache.
        probe_script = r"""
for cand in "$HOME/github/progressive_agent" "$HOME/progressive_agent" "$HOME"/*/progressive_agent; do
    [ -d "$cand/.git" ] || [ -f "$cand/.git" ] || continue
    if [ "$cand" != "$HOME/github/progressive_agent" ] && [ "$cand" != "$HOME/progressive_agent" ]; then
        origin=$(git -C "$cand" config --local --get remote.origin.url 2>/dev/null) || continue
        case "${origin%.git}" in
            git@github.com:chrindex-lanyan/progressive_agent|https://github.com/chrindex-lanyan/progressive_agent) ;;
            *) continue ;;
        esac
    fi
    cand=$(cd -- "$cand" && pwd -P) || continue
    printf "REPO=%s\n" "$cand"
    git -C "$cand" rev-parse --verify HEAD 2>/dev/null | sed "s/^/OID=/"
    git -C "$cand" rev-parse --verify main 2>/dev/null | sed "s/^/OID=/"
    break
done
"""
    out = _ssh_capture(host, probe_script, "probe remote Linux repository")
    remote_repo: str | None = None
    oids: list[str] = []
    for line in out.splitlines():
        line = line.strip()
        if line == "MISSING_REPO" and configured_repo:
            raise RemotePackError(
                f"configured --linux-repo does not exist or is not a Git repository on {host}: "
                f"{configured_repo}"
            )
        if line.startswith("REPO="):
            remote_repo = line[len("REPO=") :]
        elif line.startswith("OID="):
            oid = line[len("OID=") :].strip()
            if oid and oid not in oids:
                oids.append(oid)
    return remote_repo, oids


def _build_git_bundle(
    root: Path,
    head_oid: str,
    remote_oids: Sequence[str],
    bundle_path: Path,
) -> bool:
    """Create a minimal Git bundle containing `HEAD` and reachable tags.

    Returns `False` if the remote repository already has `HEAD` (no bundle needed).
    """
    if head_oid in remote_oids:
        return False

    base_oid = next((oid for oid in remote_oids if _is_ancestor(root, oid, head_oid)), None)
    tag_ref: str | None = None
    tag_proc = subprocess.run(
        ["git", "describe", "--tags", "--abbrev=0"],
        cwd=str(root),
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if tag_proc.returncode == 0 and tag_proc.stdout.strip():
        candidate = f"refs/tags/{tag_proc.stdout.strip()}"
        if base_oid is None or not _is_ancestor(root, candidate, base_oid):
            tag_ref = candidate

    if base_oid is not None:
        args = ["bundle", "create", str(bundle_path), f"^{base_oid}", "HEAD"]
        if tag_ref:
            args.append(tag_ref)
    else:
        args = ["bundle", "create", str(bundle_path), "HEAD", "--tags"]

    _git_capture(root, args, "git bundle create")
    return True


def _build_dirty_overlay(root: Path) -> tuple[bytes | None, list[str]]:
    """Pack uncommitted local modifications (CRLF->LF normalized) and deleted paths."""
    changed_tracked = [
        line
        for line in _git_capture(
            root,
            ["diff", "--no-renames", "--name-only", "--diff-filter=ACMR", "HEAD"],
            "git diff modified files",
        ).splitlines()
        if line
    ]
    untracked = [
        line
        for line in _git_capture(
            root,
            ["ls-files", "--others", "--exclude-standard"],
            "git ls-files untracked",
        ).splitlines()
        if line
    ]
    deleted = [
        line
        for line in _git_capture(
            root,
            ["diff", "--no-renames", "--name-only", "--diff-filter=D", "HEAD"],
            "git diff deleted files",
        ).splitlines()
        if line
    ]
    files = sorted(set(changed_tracked + untracked))
    if not files and not deleted:
        return None, []

    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for rel in files:
            full = root / rel
            if not full.is_file():
                continue
            data = full.read_bytes()
            if full.suffix.lower() in TEXT_EXTS or full.name in TEXT_NAMES:
                data = data.replace(b"\r\n", b"\n")
            info = tarfile.TarInfo(name=rel.replace("\\", "/"))
            info.size = len(data)
            info.mtime = int(full.stat().st_mtime)
            info.mode = 0o755 if full.suffix.lower() in {".sh", ".py"} else 0o644
            tf.addfile(info, io.BytesIO(data))
    return (buf.getvalue() if files else None), deleted


def _upload_bytes(host: str, remote_path: str, payload: bytes, desc: str) -> None:
    cmd = ["ssh", "-o", "BatchMode=yes", host, f"cat > {shlex.quote(remote_path)}"]
    try:
        proc = subprocess.run(cmd, input=payload, capture_output=True, check=False)
    except OSError as exc:
        raise RemotePackError(f"{desc}: cannot run ssh: {exc}") from exc
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", errors="replace").strip()
        raise RemotePackError(f"{desc} to {host} failed (exit {proc.returncode}): {detail}")


def _build_remote_pack_args(options: RemoteLinuxOptions) -> list[str]:
    args: list[str] = ["--package", options.package]
    if options.debug:
        args.append("--debug")
    if options.rc_version is not None:
        args.extend(["--rc-version", options.rc_version])
    args.append(options.platform)
    if options.arch:
        args.append(options.arch)
    return args


def _parse_sha256_sidecar(sidecar: Path) -> tuple[str, str]:
    text = sidecar.read_text(encoding="utf-8").strip()
    parts = text.split(None, 1)
    if len(parts) != 2 or len(parts[0]) != 64:
        raise RemotePackError(f"malformed remote checksum sidecar: {sidecar.name}")
    return parts[0].lower(), parts[1].strip()


def _verify_and_publish_downloads(
    staging_dir: Path, out_dir: Path
) -> list[DownloadedArtifact]:
    files = sorted(p for p in staging_dir.iterdir() if p.is_file())
    if not files:
        raise RemotePackError("remote Linux pack produced no downloadable artifacts")

    # Verify every downloaded checksum sidecar against its paired archive/AppImage.
    verified_digests: dict[str, str] = {}
    for sidecar in files:
        if not sidecar.name.endswith(".sha256"):
            continue
        expected_sha, recorded_name = _parse_sha256_sidecar(sidecar)
        target_name = sidecar.name[: -len(".sha256")]
        if recorded_name != target_name:
            raise RemotePackError(
                f"checksum sidecar {sidecar.name} references unexpected file {recorded_name!r}"
            )
        target_file = staging_dir / target_name
        if not target_file.is_file():
            raise RemotePackError(
                f"checksum sidecar {sidecar.name} is missing its paired artifact {target_name}"
            )
        actual_sha = _sha256_file(target_file)
        if actual_sha != expected_sha:
            raise RemotePackError(
                f"downloaded Linux artifact {target_name} failed SHA-256 verification: "
                f"expected {expected_sha}, got {actual_sha}"
            )
        verified_digests[target_name] = actual_sha

    if not verified_digests:
        raise RemotePackError("remote Linux pack produced no .sha256 verified artifacts")
    unverified = [
        p.name for p in files if not p.name.endswith(".sha256") and p.name not in verified_digests
    ]
    if unverified:
        raise RemotePackError(
            "remote Linux pack produced artifact(s) without a verified .sha256 sidecar: "
            + ", ".join(unverified)
        )

    out_dir.mkdir(parents=True, exist_ok=True)
    published: list[DownloadedArtifact] = []
    for src in files:
        dst = out_dir / src.name
        tmp = out_dir / f".{src.name}.tmp"
        try:
            shutil.copyfile(src, tmp)
            os.replace(tmp, dst)
        except BaseException:
            tmp.unlink(missing_ok=True)
            raise
        if src.name in verified_digests:
            published.append(DownloadedArtifact(path=dst, sha256=verified_digests[src.name]))
    return published


def _extract_remote_artifacts_tar(tar_bytes: bytes, dest_dir: Path) -> None:
    with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:*") as tf:
        for member in tf.getmembers():
            if not member.isfile():
                continue
            name = Path(member.name).name
            if name != member.name or not name.endswith(ARTIFACT_SUFFIXES):
                raise RemotePackError(f"unexpected file in remote artifact stream: {member.name!r}")
            extracted = tf.extractfile(member)
            if extracted is None:
                continue
            with (dest_dir / name).open("wb") as out_f:
                shutil.copyfileobj(extracted, out_f, CHUNK_SIZE)


def build_remote_linux(
    root: Path,
    out_dir: Path,
    options: RemoteLinuxOptions,
) -> list[DownloadedArtifact]:
    """Build Linux release artifacts on a remote host via SSH and download them locally."""
    host = _validate_ssh_host(options.host)
    head_oid = _git_capture(root, ["rev-parse", "HEAD"], "git rev-parse HEAD").strip()
    if not head_oid:
        raise RemotePackError("git rev-parse HEAD returned an empty commit")

    dirty_lines = [
        line
        for line in _git_capture(root, ["status", "--porcelain=v1"], "git status").splitlines()
        if line.strip()
    ]
    if dirty_lines and options.rc_version is not None:
        raise RemotePackError("--rc-version requires a clean Git worktree")

    # For tag-based (non-RC) builds, capture the exact reachable release tag so
    # newly created or moved local tags are faithfully reflected in the disposable
    # remote `$WORK` clone even when `$REMOTE_REPO` already contains `HEAD`.
    local_tag: tuple[str, str] | None = None
    if options.rc_version is None:
        tag_proc = subprocess.run(
            ["git", "describe", "--tags", "--abbrev=0"],
            cwd=str(root),
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        if tag_proc.returncode == 0 and tag_proc.stdout.strip():
            tag_name = tag_proc.stdout.strip()
            tag_commit = _git_capture(
                root,
                ["rev-parse", "--verify", f"refs/tags/{tag_name}^{{commit}}"],
                f"resolve local tag {tag_name}",
            ).strip()
            if tag_commit:
                local_tag = (tag_name, tag_commit)

    print(f"remote linux ({host}): probing repository and build cache...", file=sys.stderr)
    remote_repo, remote_oids = _probe_remote_repo(host, options.remote_repo)

    remote_tmp = _ssh_capture(
        host,
        "mktemp -d /tmp/pa-remote-pack.XXXXXX",
        "create remote temporary workspace",
    ).strip()
    if not remote_tmp.startswith("/tmp/pa-remote-pack."):
        raise RemotePackError(f"unexpected remote temporary directory: {remote_tmp!r}")

    try:
        has_bundle = False
        with tempfile.TemporaryDirectory(prefix="pa-bundle-") as local_tmp:
            bundle_file = Path(local_tmp) / "snapshot.bundle"
            has_bundle = _build_git_bundle(root, head_oid, remote_oids, bundle_file)
            if has_bundle:
                bundle_bytes = bundle_file.read_bytes()
                print(
                    f"remote linux ({host}): uploading git snapshot ({len(bundle_bytes)} bytes)...",
                    file=sys.stderr,
                )
                _upload_bytes(
                    host,
                    f"{remote_tmp}/snapshot.bundle",
                    bundle_bytes,
                    "upload git bundle",
                )

        overlay_bytes: bytes | None = None
        deleted_paths: list[str] = []
        if dirty_lines:
            overlay_bytes, deleted_paths = _build_dirty_overlay(root)
            if overlay_bytes is not None:
                print(
                    f"remote linux ({host}): uploading working-tree overlay ({len(overlay_bytes)} bytes)...",
                    file=sys.stderr,
                )
                _upload_bytes(
                    host,
                    f"{remote_tmp}/overlay.tar.gz",
                    overlay_bytes,
                    "upload working-tree overlay",
                )

        pack_args = " ".join(shlex.quote(arg) for arg in _build_remote_pack_args(options))
        del_cmds = "\n".join(f"rm -f -- {shlex.quote(p)}" for p in deleted_paths)
        remote_repo_q = shlex.quote(remote_repo) if remote_repo else '""'
        head_q = shlex.quote(head_oid)
        tmp_q = shlex.quote(remote_tmp)
        tag_sync_cmd = (
            f'git -C "$WORK" tag -f -- {shlex.quote(local_tag[0])} {shlex.quote(local_tag[1])}'
            if local_tag is not None
            else ""
        )

        build_script = f"""set -euo pipefail
export PATH="$HOME/.cargo/bin:$PATH"
TMP_ROOT={tmp_q}
REMOTE_REPO={remote_repo_q}
WORK="$TMP_ROOT/work"
OUT="$TMP_ROOT/out"
mkdir -p "$OUT"
if [ -n "$REMOTE_REPO" ]; then
  git clone --quiet --shared --no-checkout "$REMOTE_REPO" "$WORK"
  if [ -f "$TMP_ROOT/snapshot.bundle" ]; then
    git -C "$WORK" fetch --quiet "$TMP_ROOT/snapshot.bundle" "HEAD:refs/remotes/local/head"
    git -C "$WORK" fetch --quiet "$TMP_ROOT/snapshot.bundle" "+refs/tags/*:refs/tags/*" || true
  fi
  git -C "$WORK" checkout --quiet --detach {head_q}
  CACHE_ROOT="$REMOTE_REPO"
else
  git clone --quiet --no-checkout "$TMP_ROOT/snapshot.bundle" "$WORK"
  git -C "$WORK" checkout --quiet --detach {head_q}
  CACHE_ROOT="$HOME/.cache/progressive-agent-pack"
  mkdir -p "$CACHE_ROOT/target" "$CACHE_ROOT/desktop/src-tauri/target"
fi
{tag_sync_cmd}
cd "$WORK"
{del_cmds}
if [ -f "$TMP_ROOT/overlay.tar.gz" ]; then
  tar -xzf "$TMP_ROOT/overlay.tar.gz"
fi
mkdir -p "$CACHE_ROOT/target" "$CACHE_ROOT/desktop/src-tauri/target"
printf '/target\n/desktop/src-tauri/target\n' >> "$WORK/.git/info/exclude"
rm -rf "$WORK/target" "$WORK/desktop/src-tauri/target"
ln -s "$CACHE_ROOT/target" "$WORK/target"
mkdir -p "$WORK/desktop/src-tauri"
ln -s "$CACHE_ROOT/desktop/src-tauri/target" "$WORK/desktop/src-tauri/target"
PACK_OUT_DIR="$OUT" bash ./pack.sh {pack_args}
"""
        print(f"remote linux ({host}): running ./pack.sh {pack_args}", file=sys.stderr)
        proc = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", host, "bash", "-s"],
            input=build_script.encode("utf-8"),
            check=False,
        )
        if proc.returncode != 0:
            raise RemotePackError(
                f"remote Linux pack.sh on {host} failed with exit code {proc.returncode}"
            )

        fetch_script = f"""set -euo pipefail
OUT={tmp_q}/out
cd "$OUT"
shopt -s nullglob
for f in *.tar.gz; do
  if [ ! -f "$f.sha256" ]; then
    sha256sum "$f" > "$f.sha256"
  fi
done
FILES=(*.tar.gz *.tar.gz.sha256 *.AppImage *.AppImage.sha256)
if [ "${{#FILES[@]}}" -eq 0 ]; then
  echo "no Linux release artifacts found in $OUT" >&2
  exit 1
fi
tar -cf - "${{FILES[@]}}"
"""
        print(f"remote linux ({host}): downloading built Linux artifacts...", file=sys.stderr)
        dl = subprocess.run(
            ["ssh", "-o", "BatchMode=yes", host, "bash", "-s"],
            input=fetch_script.encode("utf-8"),
            capture_output=True,
            check=False,
        )
        if dl.returncode != 0:
            detail = dl.stderr.decode("utf-8", errors="replace").strip()
            raise RemotePackError(
                f"failed to download Linux artifacts from {host} (exit {dl.returncode}): {detail}"
            )

        out_dir.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix="pa-linux-dl-", dir=str(out_dir)) as dl_tmp:
            dl_dir = Path(dl_tmp)
            _extract_remote_artifacts_tar(dl.stdout, dl_dir)
            return _verify_and_publish_downloads(dl_dir, out_dir)
    finally:
        subprocess.run(
            ["ssh", "-o", "BatchMode=yes", host, f"rm -rf -- {shlex.quote(remote_tmp)}"],
            capture_output=True,
            check=False,
        )
