# Thin PowerShell entry point for the Windows x64 MSVC release packager.
#
# Defaults to building both the WebUI .zip archive and the Desktop portable .zip
# archive (+ .sha256 sidecars). Use `--package webui` or `--package desktop`
# (and `--desktop-bundle nsis` when cargo-tauri is installed).
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ForwardArgs
)

$ErrorActionPreference = 'Stop'
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$pyScript = Join-Path $scriptDir 'scripts\pack_windows.py'

python $pyScript @ForwardArgs
exit $LASTEXITCODE
