# An OLE copy (WinForms SetText), then, while RustDesk may still be waiting for it to settle, a
# direct Win32 write that takes the clipboard over and keeps it open for a while before closing.
param([int] $Seed = 1, [int] $GapMs = 50, [int] $HoldMs = 500)
Add-Type -AssemblyName System.Windows.Forms
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class W {
    [DllImport("user32.dll", SetLastError = true)] public static extern bool OpenClipboard(IntPtr h);
    [DllImport("user32.dll")] public static extern bool EmptyClipboard();
    [DllImport("user32.dll")] public static extern IntPtr SetClipboardData(uint f, IntPtr h);
    [DllImport("user32.dll")] public static extern bool CloseClipboard();
    [DllImport("kernel32.dll")] public static extern IntPtr GlobalAlloc(uint f, UIntPtr n);
    [DllImport("kernel32.dll")] public static extern IntPtr GlobalLock(IntPtr h);
    [DllImport("kernel32.dll")] public static extern bool GlobalUnlock(IntPtr h);
}
"@
$log = @()
try { [System.Windows.Forms.Clipboard]::SetText("ole text $Seed"); $log += 'ole ok' } catch { $log += "ole error: $($_.Exception.Message)" }
Start-Sleep -Milliseconds $GapMs
$opened = $false
for ($i = 0; $i -lt 100 -and -not $opened; $i++) { $opened = [W]::OpenClipboard([IntPtr]::Zero); if (-not $opened) { Start-Sleep -Milliseconds 10 } }
if (-not $opened) { $log += 'direct open failed'; $log -join '; '; exit }
[W]::EmptyClipboard() | Out-Null
$b = [Text.Encoding]::Unicode.GetBytes("direct held text $Seed`0")
$h = [W]::GlobalAlloc(2, [UIntPtr][uint32]$b.Length)
$p = [W]::GlobalLock($h)
[Runtime.InteropServices.Marshal]::Copy($b, 0, $p, $b.Length)
[W]::GlobalUnlock($h) | Out-Null
[W]::SetClipboardData(13, $h) | Out-Null
Start-Sleep -Milliseconds $HoldMs
[W]::CloseClipboard() | Out-Null
$log += 'direct ok'
$log -join '; '
