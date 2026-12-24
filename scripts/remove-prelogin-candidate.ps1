# Removes ONLY MacWin's explicitly installed candidate service and its machine
# pairing. Keeps the ordinary desktop app and its own pairing/task settings.
[CmdletBinding()]
param([Parameter(Mandatory=$true)][switch]$ApproveRemoval)
$ErrorActionPreference='Stop';$ProgressPreference='SilentlyContinue'
$p=[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if(!$ApproveRemoval -or !$p.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'Explicit administrator approval required.'}
$root=Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'MacWin-Prelogin';$binary=Join-Path $root 'MacWin.exe'
$name='MacWinPrelogin';$rule='MacWinPreloginCandidate';$s=Get-CimInstance Win32_Service -Filter "Name='$name'"
if(!$s -or $s.PathName -ne ('"{0}" --prelogin-service' -f $binary) -or $s.StartName -ne 'LocalSystem'){throw 'Service absent or not the expected candidate. Review manually; nothing removed.'}
$dir=Get-Item -LiteralPath $root
if(!$dir.PSIsContainer -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)){throw 'Unexpected installation directory.'}
foreach($i in (Get-ChildItem -LiteralPath $root -Force)){
    if($i.PSIsContainer -or ($i.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $i.Name -notmatch '^(MacWin\.exe(\.previous-\d+)?|device\.json|owner\.sid|status\.log)$'){throw 'Unexpected files in candidate directory; review before removal.'}
}
$fw=Get-NetFirewallRule -Name $rule -ErrorAction SilentlyContinue
if($fw -and ($fw | Get-NetFirewallApplicationFilter).Program -ne $binary){throw 'Firewall rule does not match the candidate executable.'}
Stop-Service -Name $name
if((Get-Service -Name $name).Status -ne 'Stopped'){throw 'Service did not stop; nothing deleted.'}
if(Get-CimInstance Win32_Process | Where-Object {$_.ExecutablePath -eq $binary}){throw 'Candidate service worker still exists. Review before deleting files.'}
& sc.exe delete $name | Out-Null
if($LASTEXITCODE -ne 0){throw 'Could not remove service registration.'}
if($fw){Remove-NetFirewallRule -Name $rule}
if(Get-CimInstance Win32_Service -Filter "Name='$name'" -ErrorAction SilentlyContinue){throw 'Service is pending removal; retry directory cleanup after service registration disappears.'}
Remove-Item -LiteralPath $root -Recurse -Force
Write-Output 'Removed candidate service, its firewall rule, and its machine pairing. Ordinary MacWin remains.'
