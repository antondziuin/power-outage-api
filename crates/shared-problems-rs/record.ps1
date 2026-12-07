<#
.SYNOPSIS
Record shared-problems-rs with rust/harness/record_unit.ps1 in an environment without secrets.

.DESCRIPTION
`SharedProblemsHandler` adds the value of every environment variable whose name matches
`_SECRET_NAME` (app/shared_problems.py:32,131) to its secret values, and `format_problem` and
`redact` are recorded with those values as arguments. A bare record would write this machine's
tokens and keys into cases.jsonl. This script removes those variables from the environment the
record runs in (tests that need one set their own synthetic value), and fails and deletes the
recording when any removed value still appears in it.

.EXAMPLE
pwsh -NoProfile -File rust/shared-problems-rs/record.ps1
#>
$ErrorActionPreference = 'Stop'
$crate = $PSScriptRoot
$repo = (Resolve-Path (Join-Path $crate '..\..')).Path
$pattern = 'token|password|passwd|secret|api_?key|credential|authorization|connection_?string'
$removed = @(Get-ChildItem env: | Where-Object { $_.Name -match $pattern })
# Values shorter than 8 characters cannot be told apart from ordinary words in the cases.
$values = @($removed | ForEach-Object { $_.Value } | Where-Object { $_.Length -ge 8 })
$removed | ForEach-Object { Remove-Item "env:$($_.Name)" }
Write-Host "removed $($removed.Count) secret-named environment variable(s) for the record"

& pwsh -NoProfile -File (Join-Path $repo 'rust\harness\record_unit.ps1') 'rust/shared-problems-rs'
$code = $LASTEXITCODE

$outputs = @('cases.jsonl', 'test-inputs.jsonl', '.rust-anything\record-inputs.json', '.rust-anything\record-part.jsonl') |
    ForEach-Object { Join-Path $crate $_ } | Where-Object { Test-Path $_ }
foreach ($file in $outputs) {
    $text = [System.IO.File]::ReadAllText($file)
    foreach ($value in $values) {
        $escaped = (ConvertTo-Json $value -Compress).Trim('"')
        if ($text.Contains($value) -or $text.Contains($escaped)) {
            $outputs | ForEach-Object { Remove-Item $_ -Force }
            Write-Error "a secret of this machine's environment reached $file; the recording was deleted"
            exit 1
        }
    }
}
exit $code
