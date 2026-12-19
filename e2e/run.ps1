# Sends per copy: host side (Python controller) and controller side (RustDesk controller here, host in
# a second session reached over loopback RDP, so the two have separate clipboards).
param([string] $Exe, [string] $Variant)
$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
$env:RD_PW = 'Rd' + [guid]::NewGuid().ToString('N').Substring(0, 12)
Write-Output "::add-mask::$env:RD_PW"
$utf8 = New-Object System.Text.UTF8Encoding($false)
function Write-Config($dir) {
    New-Item -ItemType Directory -Force $dir | Out-Null
    [IO.File]::WriteAllText("$dir\RustDesk.toml", "password = '$env:RD_PW'`n", $utf8)
    [IO.File]::WriteAllText("$dir\RustDesk2.toml", @"
[options]
direct-server = 'Y'
custom-rendezvous-server = '127.0.0.1'
verification-method = 'use-permanent-password'
approve-mode = 'password'
"@, $utf8)
}
function Wait-Listen {
    $deadline = (Get-Date).AddSeconds(120)
    while (-not (Get-NetTCPConnection -LocalPort 21118 -State Listen -ErrorAction SilentlyContinue)) {
        if ((Get-Date) -gt $deadline) { return $false }
        Start-Sleep 2
    }
    return $true
}
Write-Config "$env:APPDATA\RustDesk\config"
$all = @()

Write-Output '== baseline: the same copies with no RustDesk running'
$out = python e2e\dup_e2e.py baseline
$out | ForEach-Object { Write-Output $_ }
$all += $out

Write-Output '== host side: rustdesk --server here, Python controller'
$server = Start-Process $Exe -ArgumentList '--server' -PassThru
if (-not (Wait-Listen)) { Write-Output 'RustDesk did not open the direct access port'; exit 1 }
Start-Sleep 5
$out = python e2e\dup_e2e.py
$out | ForEach-Object { Write-Output $_ }
$all += $out
Write-Output "server still running: $(-not $server.HasExited)"
Get-Process rustdesk -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep 3

Write-Output '== installed host: --service as SYSTEM runs --server in this session, reads go through the CM'
$sysroot = 'C:\Windows\ServiceProfiles\LocalService\AppData\Roaming\RustDesk'
Write-Config "$sysroot\config"
sc.exe create RustDeskE2E binPath= "`"$Exe`" --service" start= demand | Out-Null
sc.exe start RustDeskE2E | Out-Null
if (-not (Wait-Listen)) { Write-Output 'service did not open the direct access port'; exit 1 }
Start-Sleep 5
$out = python e2e\dup_e2e.py service
$out | ForEach-Object { Write-Output $_ }
$all += $out
Get-CimInstance Win32_Process -Filter "Name='rustdesk.exe'" | ForEach-Object { "  rustdesk.exe pid=$($_.ProcessId) session=$($_.SessionId) $($_.CommandLine -replace [regex]::Escape($env:RD_PW), '***')" }
sc.exe stop RustDeskE2E | Out-Null
Start-Sleep 3
Get-Process rustdesk -ErrorAction SilentlyContinue | Stop-Process -Force
sc.exe delete RustDeskE2E | Out-Null
Start-Sleep 3

Write-Output '== controller side: host in a second session over loopback RDP, RustDesk controller here'
$ts = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services'
New-Item -Force $ts | Out-Null
Set-ItemProperty $ts fDisableClip 1
$cd = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\CredentialsDelegation'
foreach ($k in 'AllowSavedCredentialsWhenNTLMOnly', 'AllowSavedCredentials') {
    New-Item -Force "$cd\$k" | Out-Null
    Set-ItemProperty $cd $k 1
    Set-ItemProperty "$cd\$k" 1 'TERMSRV/*'
}
Set-ItemProperty $cd ConcatenateDefaults_AllowSavedNTLMOnly 1
Set-ItemProperty $cd ConcatenateDefaults_AllowSaved 1
Set-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp' fDisableClip 1
$tsc = 'HKCU:\Software\Microsoft\Terminal Server Client'
New-Item -Force $tsc | Out-Null
Set-ItemProperty $tsc AuthenticationLevelOverride 0
$user = 'e2ehost'
$upw = 'Aa1!' + [guid]::NewGuid().ToString('N')
Write-Output "::add-mask::$upw"
New-LocalUser -Name $user -Password (ConvertTo-SecureString $upw -AsPlainText -Force) -PasswordNeverExpires | Out-Null
Add-LocalGroupMember -Group 'Remote Desktop Users' -Member $user
Add-LocalGroupMember -Group Administrators -Member $user
$account = "$env:COMPUTERNAME\$user"
cmdkey "/generic:TERMSRV/127.0.0.2" "/user:$account" "/pass:$upw" | Out-Null
# No clipboard redirection: rdpclip and mstsc would otherwise copy each session's clipboard into
# the other one.
$rdp = "$env:RUNNER_TEMP\host.rdp"
[IO.File]::WriteAllText($rdp, "full address:s:127.0.0.2`r`nredirectclipboard:i:0`r`ndesktopwidth:i:1024`r`ndesktopheight:i:768`r`nprompt for credentials:i:0`r`nauthentication level:i:0`r`n", $utf8)
$mstsc = Start-Process mstsc.exe -ArgumentList $rdp -PassThru
$sid = $null
$deadline = (Get-Date).AddSeconds(120)
while (-not $sid -and (Get-Date) -lt $deadline) {
    Start-Sleep 3
    $e = Get-CimInstance Win32_Process -Filter "Name='explorer.exe'" | Where-Object { (Invoke-CimMethod -InputObject $_ -MethodName GetOwner).User -eq $user }
    if ($e) { $sid = @($e)[0].SessionId }
}
Write-Output "host session: $sid (runner session $((Get-Process -Id $PID).SessionId))"
if (-not $sid) { (query session 2>&1) | ForEach-Object { Write-Output $_ }; exit 1 }
Start-Sleep 5
Get-Process rdpclip -ErrorAction SilentlyContinue | ForEach-Object { Write-Output "rdpclip pid=$($_.Id) session=$($_.SessionId), stopping it"; $_ | Stop-Process -Force }
$share = 'C:\e2e'
New-Item -ItemType Directory -Force "$share\rd" | Out-Null
icacls $share /grant '*S-1-1-0:(OI)(CI)M' | Out-Null
Copy-Item (Join-Path (Split-Path $Exe) '*') "$share\rd\" -Recurse
Copy-Item e2e\cbmon.py $share\
Write-Config "C:\Users\$user\AppData\Roaming\RustDesk\config"
$py = (Get-Command python).Source
$prn = New-ScheduledTaskPrincipal -UserId $account -LogonType Interactive -RunLevel Limited
Register-ScheduledTask -TaskName 'e2e-host' -Principal $prn -Force -Action (New-ScheduledTaskAction -Execute "$share\rd\rustdesk.exe" -Argument '--server') | Out-Null
Register-ScheduledTask -TaskName 'e2e-mon' -Principal $prn -Force -Action (New-ScheduledTaskAction -Execute $py -Argument "$share\cbmon.py $share\cbmon-host.jsonl") | Out-Null
Start-ScheduledTask -TaskName 'e2e-mon'
Start-ScheduledTask -TaskName 'e2e-host'
if (-not (Wait-Listen)) { Write-Output 'host in the second session did not open the direct access port'; exit 1 }
Get-CimInstance Win32_Process -Filter "Name='rustdesk.exe' OR Name='python.exe'" | ForEach-Object { "  $($_.Name) pid=$($_.ProcessId) session=$($_.SessionId) $($_.CommandLine -replace [regex]::Escape($env:RD_PW), '***')" }
Start-Sleep 5
Write-Output '== controller side, no controller yet: the same copies here with mstsc and the host running'
$out = python e2e\dup_e2e.py controller-baseline "$share\cbmon-host.jsonl"
$out | ForEach-Object { Write-Output $_ }
$all += $out
$ctl = Start-Process $Exe -ArgumentList '--connect', '127.0.0.1', $env:RD_PW -PassThru
$deadline = (Get-Date).AddSeconds(90)
$up = $false
while (-not $up -and (Get-Date) -lt $deadline) {
    Start-Sleep 2
    $up = [bool](Get-NetTCPConnection -RemotePort 21118 -State Established -ErrorAction SilentlyContinue | Where-Object { $_.OwningProcess -eq $ctl.Id })
}
Write-Output "controller pid $($ctl.Id) connected: $up"
Start-Sleep 8
$out = python e2e\dup_e2e.py controller "$share\cbmon-host.jsonl"
$out | ForEach-Object { Write-Output $_ }
$all += $out
Write-Output "controller still running: $(-not $ctl.HasExited)"

@("### $Variant", '```') + ($all | Where-Object { $_ -match '^(baseline|session|service|controller|controller-baseline) ' }) + @('```') |
    Out-File -Append -Encoding utf8 $env:GITHUB_STEP_SUMMARY
foreach ($d in "$env:APPDATA\RustDesk\log", "$sysroot\log", "C:\Users\$user\AppData\Roaming\RustDesk\log") {
    Get-ChildItem -Recurse $d -Filter *.log -ErrorAction SilentlyContinue | ForEach-Object {
        "== $($_.FullName -replace [regex]::Escape($user), 'HOSTUSER')"
        Select-String -Path $_.FullName -Pattern 'clipboard|arboard' | Select-Object -Last 30 | ForEach-Object { $_.Line }
    }
}
Get-Process rustdesk, mstsc -ErrorAction SilentlyContinue | Stop-Process -Force
exit 0
