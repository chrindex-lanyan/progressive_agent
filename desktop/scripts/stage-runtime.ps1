# Thin PowerShell entry point for staging Windows Desktop runtime binaries.
param(
    [Parameter(ValueFromRemainingArguments = $true)]
    [string[]]$ForwardArgs
)

$ErrorActionPreference = 'Stop'
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$pyScript = Join-Path $scriptDir 'stage-runtime.py'

python $pyScript @ForwardArgs
exit $LASTEXITCODE
