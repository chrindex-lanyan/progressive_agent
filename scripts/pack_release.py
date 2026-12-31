#!/usr/bin/env python3
"""Build progressive_agent Linux release packages (WebUI tar.gz + Desktop AppImage).

On Linux the default build produces both:
  1. the WebUI release directory and tar.gz archive, and
  2. the Desktop AppImage and its .sha256 checksum sidecar.

Use `--package webui` or `--package desktop` to build only one artifact.
Other operating systems will be added later.

By default the release version comes exclusively from a reachable Git tag.
--rc-version adds an explicit non-stable RC path from a clean, exact HEAD and
never consults Cargo.toml for the version. Cargo is used to locate the root
package/target directory and build the workspace binaries. Generated third-party
dependency license texts are intentionally not bundled: the source repository
provides scripts/license_inventory.py and THIRD_PARTY_NOTICES.md for generating
or exporting them on demand. No Git tags or commits are created.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform as host_platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path, PurePosixPath
from typing import Sequence

PRODUCT = "progressive_agent"
BIN_PACKAGES = {
    "progressive-agent": ("Cargo.toml", "progressive-agent"),
    "webui": ("plugins/webui/Cargo.toml", "plugins/webui/webui"),
    "pa-browser": ("plugins/browser/Cargo.toml", "plugins/browser/pa-browser"),
    "pa-provider-deepseek": (
        "plugins/deepseek/Cargo.toml",
        "plugins/deepseek/pa-provider-deepseek",
    ),
    "pa-provider-openai-oauth": (
        "plugins/openai-oauth/Cargo.toml",
        "plugins/openai-oauth/pa-provider-openai-oauth",
    ),
    "pa-provider-coding-plans": (
        "plugins/coding-plans/Cargo.toml",
        "plugins/coding-plans/pa-provider-coding-plans",
    ),
}
EXPECTED_BINS = tuple(BIN_PACKAGES)
SSH_PLUGIN_MANIFEST = "plugins/ssh/plugin.json"
SSH_PLUGIN_REL = "plugins/ssh/pa-workspace-ssh"
HELPER_LINUX_TARGETS = (
    ("x86_64", "x86_64-unknown-linux-musl"),
    ("aarch64", "aarch64-unknown-linux-musl"),
)
REQUIRED_PACKAGE_FILES = (
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
    "config/default.toml",
    "config/example.toml",
    "Cargo.lock",
)
CHUNK_SIZE = 1024 * 1024
PACKAGE_MODES = ("all", "webui", "desktop")
DESKTOP_STAGE_SCRIPT = "desktop/scripts/stage-runtime.sh"
DESKTOP_TAURI_MANIFEST = "desktop/src-tauri/Cargo.toml"
DESKTOP_TAURI_CONFIG = "desktop/src-tauri/tauri.conf.json"
DESKTOP_RUNTIME_REL = "desktop/runtime"
DESKTOP_MAX_VERSION_LEN = 64
DESKTOP_LINUX_PKG_CONFIG_MODULES = (
    "glib-2.0",
    "gobject-2.0",
    "gio-2.0",
    "atk",
    "cairo",
    "cairo-gobject",
    "pango",
    "gdk-pixbuf-2.0",
    "gdk-3.0",
    "gdk-x11-3.0",
    "gtk+-3.0",
    "libsoup-3.0",
    "javascriptcoregtk-4.1",
    "webkit2gtk-4.1",
    "dbus-1",
    "ayatana-appindicator3-0.1",
)
DESKTOP_APT_INSTALL_HINT = (
    "sudo apt-get update && sudo apt-get install -y "
    "build-essential pkg-config curl wget file libssl-dev libdbus-1-dev "
    "libglib2.0-dev libatk1.0-dev libcairo2-dev libpango1.0-dev "
    "libgdk-pixbuf-2.0-dev libgtk-3-dev libsoup-3.0-dev "
    "libjavascriptcoregtk-4.1-dev libwebkit2gtk-4.1-dev "
    "libayatana-appindicator3-dev librsvg2-dev patchelf libfuse2"
)

APPIMAGE_RUNTIME_ENV = "APPIMAGETOOL_RUNTIME_FILE"
APPIMAGE_RUNTIME_PLUGIN_IMAGES = (
    "tauri/linuxdeploy-plugin-appimage-x86_64/linuxdeploy-plugin-appimage.AppImage",
)
APPIMAGE_RUNTIME_DOWNLOAD_URLS = {
    "x86_64": "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64",
    "aarch64": "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-aarch64",
}
APPIMAGE_RUNTIME_ELF_MACHINES = {
    "x86_64": 62,
    "aarch64": 183,
}
APPIMAGE_RUNTIME_MAX_BYTES = 16 * 1024 * 1024
APPIMAGE_RUNTIME_DOWNLOAD_TIMEOUT_SECONDS = 20

# A conservative subset of the official semver 2.0.0 grammar.  The tag may
# optionally start with a single lowercase v; the normalized release always
# gets exactly one v.
SEMVER_RE = re.compile(
    r"^v?(0|[1-9][0-9]*)\."
    r"(0|[1-9][0-9]*)\."
    r"(0|[1-9][0-9]*)"
    r"(?:-((?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)
HEX_SHA256_RE = re.compile(r"^[0-9A-Fa-f]{64}$")

PLATFORM_FLAVORS = {
    "linux": "musl",
    "linux-musl": "musl",
    "linux-gnu": "gnu",
}
UNSUPPORTED_PLATFORM_NAMES = {
    "windows",
    "win",
    "win32",
    "win64",
    "mingw",
    "macos",
    "mac",
    "osx",
    "darwin",
    "apple-darwin",
}
ARCH_ALIASES = {
    "x86_64": "x86_64",
    "x86-64": "x86_64",
    "amd64": "x86_64",
    "x64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
}


class PackError(RuntimeError):
    """A user-facing packaging failure."""


class WarningSink:
    def __init__(self) -> None:
        self.items: list[str] = []

    def add(self, message: str) -> None:
        self.items.append(message)
        print(f"warning: {message}", file=sys.stderr)


@dataclass(frozen=True)
class GitInfo:
    # Tag fields are absent on the explicit RC path; stable builds always
    # populate both from the reachable release tag.
    tag: str | None
    tag_commit: str | None
    head_commit: str
    dirty: bool
    dirty_status: tuple[str, ...]


@dataclass(frozen=True)
class SourceFile:
    source: Path
    mode: int
    expected_sha256: str | None = None


@dataclass(frozen=True)
class StagedFile:
    sha256: str
    size: int
    mode: int


@dataclass(frozen=True)
class PackageSources:
    files: dict[str, SourceFile]
    cargo_lock_sha256: str


@dataclass(frozen=True)
class CargoMetadata:
    target_directory: Path


@dataclass(frozen=True)
class BuildContext:
    root: Path
    release_dir: Path
    release_dir_name: str
    archive_path: Path
    archive_name: str
    git: GitInfo
    normalized_version: str
    release_version: str
    version_source: str
    plat: str
    flavor: str
    arch: str
    target: str
    host_triple: str
    rustc_version: str
    cross_compile: bool
    debug: bool
    sources: PackageSources
    binary_paths: dict[str, Path]
    ssh_plugin_path: Path | None
    ssh_helper_paths: dict[str, Path]
    warnings: WarningSink


def main(
    argv: Sequence[str] | None = None,
    root: str | os.PathLike[str] | None = None,
) -> int:
    """Run the packager and return a process exit status."""
    parser = _build_parser()
    args = parser.parse_args(argv)

    root_path = _default_root() if root is None else Path(root).expanduser()
    try:
        root_path = root_path.resolve()
    except OSError as exc:
        print(f"error: cannot resolve project root {root_path}: {exc}", file=sys.stderr)
        return 1
    if not root_path.is_dir():
        print(f"error: project root is not a directory: {root_path}", file=sys.stderr)
        return 1

    warnings = WarningSink()
    try:
        _run(
            root_path,
            args.plat,
            args.arch,
            args.debug,
            args.rc_version,
            args.package,
            warnings,
            helper_x86_64=args.helper_x86_64,
            helper_aarch64=args.helper_aarch64,
        )
    except PackError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    except OSError as exc:
        print(f"error: filesystem operation failed: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("error: interrupted; no archive was published", file=sys.stderr)
        return 130
    return 0


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="pack.sh",
        description=(
            "Build progressive_agent Linux release packages: by default both "
            "the WebUI release directory + tar.gz archive and the Desktop "
            "AppImage (+ .sha256). Use --package to build only one artifact. "
            "By default the release version is read only from a reachable Git "
            "tag; --rc-version adds an explicit non-stable RC path. Cargo.toml "
            "version is never used as the release version. Only Linux is "
            "supported; other operating systems will be added later."
        ),
        epilog=(
            "PACK_OUT_DIR selects the output parent directory. A relative "
            "PACK_OUT_DIR is resolved against the process current working "
            "directory (not the project root); when unset, output goes to the "
            "project root. Re-running with the same version and target "
            "replaces only the packaging outputs created by this script "
            "(release directory, archive, AppImage and checksum); a failed "
            "build leaves previous outputs untouched."
        ),
    )
    parser.add_argument(
        "plat",
        nargs="?",
        metavar="PLAT",
        help=(
            "Linux platform selector: linux (default, musl), linux-musl, or "
            "linux-gnu. Windows/macOS are unsupported."
        ),
    )
    parser.add_argument(
        "arch",
        nargs="?",
        metavar="ARCH",
        help=(
            "CPU architecture: x86_64 (also amd64/x64) or aarch64 (also arm64). "
            "Defaults to platform.machine()."
        ),
    )
    parser.add_argument(
        "--debug",
        action="store_true",
        help=(
            "Build debug-profile binaries for local debugging. The release "
            "directory and archive names gain a '-debug' suffix, and "
            "README/MANIFEST mark the package as a local debug build. "
            "Packaging never bundles generated third-party license texts; use "
            "scripts/license_inventory.py in the source repository when those "
            "materials are needed."
        ),
    )
    parser.add_argument(
        "--rc-version",
        metavar="VERSION",
        help=(
            "Explicit non-stable semver prerelease for a clean RC build with "
            "no tag lookup (for example 0.2.0-rc.1). This bypasses the "
            "reachable-tag version source and records version_source=explicit_rc; "
            "Cargo.toml is never used. Stable releases must omit this option."
        ),
    )
    parser.add_argument(
        "--package",
        choices=PACKAGE_MODES,
        default="all",
        help=(
            "Linux package selection: all (default, builds both the WebUI "
            "tar.gz archive and the Desktop AppImage), webui (only the WebUI "
            "release directory and tar.gz archive), or desktop (only the "
            "Desktop AppImage and its .sha256 file)."
        ),
    )
    parser.add_argument(
        "--helper-x86_64",
        "--helper-x86-64",
        dest="helper_x86_64",
        metavar="PATH",
        default=None,
        help=(
            "Optional prebuilt Linux x86_64 static musl pa-helper binary to "
            "bundle instead of building from source."
        ),
    )
    parser.add_argument(
        "--helper-aarch64",
        dest="helper_aarch64",
        metavar="PATH",
        default=None,
        help=(
            "Optional prebuilt Linux aarch64 static musl pa-helper binary to "
            "bundle instead of building from source."
        ),
    )
    return parser


def _default_root() -> Path:
    return Path(__file__).resolve().parent.parent


def _run_capture(
    command: Sequence[str], cwd: Path, description: str
) -> str:
    try:
        completed = subprocess.run(
            list(command),
            cwd=str(cwd),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            check=False,
        )
    except FileNotFoundError as exc:
        raise PackError(
            f"{description}: executable not found: {command[0]}"
        ) from exc
    except OSError as exc:
        raise PackError(
            f"{description}: cannot run {command[0]}: {exc}"
        ) from exc
    if completed.returncode != 0:
        stderr = (completed.stderr or "").strip()
        stdout = (completed.stdout or "").strip()
        detail = stderr or stdout or "command produced no diagnostics"
        raise PackError(
            f"{description} failed with exit code {completed.returncode}: {detail}"
        )
    return completed.stdout
def _run(
    root: Path,
    plat_arg: str | None,
    arch_arg: str | None,
    debug: bool,
    rc_version: str | None,
    package: str,
    warnings: WarningSink,
    *,
    helper_x86_64: str | None = None,
    helper_aarch64: str | None = None,
) -> None:
    if package not in PACKAGE_MODES:
        raise PackError(
            f"unsupported package selection {package!r}; expected one of: "
            + ", ".join(PACKAGE_MODES)
        )
    include_webui = package in ("all", "webui")
    include_desktop = package in ("all", "desktop")

    if rc_version is None:
        # Stable path: unchanged tag-only version source and dirty warnings.
        git = _collect_git_info(root, warnings)
        normalized_version, release_version = _normalize_tag(git.tag)
        version_source = "git_tag"
    else:
        # Explicit RC path: the caller supplies the version; only a clean
        # exact HEAD is accepted and no tag lookup occurs. Cargo metadata is
        # never consulted.
        normalized_version, release_version = normalize_rc_version(rc_version)
        git = _collect_explicit_rc_git_info(root)
        version_source = "explicit_rc"
    plat, flavor = _resolve_platform(plat_arg)
    arch = _resolve_arch(arch_arg)
    target = f"{arch}-unknown-linux-{flavor}"
    release_dir_name = (
        f"release-{release_version}-{PRODUCT}" + ("-debug" if debug else "")
    )
    archive_name = f"{release_dir_name}-{target}.tar.gz"
    appimage_name = f"{release_dir_name}-desktop-{arch}.AppImage"
    appimage_sha256_name = f"{appimage_name}.sha256"

    out_dir = _resolve_out_dir(root)
    release_dir = out_dir / release_dir_name
    archive_path = out_dir / archive_name
    appimage_path = out_dir / appimage_name
    appimage_sha256_path = out_dir / appimage_sha256_name

    expected_outputs: list[tuple[Path, bool]] = []
    if include_webui:
        expected_outputs.extend(((release_dir, True), (archive_path, False)))
    if include_desktop:
        expected_outputs.extend(
            ((appimage_path, False), (appimage_sha256_path, False))
        )
    _preflight_output(out_dir, expected_outputs)

    sources = _collect_package_sources(root, warnings) if include_webui else None
    rustc_version, host_triple = _rustc_toolchain(root)
    cargo_meta = _cargo_metadata(root)
    ssh_expected = _ssh_plugin_expected(root)
    helper_overrides, helper_rust_lld = _preflight_ssh_helpers(
        root,
        target=target,
        flavor=flavor,
        ssh_expected=ssh_expected,
        helper_x86_64=helper_x86_64,
        helper_aarch64=helper_aarch64,
    )
    desktop_target_dir: Path | None = None
    desktop_target: str | None = None
    if include_desktop:
        desktop_target = _resolve_desktop_target(arch)
        desktop_target_dir = _preflight_desktop(
            root, normalized_version, desktop_target, host_triple
        )

    cross_compile = bool(host_triple) and host_triple != target
    if cross_compile:
        print(
            "note: target "
            f"{target} differs from the rustc host {host_triple}. Cross-target "
            "support is only a mapping here: preinstall the Rust target and a "
            "suitable C linker. This script never installs them.",
            file=sys.stderr,
        )
    host_arch_raw = (
        host_triple.split("-", 1)[0] if host_triple else host_platform.machine()
    )
    host_arch = ARCH_ALIASES.get(
        host_arch_raw.strip().lower(), host_arch_raw.strip().lower()
    )
    if include_desktop and desktop_target is not None and arch != host_arch:
        print(
            "note: desktop shell target "
            f"{desktop_target} differs from the rustc host {host_triple}. "
            "Preinstall the Rust target, C linker, and GTK/WebKitGTK sysroot "
            "for that architecture. This script never installs them.",
            file=sys.stderr,
        )

    _build(root, target, cross_compile, debug, build_version=normalized_version)
    _recheck_explicit_rc_head(root, rc_version, git.head_commit, "during build")
    binary_paths = _locate_binaries(cargo_meta.target_directory, target, debug)
    ssh_plugin_path, ssh_helper_paths = _resolve_and_build_ssh_assets(
        root,
        cargo_meta.target_directory,
        target=target,
        flavor=flavor,
        debug=debug,
        build_version=normalized_version,
        ssh_expected=ssh_expected,
        helper_overrides=helper_overrides,
        rust_lld=helper_rust_lld,
    )
    if ssh_expected:
        _recheck_explicit_rc_head(
            root, rc_version, git.head_commit, "during SSH helper build"
        )

    built_appimage: Path | None = None
    if include_desktop:
        assert desktop_target_dir is not None
        _stage_desktop_runtime(
            root,
            binary_paths,
            arch,
            normalized_version,
            ssh_plugin_path=ssh_plugin_path,
            ssh_helper_paths=ssh_helper_paths,
        )
        _recheck_explicit_rc_head(
            root, rc_version, git.head_commit, "during desktop runtime staging"
        )
        built_appimage = _build_desktop_appimage(
            root,
            desktop_target_dir,
            desktop_target,
            arch,
            normalized_version,
            debug,
        )
        _recheck_explicit_rc_head(
            root, rc_version, git.head_commit, "during desktop AppImage build"
        )

    _ensure_out_dir(out_dir)
    _preflight_output(out_dir, expected_outputs)

    temp_paths: list[Path] = []
    replacements: list[tuple[Path, Path, bool]] = []
    archive_sha256: str | None = None
    appimage_sha256: str | None = None
    try:
        if include_webui:
            assert sources is not None
            try:
                staged_release_dir = Path(
                    tempfile.mkdtemp(
                        prefix=f".{release_dir_name}.pack-",
                        dir=str(out_dir),
                    )
                )
            except OSError as exc:
                raise PackError(
                    f"cannot create temporary release directory in {out_dir}: {exc}"
                ) from exc
            temp_paths.append(staged_release_dir)

            ctx = BuildContext(
                root=root,
                release_dir=staged_release_dir,
                release_dir_name=release_dir_name,
                archive_path=archive_path,
                archive_name=archive_name,
                git=git,
                normalized_version=normalized_version,
                release_version=release_version,
                version_source=version_source,
                plat=plat,
                flavor=flavor,
                arch=arch,
                target=target,
                host_triple=host_triple,
                rustc_version=rustc_version,
                cross_compile=cross_compile,
                debug=debug,
                sources=sources,
                binary_paths=binary_paths,
                ssh_plugin_path=ssh_plugin_path,
                ssh_helper_paths=ssh_helper_paths,
                warnings=warnings,
            )

            try:
                staged = _stage_package(ctx)
                _recheck_explicit_rc_head(
                    root,
                    rc_version,
                    git.head_commit,
                    "during staging",
                    ignore_paths=temp_paths,
                )
                _normalize_directory_modes(staged_release_dir)
                _verify_release_tree(staged_release_dir, staged)
                _fsync_release_tree(staged_release_dir)
                temp_archive, archive_sha256 = _create_archive(ctx, staged)
            except PackError:
                raise
            except OSError as exc:
                raise PackError(
                    f"filesystem error while packaging: {exc}"
                ) from exc
            temp_paths.append(temp_archive)
            replacements.extend(
                (
                    (staged_release_dir, release_dir, True),
                    (temp_archive, archive_path, False),
                )
            )

        if include_desktop:
            assert built_appimage is not None
            tmp_appimage, tmp_sha_path, appimage_sha256 = (
                _stage_desktop_appimage(
                    built_appimage,
                    appimage_path,
                    appimage_sha256_path,
                    warnings,
                )
            )
            temp_paths.extend((tmp_appimage, tmp_sha_path))
            replacements.extend(
                (
                    (tmp_appimage, appimage_path, False),
                    (tmp_sha_path, appimage_sha256_path, False),
                )
            )

        _publish_outputs(replacements, warnings)
        try:
            _fsync_dir(out_dir)
        except (OSError, PackError) as exc:
            warnings.add(
                f"release outputs were published but {out_dir} could not be "
                f"fsynced: {exc}"
            )
    finally:
        for temp_path in temp_paths:
            try:
                if not os.path.lexists(temp_path):
                    continue
                if temp_path.is_dir() and not temp_path.is_symlink():
                    shutil.rmtree(temp_path)
                else:
                    os.unlink(temp_path)
            except OSError as exc:
                warnings.add(
                    f"could not remove temporary path {temp_path}: {exc}"
                )

    if include_webui:
        print(f"release directory: {release_dir}")
        print(f"archive: {archive_path}")
        print(f"archive sha256: {archive_sha256}")
        print(f"manifest: {release_dir / 'MANIFEST.json'}")
    if include_desktop:
        print(f"desktop appimage: {appimage_path}")
        print(f"desktop appimage sha256: {appimage_sha256}")
        print(f"desktop appimage checksum: {appimage_sha256_path}")


def _collect_git_info(root: Path, warnings: WarningSink) -> GitInfo:
    try:
        _run_capture(
            ["git", "-C", str(root), "rev-parse", "--show-toplevel"],
            root,
            "Git repository check",
        )
    except PackError as exc:
        raise PackError(f"cannot inspect the Git repository at {root}: {exc}") from exc

    try:
        tag = _run_capture(
            ["git", "-C", str(root), "describe", "--tags", "--abbrev=0"],
            root,
            "git describe --tags --abbrev=0",
        ).strip()
    except PackError as exc:
        raise PackError(
            "cannot determine the release version: git describe --tags "
            "--abbrev=0 found no reachable tag. Create a reachable Git tag "
            "named vX.Y.Z or X.Y.Z (semver prerelease/build suffixes are "
            "allowed). This script never falls back to the Cargo.toml version "
            "and never creates tags. "
            f"Details: {exc}"
        ) from exc

    if not tag:
        raise PackError(
            "cannot determine the release version: git describe returned an "
            "empty tag name. The release version must come from a reachable "
            "semver Git tag; Cargo.toml is not used as a fallback."
        )

    try:
        tag_commit = _run_capture(
            [
                "git",
                "-C",
                str(root),
                "rev-parse",
                "--verify",
                f"refs/tags/{tag}^{{commit}}",
            ],
            root,
            f"resolve Git tag {tag}",
        ).strip()
        head_commit = _run_capture(
            ["git", "-C", str(root), "rev-parse", "HEAD"],
            root,
            "resolve Git HEAD",
        ).strip()
        status_text = _run_capture(
            [
                "git",
                "-C",
                str(root),
                "status",
                "--porcelain=v1",
                "--untracked-files=normal",
            ],
            root,
            "read Git working-tree status",
        )
    except PackError as exc:
        raise PackError(f"cannot record Git source metadata: {exc}") from exc

    if not tag_commit or not head_commit:
        raise PackError("Git returned an empty tag commit or HEAD commit")

    dirty_status = tuple(line for line in status_text.splitlines() if line.strip())
    dirty = bool(dirty_status)
    if dirty:
        warnings.add(
            "Git working tree is dirty "
            f"({len(dirty_status)} status entr"
            f"{'y' if len(dirty_status) == 1 else 'ies'}); the package is built "
            "from the current working tree, not from an exact tag snapshot."
        )
    if tag_commit != head_commit:
        warnings.add(
            f"HEAD {head_commit} is not the commit pointed to by tag {tag} "
            f"({tag_commit}); the package is built from HEAD, not from the "
            "tagged source tree."
        )
    return GitInfo(
        tag=tag,
        tag_commit=tag_commit,
        head_commit=head_commit,
        dirty=dirty,
        dirty_status=dirty_status,
    )


def _collect_explicit_rc_git_info(
    root: Path, ignore_paths: Sequence[Path] = ()
) -> GitInfo:
    """Record exact HEAD for the explicit RC path and require a clean tree.

    There is deliberately no tag lookup here: an RC must not reuse a reachable
    stable tag, and this script never creates, moves or deletes a Git tag.
    ``ignore_paths`` excludes this packager's own temporary staging paths,
    which may live inside the worktree while an RC package is being staged.
    """
    try:
        _run_capture(
            ["git", "-C", str(root), "rev-parse", "--show-toplevel"],
            root,
            "Git repository check",
        )
    except PackError as exc:
        raise PackError(f"cannot inspect the Git repository at {root}: {exc}") from exc

    try:
        head_commit = _run_capture(
            ["git", "-C", str(root), "rev-parse", "HEAD"],
            root,
            "resolve Git HEAD for explicit RC",
        ).strip()
    except PackError as exc:
        raise PackError(
            "cannot determine the exact HEAD commit for explicit RC: "
            f"{exc}"
        ) from exc
    if not head_commit:
        raise PackError(
            "cannot determine the exact HEAD commit for explicit RC: Git "
            "returned an empty HEAD commit"
        )

    try:
        status_text = _run_capture(
            [
                "git",
                "-C",
                str(root),
                "status",
                "--porcelain=v1",
                "--untracked-files=normal",
            ],
            root,
            "read Git working-tree status for explicit RC",
        )
    except PackError as exc:
        raise PackError(
            f"cannot read Git working-tree status for explicit RC: {exc}"
        ) from exc

    ignored_rel: set[str] = set()
    try:
        root_resolved = root.resolve()
    except OSError:
        root_resolved = root
    for path in ignore_paths:
        try:
            path_resolved = path.resolve()
            rel = path_resolved.relative_to(root_resolved).as_posix()
        except (OSError, ValueError):
            continue
        if rel:
            ignored_rel.add(rel.rstrip("/"))

    dirty_status_list: list[str] = []
    for line in status_text.splitlines():
        if not line.strip():
            continue
        if line.startswith("?? ") and ignored_rel:
            status_path = line[3:].strip().rstrip("/")
            if any(
                status_path == ignored
                or status_path.startswith(ignored + "/")
                for ignored in ignored_rel
            ):
                continue
        dirty_status_list.append(line)
    dirty_status = tuple(dirty_status_list)
    if dirty_status:
        raise PackError(
            "explicit RC version requires a clean Git worktree; found "
            f"{len(dirty_status)} status entr"
            f"{'y' if len(dirty_status) == 1 else 'ies'}. The package was not "
            "built. Commit or stash local changes and remove untracked files "
            "before retrying."
        )
    return GitInfo(
        tag=None,
        tag_commit=None,
        head_commit=head_commit,
        dirty=False,
        dirty_status=(),
    )


def _recheck_explicit_rc_head(
    root: Path,
    rc_version: str | None,
    expected_head: str,
    stage: str,
    *,
    ignore_paths: Sequence[Path] = (),
) -> None:
    """Fail before archive publication if the exact clean source changed."""
    if rc_version is None:
        return
    current = _collect_explicit_rc_git_info(root, ignore_paths)
    if current.head_commit != expected_head:
        raise PackError(
            f"Git HEAD changed {stage} from {expected_head} to "
            f"{current.head_commit}; the explicit RC archive was not published"
        )


def normalize_rc_version(version: str) -> tuple[str, str]:
    """Validate an explicit non-stable semver RC without consulting Cargo.toml."""
    if version.startswith(("v", "V")):
        raise PackError(
            f"explicit RC version {version!r} must be semver without a leading "
            "v; pass 0.2.0-rc.1 (the output is normalized with a v). "
            "Cargo.toml is never used as the release version."
        )
    match = SEMVER_RE.fullmatch(version)
    if match is None:
        raise PackError(
            f"explicit RC version {version!r} is not valid semver. Expected "
            "X.Y.Z-prerelease (for example 0.2.0-rc.1); Cargo.toml is never "
            "used as the release version."
        )
    if match.group(4) is None:
        raise PackError(
            f"explicit RC version {version!r} is stable. --rc-version requires "
            "a non-stable semver prerelease (for example 0.2.0-rc.1); stable "
            "releases must use the reachable-tag path without --rc-version."
        )
    return version, f"v{version}"


def _normalize_tag(tag: str) -> tuple[str, str]:
    match = SEMVER_RE.fullmatch(tag)
    if match is None:
        raise PackError(
            f"release tag {tag!r} is not valid semver. Expected vX.Y.Z or "
            "X.Y.Z with optional -prerelease and +build suffixes. The tag is "
            "used exactly as found by git describe; it is not repaired."
        )
    core = f"{match.group(1)}.{match.group(2)}.{match.group(3)}"
    prerelease = match.group(4)
    build = match.group(5)
    normalized = core
    if prerelease is not None:
        normalized += f"-{prerelease}"
    if build is not None:
        normalized += f"+{build}"
    return normalized, f"v{normalized}"


def _default_plat() -> str:
    if sys.platform.startswith("linux"):
        return "linux"
    if sys.platform == "darwin":
        return "macos"
    if os.name == "nt":
        return "windows"
    return sys.platform or "linux"


def _resolve_platform(raw: str | None) -> tuple[str, str]:
    value = _default_plat() if raw is None else raw
    key = value.strip().lower().replace("_", "-")
    flavor = PLATFORM_FLAVORS.get(key)
    if flavor is not None:
        return key, flavor

    if key in UNSUPPORTED_PLATFORM_NAMES:
        raise PackError(
            f"unsupported platform {value!r}: this release packager is "
            "Linux-only. Windows and macOS are not supported and are not "
            "advertised as runnable targets."
        )
    raise PackError(
        f"unsupported platform {value!r}. Supported PLAT values are: linux "
        "(default, musl), linux-musl, linux-gnu. Windows and macOS are not "
        "supported."
    )


def _resolve_arch(raw: str | None) -> str:
    value = host_platform.machine() if raw is None else raw
    normalized = value.strip().lower()
    arch = ARCH_ALIASES.get(normalized)
    if arch is None:
        raise PackError(
            f"unsupported architecture {value!r}. Supported architectures are "
            "x86_64 (also amd64/x64) and aarch64 (also arm64)."
        )
    return arch


def _resolve_out_dir(root: Path) -> Path:
    raw = os.environ.get("PACK_OUT_DIR")
    if raw is None:
        return root.resolve()
    if raw == "":
        raise PackError(
            "PACK_OUT_DIR is set but empty. Unset it to use the project root "
            "or provide a path to an output parent directory."
        )
    candidate = Path(raw).expanduser()
    if not candidate.is_absolute():
        candidate = Path.cwd() / candidate
    try:
        return candidate.resolve()
    except OSError as exc:
        raise PackError(f"cannot resolve PACK_OUT_DIR {raw!r}: {exc}") from exc


def _validate_existing_output(path: Path, is_dir: bool) -> bool:
    """Verify an existing output path is safe to replace. Returns True if it exists."""
    if not os.path.lexists(path):
        return False
    try:
        existing_stat = os.lstat(path)
    except OSError as exc:
        raise PackError(
            f"cannot inspect existing release output {path}: {exc}"
        ) from exc
    if stat.S_ISLNK(existing_stat.st_mode):
        raise PackError(
            f"refusing to replace a symlink at release output path: {path}"
        )
    if is_dir:
        if not stat.S_ISDIR(existing_stat.st_mode):
            raise PackError(
                "refusing to replace release directory path that is not a "
                f"directory: {path}"
            )
        manifest = path / "MANIFEST.json"
        try:
            manifest_stat = os.lstat(manifest)
        except FileNotFoundError:
            manifest_stat = None
        except OSError as exc:
            raise PackError(
                f"cannot inspect previous package manifest {manifest}: {exc}"
            ) from exc
        if manifest_stat is None or not stat.S_ISREG(manifest_stat.st_mode):
            raise PackError(
                f"refusing to replace non-package directory {path}: "
                "MANIFEST.json is missing. Move or remove that directory yourself."
            )
    elif not stat.S_ISREG(existing_stat.st_mode):
        raise PackError(
            "refusing to replace release output path that is not a regular "
            f"file: {path}"
        )
    return True


def _preflight_output(
    out_dir: Path, expected_outputs: Sequence[tuple[Path, bool]]
) -> None:
    if os.path.lexists(out_dir) and not out_dir.is_dir():
        raise PackError(
            f"output parent is not a directory (including a dangling symlink): "
            f"{out_dir}; nothing was deleted"
        )
    for path, is_dir in expected_outputs:
        _validate_existing_output(path, is_dir)


def _ensure_out_dir(out_dir: Path) -> None:
    if os.path.lexists(out_dir):
        if not out_dir.is_dir():
            raise PackError(
                f"output parent is not a directory (including a dangling "
                f"symlink): {out_dir}"
            )
        return
    try:
        out_dir.mkdir(mode=0o755, parents=True, exist_ok=False)
    except FileExistsError:
        if not out_dir.is_dir():
            raise PackError(
                f"output parent appeared but is not a directory: {out_dir}"
            )
        return
    except OSError as exc:
        raise PackError(f"cannot create output parent {out_dir}: {exc}") from exc
    try:
        os.chmod(out_dir, 0o755)
    except OSError as exc:
        raise PackError(f"cannot set permissions on {out_dir}: {exc}") from exc




def _collect_package_sources(
    root: Path, warnings: WarningSink
) -> PackageSources:
    files: dict[str, SourceFile] = {}
    for rel in REQUIRED_PACKAGE_FILES:
        source = _regular_source(root, rel, root, f"required package file {rel}")
        _record_source(files, rel, source, _sha256_file(source))
    cargo_lock_sha256 = files["Cargo.lock"].expected_sha256
    if cargo_lock_sha256 is None:
        raise PackError("internal error: Cargo.lock digest was not recorded")
    for plugin in ("deepseek", "openai-oauth", "coding-plans", "browser"):
        rel = f"plugins/{plugin}/plugin.json"
        manifest = _regular_source(root, rel, root, f"{plugin} preset plugin manifest")
        _record_source(files, rel, manifest, _sha256_file(manifest))
    if _ssh_plugin_expected(root):
        ssh_manifest = _regular_source(
            root,
            SSH_PLUGIN_MANIFEST,
            root,
            "SSH preset plugin manifest",
        )
        _record_source(
            files,
            SSH_PLUGIN_MANIFEST,
            ssh_manifest,
            _sha256_file(ssh_manifest),
        )
    return PackageSources(files=files, cargo_lock_sha256=cargo_lock_sha256)

def _record_source(
    files: dict[str, SourceFile],
    rel: str,
    source: Path,
    expected_sha256: str,
    mode: int = 0o644,
) -> None:
    rel_path = _validate_rel(rel, "package source path")
    canonical_rel = rel_path.as_posix()
    expected = expected_sha256.lower()
    existing = files.get(canonical_rel)
    if existing is not None:
        if existing.expected_sha256 is not None and existing.expected_sha256 != expected:
            raise PackError(
                f"conflicting SHA-256 records for package file {canonical_rel}: "
                f"{existing.expected_sha256} and {expected}"
            )
        return
    files[canonical_rel] = SourceFile(
        source=source, mode=mode, expected_sha256=expected
    )


def _rustc_toolchain(root: Path) -> tuple[str, str]:
    output = _run_capture(["rustc", "-vV"], root, "rustc -vV")
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    if not lines:
        raise PackError("rustc -vV produced no output; cannot record the Rust toolchain")
    version = lines[0]
    host = ""
    for line in lines[1:]:
        if line.startswith("host:"):
            host = line.split(":", 1)[1].strip()
            break
    return version, host


def _cargo_metadata(root: Path) -> CargoMetadata:
    output = _run_capture(
        [
            "cargo",
            "metadata",
            "--locked",
            "--no-deps",
            "--format-version",
            "1",
        ],
        root,
        "cargo metadata",
    )
    try:
        metadata = json.loads(output)
    except json.JSONDecodeError as exc:
        raise PackError(f"cargo metadata returned invalid JSON: {exc}") from exc
    if not isinstance(metadata, dict):
        raise PackError("cargo metadata did not return a JSON object")

    packages = metadata.get("packages")
    if not isinstance(packages, list):
        raise PackError("cargo metadata did not contain a packages array")
    root_manifest = (root / "Cargo.toml").resolve()
    root_packages = []
    for package in packages:
        if not isinstance(package, dict):
            continue
        manifest_raw = package.get("manifest_path")
        if not isinstance(manifest_raw, str):
            continue
        manifest_path = Path(manifest_raw)
        if not manifest_path.is_absolute():
            manifest_path = root / manifest_path
        try:
            manifest_path = manifest_path.resolve()
        except OSError:
            continue
        if manifest_path == root_manifest:
            root_packages.append(package)
    if len(root_packages) != 1:
        raise PackError(
            f"cargo metadata must report exactly one root package for "
            f"{root_manifest}; found {len(root_packages)}. This packager does "
            "not guess a workspace member."
        )
    package = root_packages[0]
    name = package.get("name")
    if name != PRODUCT:
        raise PackError(
            f"root Cargo package name is {name!r}; expected {PRODUCT!r}"
        )

    members = set(metadata.get("workspace_members", []))
    for binary, (manifest, _) in BIN_PACKAGES.items():
        owners = [p for p in packages if isinstance(p, dict)
                  and p.get("id") in members
                  and isinstance(p.get("manifest_path"), str)
                  and Path(p["manifest_path"]).resolve() == (root / manifest).resolve()]
        if len(owners) != 1 or not any(
            isinstance(t, dict) and t.get("name") == binary and "bin" in t.get("kind", [])
            for t in owners[0].get("targets", [])
        ):
            raise PackError(f"workspace must declare {binary} in {manifest}")

    target_raw = metadata.get("target_directory")
    if not isinstance(target_raw, str) or not target_raw:
        raise PackError("cargo metadata did not report target_directory")
    target_directory = Path(target_raw)
    if not target_directory.is_absolute():
        target_directory = root / target_directory
    try:
        target_directory = target_directory.resolve()
    except OSError as exc:
        raise PackError(
            f"cannot resolve cargo target_directory {target_directory}: {exc}"
        ) from exc
    return CargoMetadata(target_directory=target_directory)


def _build(
    root: Path,
    target: str,
    cross_compile: bool,
    debug: bool,
    build_version: str | None = None,
) -> None:
    command = ["cargo", "build", "--locked", "--target", target, "--workspace", "--bins"]
    if not debug:
        command.append("--release")
    env = os.environ.copy()
    if build_version:
        env["PA_BUILD_VERSION"] = build_version
    print("building:", " ".join(command), file=sys.stderr)
    try:
        completed = subprocess.run(command, cwd=str(root), env=env, check=False)
    except FileNotFoundError as exc:
        raise PackError(
            "cargo was not found on PATH; cannot build the binaries"
        ) from exc
    except OSError as exc:
        raise PackError(f"cannot start cargo build: {exc}") from exc
    if completed.returncode != 0:
        hint = ""
        if cross_compile:
            hint = (
                " Cross-compilation is only mapped by this script: the target "
                "Rust standard library and a suitable C linker must be "
                "installed by the operator beforehand; this script never "
                "installs them."
            )
        raise PackError(
            f"cargo build failed with exit code {completed.returncode}; no "
            f"release directory or archive was created.{hint}"
        )

def _locate_binaries(
    target_directory: Path, target: str, debug: bool
) -> dict[str, Path]:
    profile = "debug" if debug else "release"
    binary_dir = target_directory / target / profile
    paths: dict[str, Path] = {}
    for name in EXPECTED_BINS:
        path = binary_dir / name
        try:
            path_stat = os.lstat(path)
        except FileNotFoundError as exc:
            raise PackError(
                f"cargo build succeeded but the expected binary is missing: "
                f"{path}. Refusing to create a partial package."
            ) from exc
        except OSError as exc:
            raise PackError(f"cannot inspect built binary {path}: {exc}") from exc
        if stat.S_ISLNK(path_stat.st_mode) or not stat.S_ISREG(path_stat.st_mode):
            raise PackError(
                f"expected built binary is not an ordinary file: {path}"
            )
        if path_stat.st_size <= 0:
            raise PackError(f"expected built binary is empty: {path}")
        paths[name] = path
    return paths


def _ssh_plugin_expected(root: Path) -> bool:
    return (root / SSH_PLUGIN_MANIFEST).is_file()


def _validate_regular_binary(path: Path, label: str) -> Path:
    try:
        path_stat = os.lstat(path)
    except FileNotFoundError as exc:
        raise PackError(f"{label} is missing: {path}") from exc
    except OSError as exc:
        raise PackError(f"cannot inspect {label} {path}: {exc}") from exc
    if stat.S_ISLNK(path_stat.st_mode) or not stat.S_ISREG(path_stat.st_mode):
        raise PackError(f"{label} is not an ordinary file: {path}")
    if path_stat.st_size <= 0:
        raise PackError(f"{label} is empty: {path}")
    return path


def _rustc_sysroot(root: Path) -> Path | None:
    try:
        output = _run_capture(
            ["rustc", "--print", "sysroot"], root, "rustc --print sysroot"
        )
    except PackError:
        return None
    cleaned = output.strip()
    return Path(cleaned) if cleaned else None


def _find_rust_lld(sysroot: Path | None) -> Path | None:
    if sysroot is None:
        return None
    rustlib = sysroot / "lib" / "rustlib"
    if not rustlib.is_dir():
        return None
    for candidate in sorted(rustlib.glob("*/bin/rust-lld")):
        if candidate.is_file():
            return candidate
    return None


def _installed_rustup_targets(root: Path) -> set[str] | None:
    try:
        output = _run_capture(
            ["rustup", "target", "list", "--installed"],
            root,
            "rustup target list --installed",
        )
    except PackError:
        return None
    return {line.strip() for line in output.splitlines() if line.strip()}


def _target_stdlib_installed(
    sysroot: Path | None,
    rustup_targets: set[str] | None,
    rust_target: str,
) -> bool:
    if sysroot is not None:
        lib_dir = sysroot / "lib" / "rustlib" / rust_target / "lib"
        if lib_dir.is_dir():
            try:
                if any(lib_dir.iterdir()):
                    return True
            except OSError:
                pass
    if rustup_targets is not None:
        return rust_target in rustup_targets
    return False


def _preflight_ssh_helpers(
    root: Path,
    *,
    target: str,
    flavor: str,
    ssh_expected: bool,
    helper_x86_64: str | None,
    helper_aarch64: str | None,
) -> tuple[dict[str, Path], Path | None]:
    overrides: dict[str, Path] = {}
    for helper_arch, flag, raw in (
        ("x86_64", "--helper-x86_64", helper_x86_64),
        ("aarch64", "--helper-aarch64", helper_aarch64),
    ):
        if raw:
            overrides[helper_arch] = _validate_regular_binary(
                Path(os.path.abspath(Path(raw).expanduser())), f"{flag} pa-helper"
            )
    if not ssh_expected:
        return overrides, None

    cross_targets: list[str] = []
    for helper_arch, helper_target in HELPER_LINUX_TARGETS:
        if helper_arch in overrides:
            continue
        if flavor == "musl" and helper_target == target:
            continue
        cross_targets.append(helper_target)

    if not cross_targets:
        return overrides, None

    sysroot = _rustc_sysroot(root)
    rustup_targets: set[str] | None = None
    missing_targets: list[str] = []
    for helper_target in cross_targets:
        if _target_stdlib_installed(sysroot, None, helper_target):
            continue
        if rustup_targets is None:
            rustup_targets = _installed_rustup_targets(root)
        if not _target_stdlib_installed(None, rustup_targets, helper_target):
            missing_targets.append(helper_target)
    if missing_targets:
        joined = " ".join(missing_targets)
        raise PackError(
            "missing Rust target(s) required to bundle complete Linux musl "
            f"pa-helper assets (x86_64 + aarch64): {', '.join(missing_targets)}. "
            "Run in the repository root:\n"
            f"  rustup target add {joined}\n"
            "or pass --helper-x86_64 PATH / --helper-aarch64 PATH."
        )

    rust_lld = _find_rust_lld(sysroot)
    if rust_lld is None:
        raise PackError(
            "rustc bundled `rust-lld` was not found in the active sysroot; "
            "cannot cross-compile Linux musl pa-helper assets. "
            "Install a standard Rust toolchain or pass --helper-x86_64 PATH / --helper-aarch64 PATH."
        )
    return overrides, rust_lld


def _build_linux_helper(
    root: Path,
    rust_target: str,
    debug: bool,
    build_version: str | None,
    rust_lld: Path,
) -> None:
    command = [
        "cargo",
        "build",
        "--locked",
        "--target",
        rust_target,
        "-p",
        "pa-remote-helper",
        "--bin",
        "pa-helper",
    ]
    if not debug:
        command.append("--release")
    env_triple = rust_target.upper().replace("-", "_")
    env = os.environ.copy()
    env.pop("CARGO_BUILD_TARGET", None)
    env.pop("RUSTFLAGS", None)
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    if build_version:
        env["PA_BUILD_VERSION"] = build_version
    env[f"CARGO_TARGET_{env_triple}_LINKER"] = str(rust_lld)
    env[f"CARGO_TARGET_{env_triple}_RUSTFLAGS"] = (
        "-C linker-flavor=ld.lld -C target-feature=+crt-static"
    )
    print(f"building Linux pa-helper ({rust_target}):", " ".join(command), file=sys.stderr)
    try:
        completed = subprocess.run(command, cwd=str(root), env=env, check=False)
    except FileNotFoundError as exc:
        raise PackError(
            "cargo was not found on PATH; cannot build Linux pa-helper"
        ) from exc
    except OSError as exc:
        raise PackError(f"cannot start cargo build for pa-helper: {exc}") from exc
    if completed.returncode != 0:
        raise PackError(
            f"cargo build Linux pa-helper ({rust_target}) failed with exit code "
            f"{completed.returncode}; no release output was published."
        )


def _resolve_and_build_ssh_assets(
    root: Path,
    target_directory: Path,
    *,
    target: str,
    flavor: str,
    debug: bool,
    build_version: str | None,
    ssh_expected: bool,
    helper_overrides: dict[str, Path],
    rust_lld: Path | None,
) -> tuple[Path | None, dict[str, Path]]:
    if not ssh_expected:
        return None, {}

    profile = "debug" if debug else "release"
    ssh_plugin_path = _validate_regular_binary(
        target_directory / target / profile / "pa-workspace-ssh",
        "built SSH plugin binary",
    )
    helper_paths: dict[str, Path] = {}
    for helper_arch, helper_target in HELPER_LINUX_TARGETS:
        override = helper_overrides.get(helper_arch)
        if override is not None:
            helper_paths[helper_arch] = _validate_regular_binary(
                override, f"Linux {helper_arch} pa-helper override"
            )
            continue
        if not (flavor == "musl" and helper_target == target):
            assert rust_lld is not None
            _build_linux_helper(root, helper_target, debug, build_version, rust_lld)
        helper_paths[helper_arch] = _validate_regular_binary(
            target_directory / helper_target / profile / "pa-helper",
            f"built Linux {helper_arch} static musl pa-helper binary",
        )
    return ssh_plugin_path, helper_paths

def _resolve_desktop_target(arch: str) -> str:
    return f"{arch}-unknown-linux-gnu"


def _preflight_desktop_linux_libs(
    root: Path, desktop_target: str, host_triple: str
) -> None:
    host_arch_raw = (
        host_triple.split("-", 1)[0] if host_triple else host_platform.machine()
    )
    host_arch = ARCH_ALIASES.get(
        host_arch_raw.strip().lower(), host_arch_raw.strip().lower()
    )
    target_arch = desktop_target.split("-", 1)[0]
    if target_arch != host_arch:
        return
    pkg_config = os.environ.get("PKG_CONFIG") or "pkg-config"
    try:
        probe = subprocess.run(
            [pkg_config, "--version"],
            cwd=str(root),
            capture_output=True,
            text=True,
            check=False,
        )
    except FileNotFoundError as exc:
        raise PackError(
            "desktop AppImage packaging requires `pkg-config` and Linux GTK3/WebKitGTK 4.1 "
            f"development libraries. Install them on Debian/Ubuntu with:\n  {DESKTOP_APT_INSTALL_HINT}\n"
            "See desktop/README.md, or pass `--package webui` to build only the WebUI tar.gz archive."
        ) from exc
    except OSError as exc:
        raise PackError(f"cannot run `{pkg_config} --version`: {exc}") from exc
    if probe.returncode != 0:
        raise PackError(
            f"`{pkg_config} --version` failed with exit code {probe.returncode}; "
            "cannot verify Linux GTK3/WebKitGTK development libraries."
        )

    missing: list[str] = []
    for mod in DESKTOP_LINUX_PKG_CONFIG_MODULES:
        res = subprocess.run(
            [pkg_config, "--exists", mod],
            cwd=str(root),
            capture_output=True,
            text=True,
            check=False,
        )
        if res.returncode != 0:
            missing.append(mod)
    if missing:
        raise PackError(
            "missing required Linux GTK3/WebKitGTK/DBus pkg-config libraries for desktop AppImage: "
            + ", ".join(missing)
            + "\nInstall all required packages on Debian/Ubuntu in one step:\n"
            + f"  {DESKTOP_APT_INSTALL_HINT}\n"
            + "See desktop/README.md for the full package table, or pass `--package webui` to build only the WebUI tar.gz archive."
        )


def _preflight_desktop(
    root: Path,
    normalized_version: str,
    desktop_target: str,
    host_triple: str,
) -> Path:
    if not normalized_version or len(normalized_version) > DESKTOP_MAX_VERSION_LEN:
        raise PackError(
            f"desktop runtime version {normalized_version!r} must be 1.."
            f"{DESKTOP_MAX_VERSION_LEN} characters long"
        )
    for rel, label in (
        (DESKTOP_STAGE_SCRIPT, "desktop runtime staging script"),
        (DESKTOP_TAURI_MANIFEST, "desktop Tauri Cargo.toml"),
        (DESKTOP_TAURI_CONFIG, "desktop Tauri config"),
        ("LICENSE", "project LICENSE"),
        ("THIRD_PARTY_NOTICES.md", "THIRD_PARTY_NOTICES.md"),
    ):
        _regular_source(root, rel, root, label)

    try:
        _run_capture(
            ["cargo", "tauri", "--version"],
            root,
            "cargo tauri --version",
        )
    except PackError as exc:
        raise PackError(
            "desktop AppImage packaging requires Tauri CLI (`cargo tauri`). "
            "Install the Linux Tauri prerequisites and run "
            "`cargo install tauri-cli --version '^2' --locked` "
            "(see desktop/README.md), or pass `--package webui` to build only "
            f"the WebUI tar.gz archive. Details: {exc}"
        ) from exc

    _preflight_desktop_linux_libs(root, desktop_target, host_triple)
    return _desktop_cargo_target_directory(root)


def _desktop_cargo_target_directory(root: Path) -> Path:
    manifest_path = root / DESKTOP_TAURI_MANIFEST
    tauri_dir = manifest_path.parent
    output = _run_capture(
        [
            "cargo",
            "metadata",
            "--manifest-path",
            str(manifest_path),
            "--locked",
            "--no-deps",
            "--format-version",
            "1",
        ],
        tauri_dir,
        "desktop cargo metadata",
    )
    try:
        metadata = json.loads(output)
    except json.JSONDecodeError as exc:
        raise PackError(
            f"desktop cargo metadata returned invalid JSON: {exc}"
        ) from exc
    if not isinstance(metadata, dict):
        raise PackError("desktop cargo metadata did not return a JSON object")
    target_raw = metadata.get("target_directory")
    if not isinstance(target_raw, str) or not target_raw:
        raise PackError("desktop cargo metadata did not report target_directory")
    target_directory = Path(target_raw)
    if not target_directory.is_absolute():
        target_directory = tauri_dir / target_directory
    try:
        return target_directory.resolve()
    except OSError as exc:
        raise PackError(
            f"cannot resolve desktop cargo target_directory {target_directory}: {exc}"
        ) from exc


def _stage_desktop_runtime(
    root: Path,
    binary_paths: dict[str, Path],
    arch: str,
    normalized_version: str,
    *,
    ssh_plugin_path: Path | None = None,
    ssh_helper_paths: dict[str, Path] | None = None,
) -> None:
    stage_script = root / DESKTOP_STAGE_SCRIPT
    core_bin = binary_paths["progressive-agent"]
    webui_bin = binary_paths["webui"]
    env = os.environ.copy()
    env["PA_STAGE_DEST"] = str(root / DESKTOP_RUNTIME_REL)
    # Never inherit ambient shell overrides or stale cross-arch/release fallback
    # helpers when pack_release stages a clean-HEAD desktop runtime.
    for key in (
        "PA_SSH_PLUGIN",
        "PA_DEEPSEEK_PLUGIN",
        "PA_OPENAI_OAUTH_PLUGIN",
        "PA_CODING_PLANS_PLUGIN",
        "PA_BROWSER_PLUGIN",
        "PA_HELPER_X86_64",
        "PA_HELPER_AARCH64",
    ):
        env.pop(key, None)
    env["PA_STAGE_NO_FALLBACK_HELPERS"] = "1"
    env["PA_DEEPSEEK_PLUGIN"] = str(binary_paths["pa-provider-deepseek"])
    env["PA_OPENAI_OAUTH_PLUGIN"] = str(binary_paths["pa-provider-openai-oauth"])
    env["PA_CODING_PLANS_PLUGIN"] = str(binary_paths["pa-provider-coding-plans"])
    env["PA_BROWSER_PLUGIN"] = str(binary_paths["pa-browser"])

    if ssh_plugin_path is not None:
        env["PA_SSH_PLUGIN"] = str(ssh_plugin_path)
    helpers = ssh_helper_paths or {}
    if "x86_64" in helpers:
        env["PA_HELPER_X86_64"] = str(helpers["x86_64"])
    if "aarch64" in helpers:
        env["PA_HELPER_AARCH64"] = str(helpers["aarch64"])

    command = [
        "bash",
        str(stage_script),
        str(core_bin),
        str(webui_bin),
        normalized_version,
    ]
    print("staging desktop runtime:", " ".join(command), file=sys.stderr)
    try:
        completed = subprocess.run(
            command,
            cwd=str(root),
            env=env,
            check=False,
        )
    except FileNotFoundError as exc:
        raise PackError(
            "bash was not found on PATH; cannot stage desktop runtime"
        ) from exc
    except OSError as exc:
        raise PackError(f"cannot start desktop runtime staging: {exc}") from exc
    if completed.returncode != 0:
        raise PackError(
            f"desktop runtime staging failed with exit code {completed.returncode}; "
            "no release output was published."
        )


def _desktop_appimage_bundle_dir(
    desktop_target_dir: Path, desktop_target: str, debug: bool
) -> Path:
    profile = "debug" if debug else "release"
    return desktop_target_dir / desktop_target / profile / "bundle" / "appimage"


def _clear_stale_appimages(bundle_dir: Path) -> None:
    if not os.path.lexists(bundle_dir):
        return
    if bundle_dir.is_symlink():
        raise PackError(
            f"desktop AppImage bundle directory must not be a symlink: {bundle_dir}"
        )
    if not bundle_dir.is_dir():
        return
    for stale in sorted(bundle_dir.glob("*.AppImage")):
        try:
            stale_stat = os.lstat(stale)
        except FileNotFoundError:
            continue
        except OSError as exc:
            raise PackError(
                f"cannot inspect stale AppImage {stale}: {exc}"
            ) from exc
        if stat.S_ISREG(stale_stat.st_mode) or stat.S_ISLNK(stale_stat.st_mode):
            try:
                os.unlink(stale)
            except OSError as exc:
                raise PackError(
                    f"cannot remove stale AppImage {stale}: {exc}"
                ) from exc


def _runtime_machine(data: bytes) -> int | None:
    if (
        len(data) < 64
        or data[:4] != b"\x7fELF"
        or data[4] != 2
        or data[5] != 1
    ):
        return None
    return int.from_bytes(data[18:20], "little")


def _runtime_bytes_match_arch(data: bytes, arch: str) -> bool:
    return _runtime_machine(data) == APPIMAGE_RUNTIME_ELF_MACHINES.get(arch)


def _appimage_runtime_cache_path(arch: str) -> Path:
    xdg_cache = os.environ.get("XDG_CACHE_HOME")
    cache_root = (
        Path(xdg_cache).expanduser()
        if xdg_cache
        else Path.home() / ".cache"
    )
    return cache_root / "progressive-agent" / f"appimage-runtime-{arch}"


def _read_appimage_runtime_from_plugin(image: Path, arch: str) -> bytes | None:
    """Extract the type2 runtime ELF prefix from a cached linuxdeploy plugin AppImage.

    appimagetool downloads `type2-runtime/runtime-<arch>` at bundle time when no
    runtime file is supplied. Reusing the runtime already embedded in Tauri's
    cached plugin AppImage avoids that network dependency. The type2 runtime ELF
    ends exactly at the end of its section header table, immediately before the
    appended squashfs image (`hsqs`).
    """
    expected_machine = APPIMAGE_RUNTIME_ELF_MACHINES.get(arch)
    if expected_machine is None:
        return None
    try:
        with image.open("rb") as handle:
            header = handle.read(64)
            if (
                len(header) < 64
                or header[:4] != b"\x7fELF"
                or header[4] != 2
                or header[5] != 1
            ):
                return None
            machine = int.from_bytes(header[18:20], "little")
            if machine != expected_machine:
                return None
            e_shoff = int.from_bytes(header[0x28:0x30], "little")
            e_shentsize = int.from_bytes(header[0x3A:0x3C], "little")
            e_shnum = int.from_bytes(header[0x3C:0x3E], "little")
            if e_shentsize != 64 or e_shnum == 0:
                return None
            runtime_len = e_shoff + e_shentsize * e_shnum
            if runtime_len <= 0 or runtime_len >= image.stat().st_size:
                return None
            handle.seek(runtime_len)
            if handle.read(4) != b"hsqs":
                return None
            handle.seek(0)
            runtime = handle.read(runtime_len)
    except OSError:
        return None
    return runtime if len(runtime) == runtime_len else None


def _download_appimage_runtime(url: str, arch: str) -> bytes | None:
    try:
        request = urllib.request.Request(
            url, headers={"User-Agent": "progressive-agent-packager/1"}
        )
        with urllib.request.urlopen(
            request, timeout=APPIMAGE_RUNTIME_DOWNLOAD_TIMEOUT_SECONDS
        ) as response:
            chunks: list[bytes] = []
            total = 0
            while True:
                chunk = response.read(64 * 1024)
                if not chunk:
                    break
                total += len(chunk)
                if total > APPIMAGE_RUNTIME_MAX_BYTES:
                    return None
                chunks.append(chunk)
        runtime = b"".join(chunks)
    except (OSError, ValueError, urllib.error.URLError):
        return None
    return runtime if _runtime_bytes_match_arch(runtime, arch) else None


def _store_appimage_runtime(
    cache_path: Path, tmp_dir: Path, arch: str, runtime: bytes
) -> Path:
    tmp_path: Path | None = None
    try:
        cache_path.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(
            prefix=f".{cache_path.name}.",
            suffix=".tmp",
            dir=cache_path.parent,
            delete=False,
        ) as handle:
            tmp_path = Path(handle.name)
            handle.write(runtime)
            handle.flush()
            os.fsync(handle.fileno())
        tmp_path.chmod(0o755)
        os.replace(tmp_path, cache_path)
        return cache_path
    except OSError:
        if tmp_path is not None:
            try:
                tmp_path.unlink(missing_ok=True)
            except OSError:
                pass
        fallback = tmp_dir / f"appimage-runtime-{arch}"
        fallback.write_bytes(runtime)
        fallback.chmod(0o755)
        return fallback


def _prepare_appimage_runtime(
    tmp_dir: Path, bundle_dir: Path, arch: str
) -> Path | None:
    explicit = os.environ.get(APPIMAGE_RUNTIME_ENV)
    if explicit:
        candidate = Path(explicit).expanduser()
        if candidate.is_file():
            return candidate.resolve()
    cache_path = _appimage_runtime_cache_path(arch)
    if cache_path.is_file():
        try:
            cached = cache_path.read_bytes()
        except OSError:
            cached = b""
        if _runtime_bytes_match_arch(cached, arch):
            return cache_path
    cache_roots: list[Path] = []
    xdg_cache = os.environ.get("XDG_CACHE_HOME")
    if xdg_cache:
        cache_roots.append(Path(xdg_cache).expanduser())
    cache_roots.append(Path.home() / ".cache")
    candidates: list[Path] = []
    for cache_root in cache_roots:
        for rel in APPIMAGE_RUNTIME_PLUGIN_IMAGES:
            candidates.append(cache_root / rel)
    candidates.append(bundle_dir / "tools" / "linuxdeploy-plugin-appimage.AppImage")
    seen: set[Path] = set()
    for image in candidates:
        try:
            resolved = image.resolve()
        except OSError:
            resolved = image
        if resolved in seen or not image.is_file():
            continue
        seen.add(resolved)
        runtime = _read_appimage_runtime_from_plugin(image, arch)
        if runtime is not None:
            return _store_appimage_runtime(cache_path, tmp_dir, arch, runtime)
    url = APPIMAGE_RUNTIME_DOWNLOAD_URLS.get(arch)
    if url is None:
        return None
    runtime = None
    for attempt in range(2):
        runtime = _download_appimage_runtime(url, arch)
        if runtime is not None:
            break
        if attempt == 0:
            time.sleep(1)
    if runtime is None:
        return None
    return _store_appimage_runtime(cache_path, tmp_dir, arch, runtime)


def _build_desktop_appimage(
    root: Path,
    desktop_target_dir: Path,
    desktop_target: str,
    arch: str,
    normalized_version: str,
    debug: bool,
) -> Path:
    bundle_dir = _desktop_appimage_bundle_dir(
        desktop_target_dir, desktop_target, debug
    )
    _clear_stale_appimages(bundle_dir)

    tauri_dir = root / "desktop" / "src-tauri"
    with tempfile.TemporaryDirectory(prefix="pa-tauri-config-") as tmp_dir:
        config_path = Path(tmp_dir) / "version-override.json"
        config_path.write_text(
            json.dumps({"version": normalized_version}) + "\n",
            encoding="utf-8",
        )
        command = [
            "cargo",
            "tauri",
            "build",
            "--bundles",
            "appimage",
            "--config",
            str(config_path),
        ]
        if debug:
            command.append("--debug")
        command.extend(["--target", desktop_target])
        command.extend(["--", "--locked"])

        tauri_env = os.environ.copy()
        # The GNU desktop target is explicit; ignore ambient target overrides.
        tauri_env.pop("CARGO_BUILD_TARGET", None)
        tauri_env["PA_BUILD_VERSION"] = normalized_version
        runtime_file = _prepare_appimage_runtime(Path(tmp_dir), bundle_dir, arch)
        if runtime_file is not None:
            tauri_env[APPIMAGE_RUNTIME_ENV] = str(runtime_file)
        print("building desktop:", " ".join(command), file=sys.stderr)
        try:
            completed = subprocess.run(
                command, cwd=str(tauri_dir), env=tauri_env, check=False
            )
        except FileNotFoundError as exc:
            raise PackError(
                "cargo was not found on PATH; cannot build the desktop AppImage"
            ) from exc
        except OSError as exc:
            raise PackError(f"cannot start cargo tauri build: {exc}") from exc
        if completed.returncode != 0:
            raise PackError(
                f"cargo tauri build failed with exit code {completed.returncode}; "
                "no release output was published. Ensure Linux Tauri/WebKitGTK "
                "dependencies are installed (see desktop/README.md) or pass "
                "`--package webui` to build only the WebUI tar.gz archive. "
                "For appimagetool runtime download failures, set "
                "APPIMAGETOOL_RUNTIME_FILE to a local type2 runtime file."
            )

    if not os.path.lexists(bundle_dir) or bundle_dir.is_symlink() or not bundle_dir.is_dir():
        raise PackError(
            "cargo tauri build succeeded but the AppImage bundle directory is "
            f"missing: {bundle_dir}"
        )
    matches = sorted(bundle_dir.glob("*.AppImage"))
    if len(matches) != 1:
        found = ", ".join(p.name for p in matches) if matches else "none"
        raise PackError(
            f"expected exactly one built AppImage in {bundle_dir}; found "
            f"{len(matches)} ({found})"
        )
    appimage = matches[0]
    try:
        appimage_stat = os.lstat(appimage)
    except OSError as exc:
        raise PackError(f"cannot inspect built AppImage {appimage}: {exc}") from exc
    if stat.S_ISLNK(appimage_stat.st_mode) or not stat.S_ISREG(appimage_stat.st_mode):
        raise PackError(f"built AppImage is not an ordinary file: {appimage}")
    if appimage_stat.st_size <= 0:
        raise PackError(f"built AppImage is empty: {appimage}")
    return appimage


def _stage_desktop_appimage(
    built_appimage: Path,
    appimage_path: Path,
    sha256_path: Path,
    warnings: WarningSink,
) -> tuple[Path, Path, str]:
    out_dir = appimage_path.parent
    tmp_appimage: Path | None = None
    tmp_sha_path: Path | None = None
    try:
        try:
            tmp_fd, tmp_name = tempfile.mkstemp(
                prefix=".pack-appimage-", suffix=".tmp", dir=str(out_dir)
            )
        except OSError as exc:
            raise PackError(
                f"cannot create temporary desktop AppImage in {out_dir}: {exc}"
            ) from exc
        os.close(tmp_fd)
        tmp_appimage = Path(tmp_name)

        digest = hashlib.sha256()
        total = 0
        try:
            with open(built_appimage, "rb") as src, open(tmp_appimage, "wb") as dst:
                while True:
                    chunk = src.read(CHUNK_SIZE)
                    if not chunk:
                        break
                    dst.write(chunk)
                    digest.update(chunk)
                    total += len(chunk)
                dst.flush()
                os.fsync(dst.fileno())
            if total <= 0:
                raise PackError(f"built AppImage is empty: {built_appimage}")
            os.chmod(tmp_appimage, 0o755)
        except PackError:
            raise
        except OSError as exc:
            raise PackError(
                f"cannot stage desktop AppImage {tmp_appimage}: {exc}"
            ) from exc

        appimage_digest = digest.hexdigest()
        try:
            sha_fd, sha_name = tempfile.mkstemp(
                prefix=".pack-appimage-sha256-", suffix=".tmp", dir=str(out_dir)
            )
        except OSError as exc:
            raise PackError(
                f"cannot create temporary AppImage checksum file in {out_dir}: {exc}"
            ) from exc
        os.close(sha_fd)
        tmp_sha_path = Path(sha_name)
        checksum_bytes = f"{appimage_digest}  {appimage_path.name}\n".encode("utf-8")
        try:
            with open(tmp_sha_path, "wb") as handle:
                handle.write(checksum_bytes)
                handle.flush()
                os.fsync(handle.fileno())
            os.chmod(tmp_sha_path, 0o644)
        except OSError as exc:
            raise PackError(
                f"cannot finalize temporary AppImage checksum {tmp_sha_path}: {exc}"
            ) from exc
        return tmp_appimage, tmp_sha_path, appimage_digest
    except BaseException:
        for temp_path in (tmp_appimage, tmp_sha_path):
            if temp_path is None:
                continue
            try:
                if os.path.lexists(temp_path):
                    os.unlink(temp_path)
            except OSError as exc:
                warnings.add(f"could not remove temporary file {temp_path}: {exc}")
        raise


def _backup_path(final_path: Path) -> Path:
    parent = final_path.parent
    prefix = f".{final_path.name}.pack-old-{os.getpid()}-{time.time_ns()}-"
    for attempt in range(100):
        candidate = parent / f"{prefix}{attempt}"
        if not os.path.lexists(candidate):
            return candidate
    raise PackError(f"cannot allocate a backup path for {final_path}")


def _publish_outputs(
    replacements: Sequence[tuple[Path, Path, bool]],
    warnings: WarningSink,
) -> None:
    """Replace prior packaging outputs from staged files/directories.

    Existing outputs are moved aside only after every new output has been
    fully staged and verified. If any rename fails, already-published entries
    are removed and the previous outputs are restored from backup.
    """
    backups: list[tuple[Path, Path]] = []
    published: list[Path] = []
    try:
        for _source, final_path, is_dir in replacements:
            if not _validate_existing_output(final_path, is_dir):
                continue
            backup = _backup_path(final_path)
            os.rename(final_path, backup)
            backups.append((final_path, backup))

        for source, final_path, is_dir in replacements:
            if is_dir:
                os.rename(source, final_path)
            else:
                os.replace(source, final_path)
            published.append(final_path)
    except BaseException as exc:
        for path in reversed(published):
            try:
                if path.is_dir() and not path.is_symlink():
                    shutil.rmtree(path)
                elif os.path.lexists(path):
                    os.unlink(path)
            except OSError as rollback_exc:
                warnings.add(
                    f"could not remove partially published output {path}: "
                    f"{rollback_exc}"
                )
        for final_path, backup in reversed(backups):
            try:
                if os.path.lexists(final_path):
                    warnings.add(
                        f"could not restore previous output {final_path}: "
                        f"new output is still present"
                    )
                    continue
                os.rename(backup, final_path)
            except OSError as rollback_exc:
                warnings.add(
                    f"could not restore previous output {final_path} from "
                    f"{backup}: {rollback_exc}"
                )
        if isinstance(exc, PackError):
            raise
        if isinstance(exc, OSError):
            raise PackError(
                f"cannot publish release output: {exc}"
            ) from exc
        raise
    else:
        for _final_path, backup in backups:
            try:
                backup_stat = os.lstat(backup)
                if stat.S_ISDIR(backup_stat.st_mode) and not stat.S_ISLNK(
                    backup_stat.st_mode
                ):
                    shutil.rmtree(backup)
                else:
                    os.unlink(backup)
            except OSError as exc:
                warnings.add(
                    f"could not remove previous output backup {backup}: {exc}"
                )


def _stage_package(ctx: BuildContext) -> dict[str, StagedFile]:
    staged: dict[str, StagedFile] = {}

    for rel in sorted(ctx.sources.files):
        source = ctx.sources.files[rel]
        if rel in (
            "plugins/deepseek/plugin.json",
            "plugins/openai-oauth/plugin.json",
            "plugins/coding-plans/plugin.json",
            "plugins/browser/plugin.json",
            SSH_PLUGIN_MANIFEST,
        ):
            try:
                source_stat = os.lstat(source.source)
            except OSError as exc:
                raise PackError(f"cannot read source file {source.source}: {exc}") from exc
            if stat.S_ISLNK(source_stat.st_mode) or not stat.S_ISREG(source_stat.st_mode):
                raise PackError(f"source is not an ordinary file: {source.source}")
            raw = source.source.read_bytes()
            if (
                source.expected_sha256 is not None
                and hashlib.sha256(raw).hexdigest() != source.expected_sha256
            ):
                raise PackError(f"source file changed during build: {rel}")
            try:
                manifest_data = json.loads(raw.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise PackError(f"invalid JSON in {rel}: {exc}") from exc
            if not isinstance(manifest_data, dict):
                raise PackError(f"{rel} must contain a JSON object")
            manifest_data["version"] = ctx.normalized_version
            rendered = (
                json.dumps(manifest_data, ensure_ascii=False, indent=2) + "\n"
            ).encode("utf-8")
            _put_staged(
                staged,
                rel,
                _write_generated(_dest(ctx.release_dir, rel), rendered),
            )
            continue
        _put_staged(
            staged,
            rel,
            _copy_source(source, _dest(ctx.release_dir, rel)),
        )

    for name in EXPECTED_BINS:
        source = SourceFile(
            source=ctx.binary_paths[name], mode=0o755, expected_sha256=None
        )
        _put_staged(
            staged,
            BIN_PACKAGES[name][1],
            _copy_source(source, _dest(ctx.release_dir, BIN_PACKAGES[name][1])),
        )

    if ctx.ssh_plugin_path is not None:
        _put_staged(
            staged,
            SSH_PLUGIN_REL,
            _copy_source(
                SourceFile(source=ctx.ssh_plugin_path, mode=0o755, expected_sha256=None),
                _dest(ctx.release_dir, SSH_PLUGIN_REL),
            ),
        )
        for helper_arch, _helper_target in HELPER_LINUX_TARGETS:
            helper_path = ctx.ssh_helper_paths.get(helper_arch)
            if helper_path is None:
                raise PackError(
                    f"missing Linux {helper_arch} pa-helper binary while staging SSH plugin"
                )
            helper_rel = f"plugins/ssh/helpers/{helper_arch}/pa-helper"
            _put_staged(
                staged,
                helper_rel,
                _copy_source(
                    SourceFile(source=helper_path, mode=0o644, expected_sha256=None),
                    _dest(ctx.release_dir, helper_rel),
                ),
            )

    readme = _readme_text(ctx)
    _put_staged(
        staged,
        "README.md",
        _write_generated(_dest(ctx.release_dir, "README.md"), readme.encode("utf-8")),
    )

    manifest = _manifest_payload(ctx, staged)
    manifest_bytes = (
        json.dumps(manifest, ensure_ascii=False, indent=2, sort_keys=True) + "\n"
    ).encode("utf-8")
    _put_staged(
        staged,
        "MANIFEST.json",
        _write_generated(
            _dest(ctx.release_dir, "MANIFEST.json"), manifest_bytes
        ),
    )

    sums_text = _sha256sums_text(staged)
    _put_staged(
        staged,
        "SHA256SUMS",
        _write_generated(
            _dest(ctx.release_dir, "SHA256SUMS"), sums_text.encode("utf-8")
        ),
    )
    return staged

def _put_staged(staged: dict[str, StagedFile], rel: str, value: StagedFile) -> None:
    _validate_rel(rel, "staged package file")
    if rel in staged:
        raise PackError(f"duplicate staged package file: {rel}")
    staged[rel] = value




def _readme_text(ctx: BuildContext) -> str:
    debug_note = (
        "本包使用 cargo debug profile 构建，仅用于本地调试，不要用于发布。\n\n"
        if ctx.debug
        else ""
    )
    rc_note = (
        "本包通过显式 --rc-version 构建，是非稳定预发布 RC，不是 GA；"
        "MANIFEST.json 记录 version_source=explicit_rc 与精确 clean HEAD。\n\n"
        if ctx.version_source == "explicit_rc"
        else ""
    )
    return f"""# Progressive Agent {ctx.release_version}

[GitHub 仓库](https://github.com/chrindex-lanyan/progressive_agent) · [下载发布包](https://github.com/chrindex-lanyan/progressive_agent/releases)

本目录是面向 Linux 的自包含发布包（目标 {ctx.target}）。可执行文件已经在包内构建完成，运行时不需要 Cargo、Rust 工具链或 Python 3。

{debug_note}{rc_note}## 包内文件

- progressive-agent：核心宿主进程。
- plugins/deepseek/ 下的 pa-provider-deepseek 使用已有 API Key，支持模型对话流、网页搜索和网页提取。
- plugins/openai-oauth/ 下的 pa-provider-openai-oauth 支持通过设备码登录 ChatGPT，使用账号可用的 Codex 模型。
- plugins/coding-plans/ 下的 pa-provider-coding-plans 使用编程订阅密钥连接套餐服务。
- plugins/browser/ 下的 pa-browser 使用本机安装的 Chrome、Edge 或 Chromium。需要浏览器自动化时，请先启用该插件。
- plugins/ssh/：原生 Rust SSH 远程工作区预置插件（pa-workspace-ssh），完整携带 Linux `x86_64` 与 `aarch64` 静态 musl `pa-helper`（位于 `plugins/ssh/helpers/{{x86_64,aarch64}}/pa-helper`）。
- PDF、DOCX、XLSX、PPTX 支持在 WebUI 文件面板内进行零外部依赖的只读预览（内嵌纯 Rust/JS 预览组件），也可点“下载到本机打开”由浏览器下载到当前设备用本机默认应用打开。
- 包内不包含 Python 虚拟环境或 LibreOffice 转换依赖；需要领域文档写入/处理时，通过清单式外部 tool 插件或 MCP 按需接入。
- plugins/webui/webui：Rust 正式 WebUI 预置插件，静态资源已嵌入可执行文件；这是唯一的预置 UI。
- config/default.toml：默认配置；在包根目录无参数启动时自动加载。
- config/example.toml：示例配置（内容便于复制后通过 --config 使用）。
- LICENSE、THIRD_PARTY_NOTICES.md：项目 MIT 许可与第三方许可生成说明。
- Cargo.lock、MANIFEST.json、SHA256SUMS：来源记录、校验和与文件清单。

请保留解压后的目录结构，不要只移动单个二进制或脚本。核心默认且仅使用 plugins/webui/webui；该文件缺失时启动/验收必须失败，不会回退到其它 UI。配置中的相对路径以配置文件所在目录为基准。

## 启动工作台，打开第一个项目

WebUI 无需 Python、venv 或额外依赖。在解压目录执行：

~~~bash
./progressive-agent
~~~

打开终端中 `WebUI ready at` 后的地址。前台终端使用回环地址时，复制 `WebUI login token:` 后的值登录。后台启动或重定向输出时，在可信终端读取 `token file:` 指向的 0600 文件 `ingress-token`。也可用至少 32 个可打印 ASCII 字符的 `PA_DEBUG_UI_TOKEN` 指定凭据。

在包根目录无参数执行 `./progressive-agent` 时会自动加载 `config/default.toml`；默认未显式设置 `data_dir`，运行数据统一保存在用户目录 `~/.progressive-agent`（仅在未设置 `HOME` 时回退 `$XDG_STATE_HOME/progressive-agent`），与桌面端共享同一份账号级状态，升级解压到新目录后无需迁移数据即可继续使用（升级前请先停止旧进程）。若没有 `config/default.toml` 且当前启动目录已有历史 `.progressive-agent` 时会继续沿用该目录。如需独立目录，可在 `config/default.toml` 中取消注释并设置 `data_dir`，或传入 `--data-dir` / `PA_DATA_DIR` / `--config /绝对路径/配置.toml`。远端 SSH 工作区的 `pa-helper` 安装在远端 `~/.progressive-agent-server/helper/<version>/pa-helper`，与远端本机 `~/.progressive-agent` 分离。

1. 第一次登录看到空工作台。点左栏「＋」选中并添加项目目录，在项目行内点「＋」创建会话。
2. 到右上角「设置 → 服务商与模型」添加服务商、Base URL 和模型，指定凭据并保存默认模型。凭据可引用环境变量或权限为 0600 的文件，也可在页面输入并保存在 Core 的 0600 权限的明文托管文件中（未加密）。显式“发现模型”读取可选模型，加入草稿并保存后才会使用。模型配置前可以浏览工作台。
3. 在会话里发送第一个开发任务。默认权限是工作区可写；有审批请求时在聊天区核对并选择。终端按 Ctrl+C 关闭工作台。

需要自定义 TOML 时可修改 `config/default.toml`，或复制 `config/example.toml` 为另一份本地配置并通过 `--config` 指定。其中 `data_dir` 是显式位置，要接着使用已有工作台时填入同一数据目录的绝对路径。支持 OpenAI Chat、OpenAI Responses、OpenAI OAuth、编程订阅、Anthropic Messages 和 DeepSeek。上下文超预算时默认启用 L1+L2 压缩，保留原始事件与可回放的快照 v4。

默认绑定 127.0.0.1:8787，仅本机可访问；需要局域网访问时把 [ingress.config] 的 bind 改为 0.0.0.0（表示所有 IPv4 接口），并由部署层提供 TLS、防火墙与访问控制。服务端本身不实现 TLS。

登录失败按来源 IP 限速（60 秒内 5 次），超限返回 429；请保护好数据目录与终端输出。

## 第三方许可

发布包不附带自动生成的第三方依赖许可文本；项目自身许可见 LICENSE，维护与生成方式见 THIRD_PARTY_NOTICES.md。需要完整清单或许可原文时，在源码仓库中执行：

~~~bash
cargo fetch --locked
python3 scripts/license_inventory.py
python3 scripts/license_inventory.py --export target/third-party-licenses.tar.gz
~~~

Core 与 Rust 预置插件（WebUI、DeepSeek、OpenAI OAuth、编程订阅、浏览器、SSH）的依赖统一由 Cargo.lock 锁定；WebUI 内嵌 `KaTeX v0.16.47`、`@xterm/xterm v5.5.0`、`@xterm/addon-fit v0.10.0`、`pdfjs-dist v4.10.38`、`JSZip v3.10.1`、`docx-preview v0.4.0`、`@aiden0z/pptx-renderer v1.2.4`（含打包的 `Apache ECharts v6`、`ZRender`、`pako` 与 `tslib`；源文件见 `plugins/webui/static/vendor/`）以及未修改的 `HarmonyOS Sans SC` 与 `Noto Sans Mono` 字体（见 `plugins/webui/fonts/`，各组件适用 MIT / Apache-2.0 / BSD-3-Clause / 0BSD / HarmonyOS Sans / SIL OFL 1.1 许可，详见 `THIRD_PARTY_NOTICES.md`）；DeepSeek 插件是原生 Rust 预置插件（`plugins/deepseek/pa-provider-deepseek`），运行时不依赖 Python 3 或虚拟环境。

## 配置检查

~~~bash
./progressive-agent --check-config
~~~

--check-config 只做配置加载与静态校验；它不验证插件 Token，也不检查端口是否被占用或能否监听。

## 校验

在包根目录执行：

~~~bash
sha256sum -c SHA256SUMS
~~~

SHA256SUMS 覆盖包内文件（不包含自身），MANIFEST.json 记录 Git 来源、目标、构建信息以及每个文件的 SHA-256。第三方许可的生成方式与范围见 THIRD_PARTY_NOTICES.md；完整许可文本不随包发布。
"""




def _manifest_payload(
    ctx: BuildContext,
    staged: dict[str, StagedFile],
) -> dict[str, object]:
    file_entries = []
    file_hashes: dict[str, str] = {}
    for rel in sorted(staged):
        item = staged[rel]
        file_entries.append(
            {
                "path": rel,
                "sha256": item.sha256,
                "size": item.size,
                "mode": f"{item.mode:04o}",
            }
        )
        file_hashes[rel] = item.sha256

    explicit_rc = ctx.version_source == "explicit_rc"
    exact_tag_source = (
        not explicit_rc
        and not ctx.git.dirty
        and ctx.git.tag_commit == ctx.git.head_commit
    )
    if explicit_rc:
        notes = [
            "Release version comes from explicit --rc-version; "
            "Cargo.toml/Cargo.lock package versions are not release versions.",
            "version_source is explicit_rc; the package is built from the "
            "exact clean HEAD commit recorded in head_commit. No Git tag was "
            "created, moved or deleted.",
            "MANIFEST.json and SHA256SUMS are not listed in files. SHA256SUMS "
            "covers MANIFEST.json but not itself. MANIFEST.json excludes itself.",
        ]
        notes.append(
            "exact_tag_source is false: this explicit RC is not derived from a "
            "Git tag; it is an exact clean-HEAD build."
        )
    else:
        notes = [
            "Release version comes only from git describe --tags --abbrev=0; "
            "Cargo.toml/Cargo.lock package versions are not release versions.",
            "The archive is built from the current working tree. git_tag is the "
            "nearest reachable tag, not proof that the tree is an exact tag "
            "snapshot.",
            "MANIFEST.json and SHA256SUMS are not listed in files. SHA256SUMS "
            "covers MANIFEST.json but not itself. MANIFEST.json excludes itself.",
        ]
        if not exact_tag_source:
            notes.append(
                "exact_tag_source is false: the working tree was dirty or HEAD "
                "differed from the tag commit; do not present this package as an "
                "exact tag build."
            )
    if ctx.cross_compile:
        notes.append(
            "The target differs from the rustc host. This script only maps the "
            "target triple; the Rust target and C linker must be installed by "
            "the operator beforehand and are never installed automatically."
        )

    if ctx.debug:
        notes.insert(
            0,
            "debug package: built with the cargo debug profile for local "
            "debugging; debug binaries are not intended for distribution.",
        )
    notes.append(
        "Generated third-party dependency license texts are not bundled; the "
        "source repository provides scripts/license_inventory.py and "
        "THIRD_PARTY_NOTICES.md for generating or exporting them on demand."
    )

    return {
        "schema_version": 1,
        "debug": ctx.debug,
        "product": PRODUCT,
        "release_version": ctx.release_version,
        "normalized_version": ctx.normalized_version,
        "version_source": ctx.version_source,
        "git_tag": ctx.git.tag,
        "tag_commit": ctx.git.tag_commit,
        "head_commit": ctx.git.head_commit,
        "head_matches_tag": ctx.git.tag_commit == ctx.git.head_commit,
        "dirty": ctx.git.dirty,
        "dirty_entry_count": len(ctx.git.dirty_status),
        "exact_tag_source": exact_tag_source,
        "built_from_working_tree": True,
        "plat": ctx.plat,
        "arch": ctx.arch,
        "target": ctx.target,
        "target_triple": ctx.target,
        "host_triple": ctx.host_triple,
        "rustc_version": ctx.rustc_version,
        "cross_compile": ctx.cross_compile,
        "package_directory": ctx.release_dir_name,
        "archive": ctx.archive_name,
        "generated_at_utc": datetime.now(timezone.utc)
        .replace(microsecond=0)
        .isoformat(),
        "license_materials": {
            "bundled": False,
            "notice": "THIRD_PARTY_NOTICES.md",
            "generator": "scripts/license_inventory.py",
            "scope_note": (
                "Generated third-party dependency license texts are deliberately "
                "not bundled in release packages. Generate or export them from "
                "the source repository with scripts/license_inventory.py; see "
                "THIRD_PARTY_NOTICES.md for the exact commands."
            ),
        },
        "files": file_entries,
        "file_sha256": file_hashes,
        "warnings": list(ctx.warnings.items),
        "notes": notes,
    }


def _sha256sums_text(staged: dict[str, StagedFile]) -> str:
    lines = [
        f"{staged[rel].sha256}  {rel}" for rel in sorted(staged)
    ]
    return "\n".join(lines) + "\n"


def _dest(release_dir: Path, rel: str) -> Path:
    rel_path = _validate_rel(rel, "package destination path")
    dest = release_dir.joinpath(*rel_path.parts)
    parent = dest.parent
    try:
        parent.mkdir(mode=0o755, parents=True, exist_ok=True)
    except OSError as exc:
        raise PackError(f"cannot create package directory {parent}: {exc}") from exc
    try:
        release_resolved = release_dir.resolve(strict=True)
        parent_resolved = parent.resolve(strict=True)
    except OSError as exc:
        raise PackError(
            f"cannot verify package directory {parent}: {exc}"
        ) from exc
    if (
        parent_resolved != release_resolved
        and not parent_resolved.is_relative_to(release_resolved)
    ):
        raise PackError(
            f"package destination escapes the release directory: {parent}"
        )
    current = parent
    while current != release_dir:
        if current.is_symlink():
            raise PackError(f"refusing to write through a symlink: {current}")
        if current == current.parent:
            break
        current = current.parent
    if os.path.lexists(dest):
        raise PackError(
            f"refusing to overwrite an existing package file: {dest}"
        )
    return dest


def _copy_source(source: SourceFile, dest: Path) -> StagedFile:
    try:
        source_stat = os.lstat(source.source)
    except OSError as exc:
        raise PackError(f"cannot read source file {source.source}: {exc}") from exc
    if stat.S_ISLNK(source_stat.st_mode) or not stat.S_ISREG(source_stat.st_mode):
        raise PackError(f"source is not an ordinary file: {source.source}")

    if os.path.lexists(dest):
        raise PackError(f"refusing to overwrite an existing package file: {dest}")
    digest = hashlib.sha256()
    total = 0
    try:
        with open(source.source, "rb") as source_handle, open(dest, "xb") as dest_handle:
            while True:
                chunk = source_handle.read(CHUNK_SIZE)
                if not chunk:
                    break
                dest_handle.write(chunk)
                digest.update(chunk)
                total += len(chunk)
            dest_handle.flush()
            os.fsync(dest_handle.fileno())
        os.chmod(dest, source.mode)
    except FileExistsError as exc:
        raise PackError(f"refusing to overwrite an existing package file: {dest}") from exc
    except OSError as exc:
        raise PackError(
            f"failed to copy {source.source} to {dest}: {exc}"
        ) from exc
    actual = digest.hexdigest()
    if source.expected_sha256 is not None and actual != source.expected_sha256:
        raise PackError(
            f"source file changed while packaging: {source.source} "
            f"(expected {source.expected_sha256}, got {actual})"
        )
    return StagedFile(sha256=actual, size=total, mode=source.mode)


def _write_generated(dest: Path, data: bytes, mode: int = 0o644) -> StagedFile:
    if os.path.lexists(dest):
        raise PackError(f"refusing to overwrite an existing package file: {dest}")
    try:
        with open(dest, "xb") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(dest, mode)
    except FileExistsError as exc:
        raise PackError(f"refusing to overwrite an existing package file: {dest}") from exc
    except OSError as exc:
        raise PackError(f"failed to write package file {dest}: {exc}") from exc
    return StagedFile(
        sha256=hashlib.sha256(data).hexdigest(), size=len(data), mode=mode
    )


def _normalize_directory_modes(release_dir: Path) -> None:
    for dirpath, dirnames, _filenames in os.walk(
        release_dir, topdown=True, followlinks=False
    ):
        for dirname in list(dirnames):
            candidate = Path(dirpath) / dirname
            if candidate.is_symlink():
                raise PackError(f"release directory contains a symlink: {candidate}")
        try:
            os.chmod(dirpath, 0o755)
        except OSError as exc:
            raise PackError(f"cannot set permissions on {dirpath}: {exc}") from exc


def _verify_release_tree(release_dir: Path, staged: dict[str, StagedFile]) -> None:
    actual_files: set[str] = set()
    for dirpath, dirnames, filenames in os.walk(
        release_dir, topdown=True, followlinks=False
    ):
        dirnames.sort()
        for dirname in list(dirnames):
            candidate = Path(dirpath) / dirname
            if candidate.is_symlink():
                raise PackError(f"release directory contains a symlink: {candidate}")
        for filename in sorted(filenames):
            path = Path(dirpath) / filename
            try:
                path_stat = os.lstat(path)
            except OSError as exc:
                raise PackError(f"cannot inspect staged file {path}: {exc}") from exc
            if stat.S_ISLNK(path_stat.st_mode) or not stat.S_ISREG(path_stat.st_mode):
                raise PackError(f"staged package entry is not an ordinary file: {path}")
            actual_files.add(path.relative_to(release_dir).as_posix())

    expected_files = set(staged)
    extra = sorted(actual_files - expected_files)
    missing = sorted(expected_files - actual_files)
    if extra or missing:
        details = []
        if extra:
            details.append("unexpected files: " + ", ".join(extra))
        if missing:
            details.append("missing files: " + ", ".join(missing))
        raise PackError(
            "release directory does not match the package manifest; "
            + "; ".join(details)
        )

    for rel in sorted(staged):
        path = release_dir / PurePosixPath(rel)
        try:
            path_stat = os.lstat(path)
        except OSError as exc:
            raise PackError(f"cannot inspect staged file {path}: {exc}") from exc
        item = staged[rel]
        if path_stat.st_size != item.size:
            raise PackError(
                f"staged file size changed for {rel}: expected {item.size}, "
                f"found {path_stat.st_size}"
            )
        actual = _sha256_file(path)
        if actual != item.sha256:
            raise PackError(
                f"staged file SHA-256 changed for {rel}: expected "
                f"{item.sha256}, found {actual}"
            )
        actual_mode = stat.S_IMODE(path_stat.st_mode)
        if actual_mode != item.mode:
            raise PackError(
                f"staged file mode changed for {rel}: expected "
                f"{item.mode:04o}, found {actual_mode:04o}"
            )


def _fsync_release_tree(release_dir: Path) -> None:
    for dirpath, _dirnames, _filenames in os.walk(
        release_dir, topdown=False, followlinks=False
    ):
        _fsync_dir(Path(dirpath))


def _archive_epoch() -> int:
    raw = os.environ.get("SOURCE_DATE_EPOCH")
    if raw is None:
        return int(time.time())
    try:
        value = int(raw)
    except ValueError as exc:
        raise PackError("SOURCE_DATE_EPOCH must be an integer Unix timestamp") from exc
    if value < 0:
        raise PackError("SOURCE_DATE_EPOCH must not be negative")
    return value


def _create_archive(
    ctx: BuildContext, staged: dict[str, StagedFile]
) -> tuple[Path, str]:
    out_dir = ctx.archive_path.parent
    try:
        tmp_fd, tmp_name = tempfile.mkstemp(
            prefix=".pack-release-", suffix=".tmp", dir=str(out_dir)
        )
    except OSError as exc:
        raise PackError(f"cannot create temporary archive in {out_dir}: {exc}") from exc
    os.close(tmp_fd)
    tmp_path = Path(tmp_name)
    warnings = ctx.warnings
    try:
        epoch = _archive_epoch()
        _write_tar(tmp_path, ctx.release_dir, ctx.release_dir_name, staged, epoch)
        _verify_tar(tmp_path, ctx.release_dir_name, staged)
        archive_digest = _sha256_file(tmp_path)
        try:
            os.chmod(tmp_path, 0o644)
            _fsync_file(tmp_path)
        except OSError as exc:
            raise PackError(f"cannot finalize temporary archive {tmp_path}: {exc}") from exc
        return tmp_path, archive_digest
    except BaseException:
        try:
            if os.path.lexists(tmp_path):
                os.unlink(tmp_path)
        except OSError as exc:
            warnings.add(f"could not remove temporary archive {tmp_path}: {exc}")
        raise


def _write_tar(
    tmp_path: Path,
    release_dir: Path,
    release_dir_name: str,
    staged: dict[str, StagedFile],
    epoch: int,
) -> None:
    directories: set[str] = set()
    for rel in staged:
        parts = rel.split("/")[:-1]
        for index in range(1, len(parts) + 1):
            directories.add("/".join(parts[:index]))

    try:
        with tarfile.open(
            tmp_path, mode="w:gz", format=tarfile.PAX_FORMAT, compresslevel=9
        ) as archive:
            archive.addfile(_tar_directory(release_dir_name + "/", epoch))
            for directory in sorted(directories, key=lambda item: (item.count("/"), item)):
                archive.addfile(
                    _tar_directory(f"{release_dir_name}/{directory}/", epoch)
                )
            for rel in sorted(staged):
                item = staged[rel]
                source_path = release_dir / PurePosixPath(rel)
                try:
                    path_stat = os.lstat(source_path)
                except OSError as exc:
                    raise PackError(
                        f"cannot read staged file {source_path} for archive: {exc}"
                    ) from exc
                if path_stat.st_size != item.size:
                    raise PackError(
                        f"staged file size changed before archiving: {rel}"
                    )
                tar_info = tarfile.TarInfo(f"{release_dir_name}/{rel}")
                tar_info.type = tarfile.REGTYPE
                tar_info.mode = item.mode
                tar_info.size = item.size
                tar_info.mtime = epoch
                tar_info.uid = 0
                tar_info.gid = 0
                tar_info.uname = ""
                tar_info.gname = ""
                with open(source_path, "rb") as handle:
                    archive.addfile(tar_info, handle)
    except (OSError, tarfile.TarError) as exc:
        raise PackError(f"failed to write tar.gz archive: {exc}") from exc


def _tar_directory(name: str, epoch: int) -> tarfile.TarInfo:
    info = tarfile.TarInfo(name)
    info.type = tarfile.DIRTYPE
    info.mode = 0o755
    info.size = 0
    info.mtime = epoch
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    return info


def _verify_tar(
    tmp_path: Path, release_dir_name: str, staged: dict[str, StagedFile]
) -> None:
    expected_dirs = {release_dir_name}
    for rel in staged:
        parts = rel.split("/")[:-1]
        for index in range(1, len(parts) + 1):
            expected_dirs.add(release_dir_name + "/" + "/".join(parts[:index]))

    try:
        with tarfile.open(tmp_path, mode="r:gz") as archive:
            members = archive.getmembers()
    except (OSError, tarfile.TarError) as exc:
        raise PackError(f"cannot verify generated archive: {exc}") from exc

    file_names: set[str] = set()
    dir_names: set[str] = set()
    for member in members:
        if member.type in (tarfile.XHDTYPE, tarfile.XGLTYPE):
            continue
        name = member.name
        if name.startswith("/") or "\\" in name or "\x00" in name:
            raise PackError(f"archive contains an unsafe path: {name!r}")
        normalized = name.rstrip("/")
        parts = normalized.split("/")
        if any(part in ("", ".", "..") for part in parts):
            raise PackError(f"archive contains an unsafe path: {name!r}")
        if parts[0] != release_dir_name:
            raise PackError(
                f"archive has more than the single expected top-level entry: "
                f"{name!r}"
            )
        if member.issym() or member.islnk() or member.ischr() or member.isblk() or member.isfifo():
            raise PackError(f"archive contains a non-regular entry: {name!r}")
        if member.isdir():
            dir_names.add(normalized)
            continue
        if not member.isfile():
            raise PackError(f"archive contains an unexpected entry type: {name!r}")
        rel = "/".join(parts[1:])
        if rel not in staged:
            raise PackError(f"archive contains an unlisted file: {name!r}")
        item = staged[rel]
        if member.size != item.size:
            raise PackError(f"archive member size mismatch for {rel}")
        if member.mode != item.mode:
            raise PackError(f"archive member mode mismatch for {rel}")
        file_names.add(rel)

    if file_names != set(staged):
        raise PackError("archive file list does not match the package manifest")
    if dir_names != expected_dirs:
        raise PackError("archive directory list does not match the package layout")
    # Verify the bytes actually written into gzip/tar, not only header metadata.
    try:
        with tarfile.open(tmp_path, mode="r:gz") as archive:
            for rel, item in staged.items():
                handle = archive.extractfile(f"{release_dir_name}/{rel}")
                if handle is None:
                    raise PackError(f"archive file has no content: {rel}")
                with handle:
                    digest = hashlib.sha256()
                    size = 0
                    while chunk := handle.read(CHUNK_SIZE):
                        digest.update(chunk)
                        size += len(chunk)
                if size != item.size or digest.hexdigest() != item.sha256:
                    raise PackError(f"archive content SHA-256 mismatch: {rel}")
    except (OSError, tarfile.TarError) as exc:
        raise PackError(f"cannot verify archive contents: {exc}") from exc


def _validate_rel(value: object, label: str) -> PurePosixPath:
    if not isinstance(value, str) or value == "":
        raise PackError(f"{label}: expected a non-empty relative path")
    if "\\" in value or "\x00" in value:
        raise PackError(f"{label}: unsafe relative path {value!r}")
    if any(ord(character) < 0x20 or ord(character) == 0x7F for character in value):
        raise PackError(f"{label}: control characters are not allowed in paths")
    if value.startswith("/"):
        raise PackError(f"{label}: absolute paths are not allowed: {value!r}")
    parts = value.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise PackError(f"{label}: unsafe relative path {value!r}")
    path = PurePosixPath(value)
    if path.is_absolute() or path.as_posix() != value:
        raise PackError(f"{label}: unsafe relative path {value!r}")
    return path


def _regular_source(
    root: Path, rel: str, boundary: Path, label: str
) -> Path:
    rel_path = _validate_rel(rel, label)
    source = root.joinpath(*rel_path.parts)
    if source == boundary or boundary not in source.parents:
        raise PackError(
            f"{label}: path is outside the allowed directory {boundary}: {source}"
        )

    current = source
    while True:
        try:
            current_stat = os.lstat(current)
        except FileNotFoundError as exc:
            raise PackError(f"{label}: missing file: {current}") from exc
        except OSError as exc:
            raise PackError(f"{label}: cannot inspect {current}: {exc}") from exc
        if stat.S_ISLNK(current_stat.st_mode):
            raise PackError(f"{label}: symlinks are not allowed: {current}")
        if current == root:
            break
        if root not in current.parents:
            raise PackError(f"{label}: path escapes the project root: {source}")
        current = current.parent

    try:
        source_stat = os.lstat(source)
    except OSError as exc:
        raise PackError(f"{label}: cannot inspect {source}: {exc}") from exc
    if not stat.S_ISREG(source_stat.st_mode):
        raise PackError(f"{label}: not an ordinary file: {source}")
    try:
        boundary_resolved = boundary.resolve(strict=True)
        source_resolved = source.resolve(strict=True)
    except OSError as exc:
        raise PackError(f"{label}: cannot resolve {source}: {exc}") from exc
    if (
        source_resolved != boundary_resolved
        and not source_resolved.is_relative_to(boundary_resolved)
    ):
        raise PackError(
            f"{label}: resolved path escapes {boundary}: {source_resolved}"
        )
    return source


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as handle:
            while True:
                chunk = handle.read(CHUNK_SIZE)
                if not chunk:
                    break
                digest.update(chunk)
    except OSError as exc:
        raise PackError(f"cannot hash {path}: {exc}") from exc
    return digest.hexdigest()


def _read_json(path: Path, label: str) -> object:
    try:
        raw = path.read_bytes()
    except OSError as exc:
        raise PackError(f"cannot read {label}: {exc}") from exc
    try:
        return json.loads(raw.decode("utf-8"))
    except UnicodeDecodeError as exc:
        raise PackError(f"{label} is not valid UTF-8: {exc}") from exc
    except json.JSONDecodeError as exc:
        raise PackError(f"{label} is not valid JSON: {exc}") from exc


def _fsync_dir(path: Path) -> None:
    flags = os.O_RDONLY | getattr(os, "O_DIRECTORY", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise PackError(f"cannot open directory for fsync {path}: {exc}") from exc
    try:
        try:
            os.fsync(fd)
        except OSError as exc:
            raise PackError(f"cannot fsync directory {path}: {exc}") from exc
    finally:
        os.close(fd)


def _fsync_file(path: Path) -> None:
    try:
        fd = os.open(path, os.O_RDONLY)
    except OSError as exc:
        raise PackError(f"cannot open file for fsync {path}: {exc}") from exc
    try:
        try:
            os.fsync(fd)
        except OSError as exc:
            raise PackError(f"cannot fsync file {path}: {exc}") from exc
    finally:
        os.close(fd)


if __name__ == "__main__":
    raise SystemExit(main())
