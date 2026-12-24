# Updates ONLY the explicitly installed candidate and its existing
# receiver app / scheduled task. Keeps rollback copies and the original pairing.
[CmdletBinding()]
param(
 [Parameter(Mandatory=$true)][string]$BinaryPath,
 [Parameter(Mandatory=$true)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedSha256,
 [Parameter(Mandatory=$true)][string]$WindowsAccount,
 [Parameter(Mandatory=$true)][string]$ExistingApplication,
 [Parameter(Mandatory=$true)][string]$TaskName,
 [Parameter(Mandatory=$true)][switch]$ApproveManualCandidate
)
$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'
$principal=[Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if(!$ApproveManualCandidate -or !$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)){throw 'Administrator approval required.'}
if((Get-CimInstance Win32_ComputerSystem).UserName -ne $WindowsAccount){throw 'Target console user does not match the authorized account.'}
$admin=[Security.Principal.SecurityIdentifier]::new('S-1-5-32-544');$system=[Security.Principal.SecurityIdentifier]::new('S-1-5-18')
$sid=([Security.Principal.NTAccount]::new($WindowsAccount)).Translate([Security.Principal.SecurityIdentifier]).Value
# The console account remains logged on during Win+L. Read the explicit WTS
# lock flag before accepting a worker; do not infer lock status from username.
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class MacWinConsoleState {
 [DllImport("kernel32.dll")] public static extern uint WTSGetActiveConsoleSessionId();
 [DllImport("wtsapi32.dll", CharSet=CharSet.Unicode)] static extern bool WTSQuerySessionInformationW(IntPtr server,uint id,int info,out IntPtr p,out uint length);
 [DllImport("wtsapi32.dll")] static extern void WTSFreeMemory(IntPtr p);
 public static int LockFlag(){
  if(!Environment.Is64BitProcess)return -1;
  uint id=WTSGetActiveConsoleSessionId(); if(id==0||id==UInt32.MaxValue)return -1;
  IntPtr p;uint len;if(!WTSQuerySessionInformationW(IntPtr.Zero,id,25,out p,out len)||p==IntPtr.Zero)return -1;
  try {
   // WTSINFOEXW / WTSINFOEX_LEVEL1_W on the supported x64 target.
   if(len<20||Marshal.ReadInt32(p,0)!=1||unchecked((uint)Marshal.ReadInt32(p,8))!=id||Marshal.ReadInt32(p,12)!=0)return -1;
   int flag=Marshal.ReadInt32(p,16);return (flag==0||flag==1)?flag:-1;
  }finally{WTSFreeMemory(p);}
 }
}
'@
if([MacWinConsoleState]::LockFlag() -lt 0){throw 'Unable to verify current console lock state.'}

$root=Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'MacWin-Prelogin'
$program=Join-Path $root 'MacWin.exe';$ownerFile=Join-Path $root 'owner.sid'
$name='MacWinPrelogin'; $service=Get-CimInstance Win32_Service -Filter "Name='$name'"
if(!$service -or $service.StartMode -notin @('Manual','Auto') -or $service.StartName -ne 'LocalSystem' -or $service.PathName -ne ('"{0}" --prelogin-service' -f $program)){throw 'Existing service does not match the explicitly installed candidate.'}
$task=Get-ScheduledTask -TaskName $TaskName
if(@($task.Actions).Count -ne 1 -or $task.Actions[0].Execute.Trim('"') -ne $ExistingApplication){throw 'Existing receiver scheduled task does not match.'}
foreach($path in @($root,$program,$ExistingApplication,$BinaryPath,(Join-Path $root 'device.json'))){$i=Get-Item -LiteralPath $path;if($i.Attributes -band [IO.FileAttributes]::ReparsePoint){throw 'Reparse point rejected.'}}
if((Get-FileHash -LiteralPath $BinaryPath -Algorithm SHA256).Hash -ne $ExpectedSha256){throw 'Source hash mismatch.'}
function PrivateFile([string]$path){
 $acl=[Security.AccessControl.FileSecurity]::new();$acl.SetAccessRuleProtection($true,$false);$acl.SetOwner($admin)
 foreach($s in @($admin,$system)){$acl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($s,[Security.AccessControl.FileSystemRights]::FullControl,[Security.AccessControl.AccessControlType]::Allow))}
 Set-Acl -LiteralPath $path -AclObject $acl
 $a=Get-Acl -LiteralPath $path;$r=@($a.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier]))
 if(!$a.AreAccessRulesProtected -or $a.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne $admin.Value -or $r.Count -ne 2){throw 'ACL verification failed.'}
 foreach($x in $r){if($x.IdentityReference.Value -notin @($admin.Value,$system.Value) -or $x.AccessControlType -ne 'Allow' -or $x.FileSystemRights -ne [Security.AccessControl.FileSystemRights]::FullControl){throw 'Unexpected ACL.'}}
}
function Stop-Receiver {
 Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
 Start-Sleep -Milliseconds 400
 Get-CimInstance Win32_Process | Where-Object {$_.ExecutablePath -eq $ExistingApplication} | ForEach-Object {Stop-Process -Id $_.ProcessId -ErrorAction SilentlyContinue}
 Start-Sleep -Milliseconds 400
 if(Get-CimInstance Win32_Process | Where-Object {$_.ExecutablePath -eq $ExistingApplication}){throw 'Receiver did not stop.'}
}
$stamp=Get-Date -Format 'yyyyMMddHHmmssfff';$serviceBackup="$program.previous-$stamp";$appBackup="$ExistingApplication.previous-$stamp"
$wasRunning=$service.State -eq 'Running';$hadOwner=Test-Path -LiteralPath $ownerFile
$oldOwner=if($hadOwner){$meta=Get-Item -LiteralPath $ownerFile;if($meta.Attributes -band [IO.FileAttributes]::ReparsePoint){throw 'Invalid owner file.'};[IO.File]::ReadAllBytes($ownerFile)}else{$null}
Copy-Item -LiteralPath $program -Destination $serviceBackup;PrivateFile $serviceBackup
Copy-Item -LiteralPath $ExistingApplication -Destination $appBackup
try {
 if($wasRunning){Stop-Service -Name $name}
 if((Get-Service $name).Status -ne 'Stopped'){throw 'Candidate service did not stop.'}
 Stop-Receiver
 Copy-Item -LiteralPath $BinaryPath -Destination $program -Force;PrivateFile $program
 [IO.File]::WriteAllText($ownerFile,$sid,[Text.Encoding]::ASCII);PrivateFile $ownerFile
 Copy-Item -LiteralPath $BinaryPath -Destination $ExistingApplication -Force
 foreach($f in @($program,$ExistingApplication)){if((Get-FileHash -LiteralPath $f -Algorithm SHA256).Hash -ne $ExpectedSha256){throw 'Installed hash mismatch.'}}
 Start-Service -Name $name;Start-Sleep -Seconds 2
 if((Get-Service $name).Status -ne 'Running'){throw 'Updated service did not stay running.'}
 $wrong=@(Get-CimInstance Win32_Process | Where-Object {$_.ExecutablePath -eq $program -and $_.SessionId -ne 0})
 if($wrong.Count){
  # A worker is expected for the explicitly authorized locked owner. If
  # unlock just happened, allow the brief service shutdown handoff only.
  if([MacWinConsoleState]::LockFlag() -ne 0){Start-Sleep -Milliseconds 800;$wrong=@(Get-CimInstance Win32_Process | Where-Object {$_.ExecutablePath -eq $program -and $_.SessionId -ne 0})}
  if($wrong.Count -and ([MacWinConsoleState]::LockFlag() -ne 0 -or @($wrong | Where-Object {$_.SessionId -ne [MacWinConsoleState]::WTSGetActiveConsoleSessionId()}).Count)){throw 'Unexpected privileged worker outside the verified locked console.'}
 }
 Start-ScheduledTask -TaskName $TaskName
 $deadline=(Get-Date).AddSeconds(15)
 do {Start-Sleep -Milliseconds 500;$receiver=@(Get-CimInstance Win32_Process | Where-Object {$_.ExecutablePath -eq $ExistingApplication -and $_.SessionId -ne 0})} while(!$receiver.Count -and (Get-Date) -lt $deadline)
 if(!$receiver.Count){throw 'Updated receiver did not start.'}
 [PSCustomObject]@{Service=(Get-Service $name).Status; StartMode=(Get-CimInstance Win32_Service -Filter "Name='$name'").StartMode; ReceiverProcesses=$receiver.Count; LockScreenOwnerConfigured=$true; ServiceBackup=$serviceBackup; AppBackup=$appBackup}
} catch {
 $original=$_
 Stop-Service -Name $name -ErrorAction SilentlyContinue
 Stop-Receiver
 Copy-Item -LiteralPath $serviceBackup -Destination $program -Force;PrivateFile $program
 if($hadOwner){[IO.File]::WriteAllBytes($ownerFile,$oldOwner);PrivateFile $ownerFile}else{Remove-Item -LiteralPath $ownerFile -Force -ErrorAction SilentlyContinue}
 Copy-Item -LiteralPath $appBackup -Destination $ExistingApplication -Force
 if($wasRunning){Start-Service -Name $name}
 Start-ScheduledTask -TaskName $TaskName
 throw $original
}
