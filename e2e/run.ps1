# Duplicate-send reproduction and image regression against `rustdesk.exe --server` (direct IP).
param([string] $Exe, [string] $Variant)
$ErrorActionPreference = 'Continue'
$env:RD_PW = 'Rd' + [guid]::NewGuid().ToString('N').Substring(0, 12)
Write-Output "::add-mask::$env:RD_PW"
$cfg = "$env:APPDATA\RustDesk\config"
New-Item -ItemType Directory -Force $cfg | Out-Null
$utf8 = New-Object System.Text.UTF8Encoding($false)
[IO.File]::WriteAllText("$cfg\RustDesk.toml", "password = '$env:RD_PW'`n", $utf8)
[IO.File]::WriteAllText("$cfg\RustDesk2.toml", @"
[options]
direct-server = 'Y'
custom-rendezvous-server = '127.0.0.1'
verification-method = 'use-permanent-password'
approve-mode = 'password'
"@, $utf8)

Write-Output '== baseline: the same copies with no RustDesk running'
$base = python e2e\dup_e2e.py baseline
$base | ForEach-Object { Write-Output $_ }

$server = Start-Process $Exe -ArgumentList '--server' -PassThru
$deadline = (Get-Date).AddSeconds(120)
while (-not (Get-NetTCPConnection -LocalPort 21118 -State Listen -ErrorAction SilentlyContinue)) {
    if ((Get-Date) -gt $deadline) { Write-Output 'RustDesk did not open the direct access port'; exit 1 }
    Start-Sleep 2
}
Start-Sleep 5
Write-Output '== session: sends per copy'
$dup = python e2e\dup_e2e.py
$rc1 = $LASTEXITCODE
$dup | ForEach-Object { Write-Output $_ }
Start-Sleep 3
Write-Output '== session: image sources (regression)'
$img = python e2e\clip_e2e.py
$rc2 = $LASTEXITCODE
$img | ForEach-Object { Write-Output $_ }
Write-Output "server still running: $(-not $server.HasExited)"

$lines = @("### $Variant", '```') + ($base + $dup + $img | Where-Object { $_ -match '^(baseline|session) |^[a-z0-9]+: controller=' }) + @('```')
$lines | Out-File -Append -Encoding utf8 $env:GITHUB_STEP_SUMMARY
Get-ChildItem -Recurse "$env:APPDATA\RustDesk\log" -Filter *.log -ErrorAction SilentlyContinue | ForEach-Object {
    "== $($_.Name)"
    Select-String -Path $_.FullName -Pattern 'clipboard|arboard' | Select-Object -Last 40 | ForEach-Object { $_.Line }
}
Get-Process rustdesk -ErrorAction SilentlyContinue | Stop-Process -Force
if ($rc1 -ne 0) { exit $rc1 }
exit $rc2
