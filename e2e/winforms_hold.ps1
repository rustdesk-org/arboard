# WinForms Clipboard.SetText, then stays alive (so OLE's clipboard window keeps owning the clipboard)
# until the caller has made its own write.
param([int] $Seed = 1, [int] $StayMs = 2000)
Add-Type -AssemblyName System.Windows.Forms
try { [System.Windows.Forms.Clipboard]::SetText("ole text $Seed"); $r = 'ole ok' } catch { $r = "ole error: $($_.Exception.Message)" }
[Console]::Out.WriteLine($r)
[Console]::Out.Flush()
Start-Sleep -Milliseconds $StayMs
