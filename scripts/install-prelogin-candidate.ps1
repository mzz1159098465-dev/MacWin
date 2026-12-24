# Administrator-only MANUAL candidate installation. Never changes the regular
# MacWin app, login task, credentials or Windows security policies. The caller
# supplies a trusted build hash and explicitly authorizes the existing peer.
[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)][string]$BinaryPath,
    [Parameter(Mandatory=$true)][ValidatePattern('^[0-9a-fA-F]{64}$')][string]$ExpectedSha256,
    [Parameter(Mandatory=$true)][string]$ConfigPath,
    [Parameter(Mandatory=$true)][string]$PeerIP,
    [Parameter(Mandatory=$true)][string]$LocalIP,
    [Parameter(Mandatory=$true)][switch]$ApproveManualCandidate,
    [string]$WindowsAccount
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$name = 'MacWinPrelogin'
$rule = 'MacWinPreloginCandidate'
$root = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'MacWin-Prelogin'
$binary = Join-Path $root 'MacWin.exe'
$config = Join-Path $root 'device.json'
$ownerSidFile = Join-Path $root 'owner.sid'
$admin = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-544')
$system = [Security.Principal.SecurityIdentifier]::new('S-1-5-18')
$principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
if (!$ApproveManualCandidate -or !$principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { throw 'Explicit administrator approval required.' }
if ((Test-Path -LiteralPath $root) -or (Get-Service -Name $name -ErrorAction SilentlyContinue) -or (Get-NetFirewallRule -Name $rule -ErrorAction SilentlyContinue)) { throw 'Existing candidate detected. Stop and review rather than overwrite.' }
function PrivateIPv4([string]$text) {
    $addr=[Net.IPAddress]::Parse($text)
    if($addr.AddressFamily -ne [Net.Sockets.AddressFamily]::InterNetwork -or "$addr" -ne $text) { throw 'A canonical IPv4 address is required.' }
    $b=$addr.GetAddressBytes()
    if(!($b[0] -eq 10 -or ($b[0] -eq 172 -and $b[1] -ge 16 -and $b[1] -le 31) -or ($b[0] -eq 192 -and $b[1] -eq 168))) { throw 'Only private IPv4 addresses are allowed.' }
}
PrivateIPv4 $PeerIP
PrivateIPv4 $LocalIP
if (!(Get-NetIPAddress -AddressFamily IPv4 -IPAddress $LocalIP -ErrorAction SilentlyContinue)) { throw 'The specified local IPv4 address is not assigned to this machine.' }
if ($PeerIP -eq $LocalIP) { throw 'Peer cannot be the local address.' }
foreach ($path in @($BinaryPath,$ConfigPath)) {
    $item=Get-Item -LiteralPath $path
    if($item.PSIsContainer -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { throw 'Source must be a regular file.' }
}
if((Get-FileHash -LiteralPath $BinaryPath -Algorithm SHA256).Hash -ne $ExpectedSha256) { throw 'Source binary does not match the trusted SHA-256.' }
if ((Get-Item -LiteralPath $ConfigPath).Length -gt 16384) { throw 'Unexpected configuration size.' }
$bytes = [IO.File]::ReadAllBytes($ConfigPath)
$d=[Text.Encoding]::UTF8.GetString($bytes) | ConvertFrom-Json
if($d.client -ne $false -or $d.auto -ne $true -or $d.input -ne $true -or !$d.peer -or $d.peer.ip -ne $PeerIP -or $d.peer.key.Count -ne 32) { throw 'The existing receiver pairing does not match the explicitly authorized peer.' }
$ownerSid=$null
if($WindowsAccount){
    $console=(Get-CimInstance Win32_ComputerSystem).UserName
    if(!$console -or $console -ne $WindowsAccount){throw 'Lock-screen owner must be the explicitly authorized current console account.'}
    $ownerSid=([Security.Principal.NTAccount]::new($WindowsAccount)).Translate([Security.Principal.SecurityIdentifier]).Value
}
function Set-PrivateAcl([string]$path,[bool]$directory) {
    if($directory) { $acl=[Security.AccessControl.DirectorySecurity]::new() } else { $acl=[Security.AccessControl.FileSecurity]::new() }
    $acl.SetAccessRuleProtection($true,$false)
    $acl.SetOwner($admin)
    $inherit = if($directory){[Security.AccessControl.InheritanceFlags]'ContainerInherit,ObjectInherit'}else{[Security.AccessControl.InheritanceFlags]::None}
    foreach($sid in @($admin,$system)) {
        $entry=[Security.AccessControl.FileSystemAccessRule]::new($sid,[Security.AccessControl.FileSystemRights]::FullControl,$inherit,[Security.AccessControl.PropagationFlags]::None,[Security.AccessControl.AccessControlType]::Allow)
        $acl.AddAccessRule($entry)
    }
    Set-Acl -LiteralPath $path -AclObject $acl
    $actual=Get-Acl -LiteralPath $path
    if(!$actual.AreAccessRulesProtected -or $actual.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne $admin.Value){ throw 'Owner or protected ACL verification failed.' }
    $rules=@($actual.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier]))
    if($rules.Count -ne 2){throw 'Unexpected ACL entries.'}
    foreach($r in $rules){
        if($r.IdentityReference.Value -notin @($admin.Value,$system.Value) -or $r.AccessControlType -ne 'Allow' -or $r.FileSystemRights -ne [Security.AccessControl.FileSystemRights]::FullControl){throw 'Unexpected file permissions.'}
    }
}
$created=$false; $createdRule=$false; $createdService=$false
try {
    # Program Files is already protected against ordinary user writes. Tighten
    # the new empty directory before writing any binary or pairing material.
    $null=New-Item -ItemType Directory -Path $root
    $created=$true
    Set-PrivateAcl $root $true
    Copy-Item -LiteralPath $BinaryPath -Destination $binary
    Set-PrivateAcl $binary $false
    if((Get-FileHash -LiteralPath $binary -Algorithm SHA256).Hash -ne $ExpectedSha256){throw 'Installed binary hash mismatch.'}
    [IO.File]::WriteAllBytes($config,$bytes)
    Set-PrivateAcl $config $false
    if($ownerSid){[IO.File]::WriteAllText($ownerSidFile,$ownerSid,[Text.Encoding]::ASCII);Set-PrivateAcl $ownerSidFile $false}
    [Array]::Clear($bytes,0,$bytes.Length)
    $d=$null
    # No broad firewall change: this binary and these two TCP ports, one
    # paired source IP and one destination IP only, even on a Public profile.
    $null=New-NetFirewallRule -Name $rule -DisplayName 'MacWin prelogin candidate (paired peer only)' -Direction Inbound -Action Allow -Protocol TCP -LocalPort 47831,47832 -LocalAddress $LocalIP -RemoteAddress $PeerIP -Program $binary -Profile Any
    $createdRule=$true
    $null=New-Service -Name $name -BinaryPathName ('"{0}" --prelogin-service' -f $binary) -DisplayName 'MacWin Prelogin (manual candidate)' -StartupType Manual
    $createdService=$true
    # Do NOT start or set automatic here. A separate acceptance step controls
    # startup while a recovery keyboard/management channel is available.
    Get-CimInstance Win32_Service -Filter "Name='$name'" | Select-Object Name,State,StartMode,StartName,PathName
} catch {
    if($createdService) { & sc.exe delete $name | Out-Null }
    if($createdRule) { Remove-NetFirewallRule -Name $rule -ErrorAction SilentlyContinue }
    if($created) { Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue }
    throw
}
