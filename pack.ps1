# Thin PowerShell entry point for the Windows x64 MSVC release packager.
#
# Defaults to building both the WebUI .zip archive and the Desktop portable .zip
# archive (+ .sha256 sidecars), automatically cross-compiling Linux musl
# pa-helper binaries when the rustup musl targets are installed.
# Pass `--linux-host <ssh-host>` (or set PA_LINUX_BUILD_HOST) to also build
# Linux WebUI .tar.gz + Desktop .AppImage on a Linux host over SSH and download
# the verified artifacts into the same output directory. Use `--linux-only` to
# run only the remote Linux build, `--package webui|desktop` to build one
# artifact, or `--desktop-bundle nsis` when cargo-tauri is installed.
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ForwardArgs
)

$ErrorActionPreference = 'Stop'
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$pyScript = Join-Path $scriptDir 'scripts\pack_windows.py'

python $pyScript @ForwardArgs
exit $LASTEXITCODE
