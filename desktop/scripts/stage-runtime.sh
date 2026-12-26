#!/usr/bin/env bash
# Stage Core, WebUI, optional preset SSH, DeepSeek, OpenAI OAuth, coding plans, browser plugins + pa-helper assets,
# and a SHA-256 digest manifest for the Tauri bundle.
#
# Usage:
#   desktop/scripts/stage-runtime.sh [CORE] [WEBUI] [VERSION]
#
# Optional environment variables:
#   PA_STAGE_DEST       Override staging destination (default: desktop/runtime)
#   PA_SSH_PLUGIN       Path to pa-workspace-ssh binary (default: sibling of CORE)
#   PA_DEEPSEEK_PLUGIN  Path to pa-provider-deepseek binary (default: sibling of CORE)
#   PA_OPENAI_OAUTH_PLUGIN Path to pa-provider-openai-oauth binary (default: sibling of CORE)
#   PA_CODING_PLANS_PLUGIN Path to pa-provider-coding-plans binary (default: sibling of CORE)
#   PA_BROWSER_PLUGIN   Path to pa-browser binary (default: sibling of CORE)
#   PA_HELPER_X86_64    Path to linux/x86_64 pa-helper binary
#   PA_HELPER_AARCH64   Path to linux/aarch64 pa-helper binary
#
# Runtime binaries are never committed.
set -euo pipefail

script_dir=$(CDPATH= cd -P -- "$(dirname -- "${BASH_SOURCE[0]}")" >/dev/null 2>&1 && pwd)
desktop_dir=$(CDPATH= cd -P -- "$script_dir/.." >/dev/null 2>&1 && pwd)
repo_dir=$(CDPATH= cd -P -- "$desktop_dir/.." >/dev/null 2>&1 && pwd)

core=${1:-"$repo_dir/target/x86_64-unknown-linux-musl/release/progressive-agent"}
webui=${2:-"$repo_dir/target/x86_64-unknown-linux-musl/release/webui"}
if [[ -n "${3:-}" ]]; then
    version=$3
else
    version=$(git -C "$repo_dir" describe --tags --abbrev=0 2>/dev/null | sed 's/^v//' || true)
    if [[ -z "$version" ]]; then
        version=$(awk -F'"' '/^version = "/ { print $2; exit }' "$repo_dir/Cargo.toml")
    fi
fi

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

core_dir=$(CDPATH= cd -P -- "$(dirname -- "$core")" >/dev/null 2>&1 && pwd)
dest=${PA_STAGE_DEST:-"$desktop_dir/runtime"}
while [[ "$dest" == */ && "$dest" != "/" ]]; do
    dest=${dest%/}
done
if [[ -z "$dest" || "$dest" == "/" ]]; then
    printf 'error: unsafe staging destination: %s\n' "$dest" >&2
    exit 1
fi
dest_name=$(basename -- "$dest")
if [[ -z "$dest_name" || "$dest_name" == "/" || "$dest_name" == "." || "$dest_name" == ".." ]]; then
    printf 'error: unsafe staging destination: %s\n' "$dest" >&2
    exit 1
fi
if [[ -L "$dest" || ( -e "$dest" && ! -d "$dest" ) ]]; then
    printf 'error: staging destination is not a directory: %s\n' "$dest" >&2
    exit 1
fi

for required in "$repo_dir/LICENSE" "$repo_dir/THIRD_PARTY_NOTICES.md"; do
    if [[ ! -f "$required" ]]; then
        printf 'error: required runtime file is missing: %s\n' "$required" >&2
        exit 1
    fi
done

# Validate and resolve all optional inputs before touching the destination.
if [[ -n "${PA_SSH_PLUGIN:-}" && ( ! -f "$PA_SSH_PLUGIN" || ! -x "$PA_SSH_PLUGIN" ) ]]; then
    printf 'error: PA_SSH_PLUGIN is missing or not executable: %s\n' "$PA_SSH_PLUGIN" >&2
    exit 1
fi
if [[ -n "${PA_DEEPSEEK_PLUGIN:-}" && ( ! -f "$PA_DEEPSEEK_PLUGIN" || ! -x "$PA_DEEPSEEK_PLUGIN" ) ]]; then
    printf 'error: PA_DEEPSEEK_PLUGIN is missing or not executable: %s\n' "$PA_DEEPSEEK_PLUGIN" >&2
    exit 1
fi
if [[ -n "${PA_OPENAI_OAUTH_PLUGIN:-}" && ( ! -f "$PA_OPENAI_OAUTH_PLUGIN" || ! -x "$PA_OPENAI_OAUTH_PLUGIN" ) ]]; then
    printf 'error: PA_OPENAI_OAUTH_PLUGIN is missing or not executable: %s\n' "$PA_OPENAI_OAUTH_PLUGIN" >&2
    exit 1
fi
if [[ -n "${PA_CODING_PLANS_PLUGIN:-}" && ( ! -f "$PA_CODING_PLANS_PLUGIN" || ! -x "$PA_CODING_PLANS_PLUGIN" ) ]]; then
    printf 'error: PA_CODING_PLANS_PLUGIN is missing or not executable: %s\n' "$PA_CODING_PLANS_PLUGIN" >&2
    exit 1
fi
if [[ -n "${PA_BROWSER_PLUGIN:-}" && ( ! -f "$PA_BROWSER_PLUGIN" || ! -x "$PA_BROWSER_PLUGIN" ) ]]; then
    printf 'error: PA_BROWSER_PLUGIN is missing or not executable: %s\n' "$PA_BROWSER_PLUGIN" >&2
    exit 1
fi
if [[ -n "${PA_HELPER_X86_64:-}" && ! -f "$PA_HELPER_X86_64" ]]; then
    printf 'error: PA_HELPER_X86_64 is missing: %s\n' "$PA_HELPER_X86_64" >&2
    exit 1
fi
if [[ -n "${PA_HELPER_AARCH64:-}" && ! -f "$PA_HELPER_AARCH64" ]]; then
    printf 'error: PA_HELPER_AARCH64 is missing: %s\n' "$PA_HELPER_AARCH64" >&2
    exit 1
fi

no_fallback_helpers=${PA_STAGE_NO_FALLBACK_HELPERS:-0}
ssh_plugin=${PA_SSH_PLUGIN:-"$core_dir/pa-workspace-ssh"}
stage_ssh=0
if [[ -f "$ssh_plugin" && -x "$ssh_plugin" ]]; then
    if [[ ! -f "$repo_dir/plugins/ssh/plugin.json" ]]; then
        printf 'error: SSH plugin manifest is missing: %s\n' "$repo_dir/plugins/ssh/plugin.json" >&2
        exit 1
    fi
    stage_ssh=1
fi
deepseek_plugin=${PA_DEEPSEEK_PLUGIN:-"$core_dir/pa-provider-deepseek"}
openai_oauth_plugin=${PA_OPENAI_OAUTH_PLUGIN:-"$core_dir/pa-provider-openai-oauth"}
coding_plans_plugin=${PA_CODING_PLANS_PLUGIN:-"$core_dir/pa-provider-coding-plans"}
browser_plugin=${PA_BROWSER_PLUGIN:-"$core_dir/pa-browser"}
for plugin in deepseek openai-oauth coding-plans browser; do
    case "$plugin" in
        deepseek) binary="$deepseek_plugin" ;;
        openai-oauth) binary="$openai_oauth_plugin" ;;
        coding-plans) binary="$coding_plans_plugin" ;;
        browser) binary="$browser_plugin" ;;
    esac
    if [[ -f "$binary" && -x "$binary" && ! -f "$repo_dir/plugins/$plugin/plugin.json" ]]; then
        printf 'error: plugin manifest is missing: %s\n' "$repo_dir/plugins/$plugin/plugin.json" >&2
        exit 1
    fi
done

helper_x64=""
helper_arm64=""
if [[ "$stage_ssh" == "1" ]]; then
    if [[ "$no_fallback_helpers" == "1" ]]; then
        helper_x64=${PA_HELPER_X86_64:-}
        helper_arm64=${PA_HELPER_AARCH64:-}
    else
        helper_x64=${PA_HELPER_X86_64:-"$repo_dir/target/x86_64-unknown-linux-musl/release/pa-helper"}
        if [[ ! -f "$helper_x64" && -f "$core_dir/pa-helper" && "$(uname -m)" == "x86_64" ]]; then
            helper_x64="$core_dir/pa-helper"
        fi
        helper_arm64=${PA_HELPER_AARCH64:-"$repo_dir/target/aarch64-unknown-linux-musl/release/pa-helper"}
        if [[ ! -f "$helper_arm64" && -f "$core_dir/pa-helper" && "$(uname -m)" == "aarch64" ]]; then
            helper_arm64="$core_dir/pa-helper"
        fi
    fi
fi

# Clear stale staged plugins while keeping non-runtime files (e.g. README.md) intact.
if [[ -L "$dest/plugins" ]]; then
    printf 'error: staging plugins path is a symlink: %s\n' "$dest/plugins" >&2
    exit 1
fi
rm -rf -- "$dest/plugins"

install -d -m 0755 "$dest/plugins/webui"
install -m 0755 "$core" "$dest/progressive-agent"
install -m 0755 "$webui" "$dest/plugins/webui/webui"
install -m 0644 "$repo_dir/LICENSE" "$dest/LICENSE"
install -m 0644 "$repo_dir/THIRD_PARTY_NOTICES.md" "$dest/THIRD_PARTY_NOTICES.md"

staged_paths=("progressive-agent" "plugins/webui/webui")

# Optional preset SSH workspace plugin + multi-arch pa-helper assets (ADR-094).
if [[ "$stage_ssh" == "1" ]]; then
    install -d -m 0755 "$dest/plugins/ssh"
    install -m 0755 "$ssh_plugin" "$dest/plugins/ssh/pa-workspace-ssh"
    if command -v python3 >/dev/null 2>&1; then
        python3 - "$repo_dir/plugins/ssh/plugin.json" "$dest/plugins/ssh/plugin.json" "$version" <<'PY'
import json, sys
from pathlib import Path
src, dst, ver = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
data = json.loads(src.read_text(encoding="utf-8"))
data["version"] = ver
dst.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
PY
        chmod 0644 "$dest/plugins/ssh/plugin.json"
    else
        install -m 0644 "$repo_dir/plugins/ssh/plugin.json" "$dest/plugins/ssh/plugin.json"
    fi
    staged_paths+=("plugins/ssh/pa-workspace-ssh" "plugins/ssh/plugin.json")

    if [[ -n "$helper_x64" && -f "$helper_x64" ]]; then
        install -d -m 0755 "$dest/plugins/ssh/helpers/x86_64"
        install -m 0644 "$helper_x64" "$dest/plugins/ssh/helpers/x86_64/pa-helper"
        staged_paths+=("plugins/ssh/helpers/x86_64/pa-helper")
    fi

    if [[ -n "$helper_arm64" && -f "$helper_arm64" ]]; then
        install -d -m 0755 "$dest/plugins/ssh/helpers/aarch64"
        install -m 0644 "$helper_arm64" "$dest/plugins/ssh/helpers/aarch64/pa-helper"
        staged_paths+=("plugins/ssh/helpers/aarch64/pa-helper")
    fi
fi

stage_preset_plugin() {
    local name="$1" source="$2" command="$3"
    if [[ ! -f "$source" || ! -x "$source" ]]; then return 0; fi
    local dir="plugins/$name"
    install -d -m 0755 "$dest/$dir"
    install -m 0755 "$source" "$dest/$dir/$command"
    if command -v python3 >/dev/null 2>&1; then
        python3 - "$repo_dir/$dir/plugin.json" "$dest/$dir/plugin.json" "$version" <<'PY'
import json, sys
from pathlib import Path
src, dst, ver = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
data = json.loads(src.read_text(encoding="utf-8"))
data["version"] = ver
dst.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
PY
        chmod 0644 "$dest/$dir/plugin.json"
    else
        install -m 0644 "$repo_dir/$dir/plugin.json" "$dest/$dir/plugin.json"
    fi
    staged_paths+=("$dir/$command" "$dir/plugin.json")
}
stage_preset_plugin deepseek "$deepseek_plugin" pa-provider-deepseek
stage_preset_plugin openai-oauth "$openai_oauth_plugin" pa-provider-openai-oauth
stage_preset_plugin coding-plans "$coding_plans_plugin" pa-provider-coding-plans
stage_preset_plugin browser "$browser_plugin" pa-browser

tmp_manifest=$(mktemp "$dest/.runtime-manifest.json.XXXXXX")
cleanup() {
    rm -f -- "$tmp_manifest"
}
trap cleanup EXIT

staged_digests=()
{
    printf '{\n'
    printf '  "schema": 1,\n'
    printf '  "version": "%s",\n' "$version"
    printf '  "files": [\n'
    total=${#staged_paths[@]}
    for i in "${!staged_paths[@]}"; do
        rel=${staged_paths[$i]}
        digest=$(sha256sum "$dest/$rel" | awk '{ print $1 }')
        staged_digests[$i]=$digest
        comma=","
        if [[ $((i + 1)) -eq $total ]]; then
            comma=""
        fi
        printf '    {\n'
        printf '      "path": "%s",\n' "$rel"
        printf '      "sha256": "%s"\n' "$digest"
        printf '    }%s\n' "$comma"
    done
    printf '  ]\n'
    printf '}\n'
} >"$tmp_manifest"

chmod 0644 "$tmp_manifest"
mv -f -- "$tmp_manifest" "$dest/runtime-manifest.json"
trap - EXIT

printf 'staged runtime %s at %s (%d files)\n' "$version" "$dest" "${#staged_paths[@]}"
for i in "${!staged_paths[@]}"; do
    printf '  %-42s %s\n' "${staged_paths[$i]}" "${staged_digests[$i]}"
done
