#!/usr/bin/env bash
# Stage the musl Core and WebUI plus a digest manifest for the Tauri bundle.
#
# Usage:
#   desktop/scripts/stage-runtime.sh [CORE] [WEBUI] [VERSION]
#
# Defaults point at the repository's musl release output. Run this before
# `cargo tauri build`; runtime binaries are never committed.
set -euo pipefail

script_dir=$(CDPATH= cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)
desktop_dir=$(CDPATH= cd -P -- "$script_dir/.." >/dev/null 2>&1 && pwd)
repo_dir=$(CDPATH= cd -P -- "$desktop_dir/.." >/dev/null 2>&1 && pwd)

core=${1:-"$repo_dir/target/x86_64-unknown-linux-musl/release/progressive-agent"}
webui=${2:-"$repo_dir/target/x86_64-unknown-linux-musl/release/webui"}
version=${3:-$(awk -F'"' '/^version = "/ { print $2; exit }' "$repo_dir/Cargo.toml")}

if [[ ! -x "$core" ]]; then
    printf 'error: Core binary is missing or not executable: %s\n' "$core" >&2
    printf 'build it with: cargo build --release --target x86_64-unknown-linux-musl\n' >&2
    exit 1
fi
if [[ ! -x "$webui" ]]; then
    printf 'error: WebUI binary is missing or not executable: %s\n' "$webui" >&2
    printf 'build it with: cargo build --release --target x86_64-unknown-linux-musl -p pa-webui --bin webui\n' >&2
    exit 1
fi
if [[ ! "$version" =~ ^[0-9A-Za-z._+-]+$ ]]; then
    printf 'error: unsafe version string: %s\n' "$version" >&2
    exit 1
fi

dest="$desktop_dir/runtime"
install -d -m 0700 "$dest/plugins/webui"
install -m 0755 "$core" "$dest/progressive-agent"
install -m 0755 "$webui" "$dest/plugins/webui/webui"
install -m 0644 "$repo_dir/LICENSE" "$dest/LICENSE"
install -m 0644 "$repo_dir/THIRD_PARTY_NOTICES.md" "$dest/THIRD_PARTY_NOTICES.md"

core_digest=$(sha256sum "$dest/progressive-agent" | awk '{ print $1 }')
webui_digest=$(sha256sum "$dest/plugins/webui/webui" | awk '{ print $1 }')

tmp_manifest=$(mktemp "$dest/.runtime-manifest.json.XXXXXX")
cleanup() {
    rm -f "$tmp_manifest"
}
trap cleanup EXIT

cat >"$tmp_manifest" <<EOF
{
  "schema": 1,
  "version": "$version",
  "files": [
    {
      "path": "progressive-agent",
      "sha256": "$core_digest"
    },
    {
      "path": "plugins/webui/webui",
      "sha256": "$webui_digest"
    }
  ]
}
EOF
chmod 0644 "$tmp_manifest"
mv -f "$tmp_manifest" "$dest/runtime-manifest.json"
trap - EXIT

printf 'staged runtime %s at %s\n' "$version" "$dest"
printf '  core  %s\n' "$core_digest"
printf '  webui %s\n' "$webui_digest"
