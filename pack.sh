#!/usr/bin/env bash
# Thin entry point for the Linux release packager.
#
# On Linux this defaults to building both the WebUI release directory/.tar.gz
# archive and the Desktop AppImage (+ .sha256); use `--package webui` or
# `--package desktop` to build only one artifact. Other operating systems will
# be added later.
#
# Re-running with the same version and target replaces only the previous
# packaging outputs produced by this script after the new package is fully
# built and verified; a failed build leaves previous outputs untouched.
#
# This script is independent of the caller's working directory: it resolves its
# own location (including a symlinked entry point) and then execs the Python
# helper with the original arguments.
set -euo pipefail

script_path=${BASH_SOURCE[0]}
while [ -L "$script_path" ]; do
    link_dir=$(CDPATH= cd -P -- "$(dirname -- "$script_path")" >/dev/null 2>&1 && pwd)
    script_path=$(readlink -- "$script_path")
    case "$script_path" in
        /*) ;;
        *) script_path="$link_dir/$script_path" ;;
    esac
done

script_dir=$(CDPATH= cd -P -- "$(dirname -- "$script_path")" >/dev/null 2>&1 && pwd)
exec python3 "$script_dir/scripts/pack_release.py" "$@"
