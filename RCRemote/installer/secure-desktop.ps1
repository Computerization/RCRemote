#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Mandatory)]
    [ValidateSet('Prepare', 'Install', 'Commit', 'Rollback', 'Uninstall')]
    [string] $Action,
    [ValidatePattern('\A(?:RCRemote|RCRemote-Test-[0-9a-f]{32})\z')]
    [string] $InstallName = 'RCRemote',
    [Parameter(Mandatory)]
    [ValidatePattern('\A(?:[0-9a-f]{4})+\z')]
    [string] $InstallDirHex,
    [string] $PayloadDir,
    [ValidatePattern('\A(?:[0-9a-f]{4})+\z')]
    [string] $AccountHex,
    [string] $UserSid
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$env:PSModulePath = Join-Path $PSHOME 'Modules'

function ConvertFrom-HexArgument([string] $Value) {
    -join $(for ($i = 0; $i -lt $Value.Length; $i += 4) {
        [char][Convert]::ToUInt16($Value.Substring($i, 4), 16)
    })
}

$serviceName = "${InstallName}SecureDesktop"
$app = ConvertFrom-HexArgument $InstallDirHex
if ($app -notmatch '\A[A-Za-z]:\\[^\\/:*?"<>|\x00-\x1f]+(?:\\[^\\/:*?"<>|\x00-\x1f]+)*\z' -or
    $app -match '[. ](?:\\|\z)' -or [IO.Path]::GetFullPath($app) -ne $app) {
    throw 'Expected an absolute local installation directory.'
}
$state = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) $serviceName
$desktop = Join-Path $app 'rcr.exe'
$serviceExe = Join-Path $state 'rcr-secure.exe'
$config = Join-Path $state 'secure-desktop.json'
$key = Join-Path $state 'secure-desktop.key'
$log = Join-Path $state 'secure-desktop.log'
$image = '"{0}" --secure-desktop-service' -f $serviceExe
$journal = Join-Path $state 'rollback'
$manifest = Join-Path $journal 'manifest.json'
$paths = @($desktop, (Join-Path $app 'rcr-updater.exe'), $serviceExe, $config, $key)
$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'
$firewallName = "$InstallName-host-udp-in"
$firewallGroup = "$InstallName Setup"

$sections = [Security.AccessControl.AccessControlSections]'Owner,Access'
$trusted = @('S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')
$privateDir = [Security.AccessControl.DirectorySecurity]::new()
$privateDir.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)', $sections)
$appDir = [Security.AccessControl.DirectorySecurity]::new()
$appDir.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;BU)', $sections)

function New-FileAcl([string] $Reader = '') {
    $acl = [Security.AccessControl.FileSecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)$Reader", $sections)
    $acl
}

function Assert-ProtectedItem([string] $Path, [int] $UnsafeRights = 0x500D0156, [switch] $File) {
    $item = Get-Item -LiteralPath $Path -Force
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
        ($File -and ($item.PSIsContainer -or $item.LinkType))) {
        throw "Unexpected link or file type: $Path"
    }
    $acl = Get-Acl -LiteralPath $Path
    $raw = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $raw.DiscretionaryAcl -or $raw.Owner.Value -notin $trusted) {
        throw "Untrusted owner or missing access control: $Path"
    }
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and
            -not ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) -and
            $rule.IdentityReference.Value -notin $trusted -and
            ([int]$rule.FileSystemRights -band $UnsafeRights)) {
            throw "Non-administrator can modify or replace: $Path"
        }
    }
}

function Initialize-Directory([string] $Path, $Acl) {
    $root = [IO.Path]::GetPathRoot($Path)
    if ($root -notmatch '\A[A-Za-z]:\\\z' -or [IO.DriveInfo]::new($root).DriveType -ne 'Fixed') {
        throw "Expected a local fixed disk: $Path"
    }
    # A volume root cannot itself be renamed or deleted. Still reject DELETE_CHILD,
    # WRITE_DAC and WRITE_OWNER there, and DELETE on every directory below it.
    Assert-ProtectedItem $root 0x100C0040
    $current = $root
    foreach ($part in $Path.Substring($root.Length).Split('\')) {
        $current = Join-Path $current $part
        if (-not (Test-Path -LiteralPath $current)) {
            # Create one level at a time and check it before traversing it.
            [IO.Directory]::CreateDirectory($current, $Acl) | Out-Null
        }
        if ($current -eq $Path) { Assert-ProtectedItem $current }
        else { Assert-ProtectedItem $current 0x100D0040 }
        if (-not [IO.Directory]::Exists($current)) { throw "Expected a directory: $current" }
    }
}

function Get-BridgeService {
    $service = Get-CimInstance Win32_Service -Filter "Name='$serviceName'"
    if ($service -and ($service.PathName -ne $image -or $service.StartName -ne 'LocalSystem' -or
        $service.ServiceType -ne 'Own Process')) {
        throw "Unexpected configuration for $serviceName."
    }
    if ($service -and $service.State -ne 'Stop Pending') {
        # Let sc.exe exit before selecting the SDDL line. Select-Object -First
        # on the native pipeline can stop sc.exe after it writes valid SDDL.
        $aclOutput = @(& $sc sdshow $serviceName)
        $aclExitCode = $LASTEXITCODE
        if ($aclExitCode -ne 0) { throw "Could not read ACL for $serviceName (sc.exe sdshow exit code $aclExitCode)." }
        $descriptor = $aclOutput | Where-Object { $_ -match '^\s*[ODGS]:' } | Select-Object -First 1
        if (-not $descriptor) { throw "Could not read ACL for $serviceName (sc.exe sdshow returned no SDDL)." }
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new($descriptor.Trim())
        if ($null -eq $raw.DiscretionaryAcl -or ($raw.Owner -and $raw.Owner.Value -notin $trusted)) {
            throw "Untrusted service security descriptor for $serviceName."
        }
        foreach ($ace in $raw.DiscretionaryAcl) {
            if ($ace -is [Security.AccessControl.QualifiedAce] -and
                $ace.AceQualifier -eq 'AccessAllowed' -and
                $ace.SecurityIdentifier.Value -notin $trusted -and ($ace.AccessMask -band 0x500D0002)) {
                throw "Non-administrator can reconfigure $serviceName."
            }
        }
    }
    $service
}

function Stop-BridgeService {
    $svc = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
    if ($svc -and $svc.Status -ne 'Stopped') {
        Stop-Service -InputObject $svc
        $svc.WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
    }
    if ($svc) { $svc.Dispose() }
}

function Remove-BridgeService {
    if (-not (Get-BridgeService)) { return }
    Stop-BridgeService
    & $sc delete $serviceName | Out-Null
    if ($LASTEXITCODE) { throw "Service deletion failed ($LASTEXITCODE)." }
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    while (Get-CimInstance Win32_Service -Filter "Name='$serviceName'") {
        if ([DateTime]::UtcNow -ge $deadline) { throw 'Service deletion timed out.' }
        Start-Sleep -Milliseconds 200
    }
}

function Add-BridgeService([string] $Startup = 'Automatic') {
    New-Service -Name $serviceName -BinaryPathName $image -StartupType $Startup `
        -DisplayName "$InstallName Secure Desktop Bridge" -Description 'RCRemote UAC secure desktop bridge' | Out-Null
}

function Start-BridgeService {
    Start-Service -Name $serviceName
    $svc = Get-Service -Name $serviceName
    try { $svc.WaitForStatus('Running', [TimeSpan]::FromSeconds(25)) } finally { $svc.Dispose() }
}

function Get-HostFirewallRule {
    $rule = Get-NetFirewallRule -PolicyStore PersistentStore -Name $firewallName -ErrorAction SilentlyContinue
    if ($rule) {
        $program = ($rule | Get-NetFirewallApplicationFilter).Program
        if ($rule.Group -ne $firewallGroup -or $program -ne $desktop -or
            $rule.Direction -ne 'Inbound' -or $rule.Action -ne 'Allow' -or
            ($rule | Get-NetFirewallPortFilter).Protocol -ne 'UDP') {
            throw "The firewall rule name $firewallName belongs to a different application."
        }
    }
    $rule
}

function Add-HostFirewallRule([string[]] $LocalPort = 'Any') {
    New-NetFirewallRule -PolicyStore PersistentStore -Name $firewallName -Group $firewallGroup `
        -DisplayName "$InstallName remote control (UDP inbound)" -Program $desktop `
        -Direction Inbound -Action Allow -Protocol UDP -LocalPort $LocalPort -Profile Any | Out-Null
}

function Remove-HostFirewallRule {
    $rule = Get-HostFirewallRule
    if ($rule) { $rule | Remove-NetFirewallRule }
}

function Publish-File([string] $Source, [string] $Destination, $Acl) {
    $temp = "$Destination.$([Guid]::NewGuid().ToString('N')).new"
    try {
        [IO.File]::Copy($Source, $temp, $false)
        Set-Acl -LiteralPath $temp -AclObject $Acl
        if ([IO.File]::Exists($Destination)) {
            [IO.File]::Replace($temp, $Destination, [NullString]::Value)
            # ReplaceFile preserves the old DACL where it can.
            Set-Acl -LiteralPath $Destination -AclObject $Acl
        } else {
            [IO.File]::Move($temp, $Destination)
        }
    } finally {
        if ([IO.File]::Exists($temp)) { [IO.File]::Delete($temp) }
    }
}

function Remove-Backup {
    if (-not [IO.Directory]::Exists($journal)) { return }
    # Rename before cleanup so interruption cannot leave a partially deleted active backup.
    $retired = Join-Path $state ("retired." + [Guid]::NewGuid().ToString('N'))
    [IO.Directory]::Move($journal, $retired)
    Get-ChildItem -LiteralPath $retired -File -Force | Remove-Item -Force -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $retired -Force -ErrorAction SilentlyContinue
}

function Save-Backup($Service) {
    [IO.Directory]::CreateDirectory($journal, $privateDir) | Out-Null
    $files = [ordered]@{}
    for ($i = 0; $i -lt $paths.Count; $i++) {
        if ([IO.File]::Exists($paths[$i])) {
            $files["$i"] = (Get-Acl -LiteralPath $paths[$i]).GetSecurityDescriptorSddlForm($sections)
            $copy = Join-Path $journal "$i.bak"
            [IO.File]::Copy($paths[$i], $copy, $false)
            Set-Acl -LiteralPath $copy -AclObject (New-FileAcl)
        }
    }
    $rule = Get-HostFirewallRule
    $data = @{
        client_path = $desktop
        files = $files
        registered = [bool]$Service
        running = ($Service -and $Service.State -eq 'Running')
        startup = $(if ($Service) { $Service.StartMode } else { 'Auto' })
        firewall = [bool]$rule
        firewall_local_ports = $(if ($rule) { ($rule | Get-NetFirewallPortFilter).LocalPort })
    }
    $temp = Join-Path $journal 'manifest.new'
    [IO.File]::WriteAllText($temp, ($data | ConvertTo-Json -Depth 4))
    Set-Acl -LiteralPath $temp -AclObject (New-FileAcl)
    [IO.File]::Move($temp, $manifest)
}

function Restore-Backup {
    if (-not [IO.Directory]::Exists($journal)) { return }
    Assert-ProtectedItem $journal
    if (-not [IO.File]::Exists($manifest)) {
        Remove-Backup
        return
    }
    Assert-ProtectedItem $manifest -File
    $backup = [IO.File]::ReadAllText($manifest) | ConvertFrom-Json
    # Journals created before directory selection always targeted Program Files.
    $saved = $backup.PSObject.Properties['client_path']
    $original = if ($saved) { $saved.Value } else {
        Join-Path ([Environment]::GetFolderPath('ProgramFiles')) "$InstallName\rcr.exe"
    }
    if ($original -ne $desktop) { throw "Pending rollback belongs to $original." }
    if ($backup.registered) { Stop-BridgeService } else { Remove-BridgeService }
    for ($i = 0; $i -lt $paths.Count; $i++) {
        $sddl = $backup.files.PSObject.Properties["$i"]
        if ($sddl) {
            $source = Join-Path $journal "$i.bak"
            Assert-ProtectedItem $source -File
            $acl = [Security.AccessControl.FileSecurity]::new()
            $acl.SetSecurityDescriptorSddlForm($sddl.Value, $sections)
            if ([IO.File]::Exists($paths[$i]) -and
                (Get-FileHash -LiteralPath $source).Hash -eq (Get-FileHash -LiteralPath $paths[$i]).Hash) {
                Set-Acl -LiteralPath $paths[$i] -AclObject $acl
            } else {
                Publish-File $source $paths[$i] $acl
            }
        } elseif ([IO.File]::Exists($paths[$i])) {
            [IO.File]::Delete($paths[$i])
        }
    }
    if ($backup.registered -and -not (Get-BridgeService)) {
        $startup = @{ Auto = 'Automatic'; Manual = 'Manual'; Disabled = 'Disabled' }
        Add-BridgeService $startup[$backup.startup]
    }
    if ($backup.running) { Start-BridgeService }
    if ($backup.firewall) {
        $rule = Get-HostFirewallRule
        $ports = $backup.PSObject.Properties['firewall_local_ports']
        if ($rule) {
            if ($ports) { $rule | Get-NetFirewallPortFilter | Set-NetFirewallPortFilter -LocalPort $ports.Value }
        } elseif ($ports) {
            Add-HostFirewallRule -LocalPort $ports.Value
        } else {
            Add-HostFirewallRule -LocalPort '9000-9010'
        }
    } else {
        Remove-HostFirewallRule
    }
    Remove-Backup
}

Initialize-Directory $state $privateDir
$lockPath = Join-Path $state 'setup.lock'
if (Test-Path -LiteralPath $lockPath) { Assert-ProtectedItem $lockPath -File }
$lock = [IO.FileStream]::new($lockPath, 'OpenOrCreate',
    [Security.AccessControl.FileSystemRights]'ReadData,WriteData', 'None', 4096, 'None', (New-FileAcl))
try {
    if ([IO.File]::Exists($config)) {
        Assert-ProtectedItem $config -File
        $enrollment = [IO.File]::ReadAllText($config) | ConvertFrom-Json
        if ($enrollment.client_path -ne $desktop) {
            throw "Existing deployment belongs to $($enrollment.client_path)."
        }
    }
    Initialize-Directory $app $appDir
    # Validate every existing managed path before any privileged replacement or deletion.
    $managed = $paths + @($log)
    $managed += @(Get-ChildItem -LiteralPath $app -Filter 'unins*' -Force | ForEach-Object FullName)
    foreach ($path in $managed) {
        if (Get-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue) {
            Assert-ProtectedItem $path -File
        }
    }
    $registered = Get-BridgeService
    switch ($Action) {
        'Prepare' {
            Restore-Backup
            if (-not [IO.File]::Exists($config) -and (Get-ChildItem -LiteralPath $app -Force | Select-Object -First 1)) {
                throw 'Choose an empty directory for a new RCRemote installation.'
            }
        }
        'Install' {
            if ([IO.Directory]::Exists($journal)) { throw 'A protected rollback is pending.' }
            if (-not $PayloadDir) { throw 'Setup did not provide a payload directory.' }
            $payload = @('rcr.exe', 'rcr-updater.exe') | ForEach-Object {
                Join-Path $PayloadDir $_
            }
            $deployment = if ([IO.File]::Exists($config)) {
                [IO.File]::ReadAllText($config) | ConvertFrom-Json
            }
            if ($deployment) {
                $UserSid = $deployment.user_sid
            } elseif (-not $UserSid -and $AccountHex) {
                $account = ConvertFrom-HexArgument $AccountHex
                $UserSid = [Security.Principal.NTAccount]::new($account).
                    Translate([Security.Principal.SecurityIdentifier]).Value
            }
            if (-not $UserSid -or $UserSid -notmatch '\AS-1-(?:5-21-(?:[0-9]+-){3}|12-1-(?:[0-9]+-){3})[0-9]+\z') {
                throw 'Setup needs an interactive Windows account or /RCRUSERSID for unattended enrollment.'
            }
            $UserSid = [Security.Principal.SecurityIdentifier]::new($UserSid).Value
            $reader = New-FileAcl "(A;;FR;;;${UserSid})"
            $public = New-FileAcl '(A;;FRFX;;;BU)'
            Save-Backup $registered
            try {
                Stop-BridgeService
                for ($i = 0; $i -lt $payload.Count; $i++) {
                    Publish-File $payload[$i] $paths[$i] $public
                }
                Publish-File $desktop $serviceExe (New-FileAcl)
                $next = Join-Path $journal 'config.new'
                [IO.File]::WriteAllText($next, (@{ client_path = $desktop; user_sid = $UserSid } | ConvertTo-Json -Compress))
                Publish-File $next $config $reader
                if (-not [IO.File]::Exists($key)) {
                    $bytes = [byte[]]::new(32)
                    $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
                    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
                    [IO.File]::WriteAllBytes($next, $bytes)
                    Publish-File $next $key $reader
                } elseif ((Get-Item -LiteralPath $key).Length -ne 32) {
                    throw 'The existing bridge key has an invalid length.'
                } else {
                    Set-Acl -LiteralPath $key -AclObject $reader
                }
                # Keep the publication directory itself protected from replacement.
                # The enrolled account may manage its child files but cannot change
                # this directory's ACL, owner, or delete/rename the directory.
                $prelogin = Join-Path $state 'prelogin'
                if (-not [IO.Directory]::Exists($prelogin)) {
                    [IO.Directory]::CreateDirectory($prelogin, $privateDir) | Out-Null
                }
                $existing = Get-Item -LiteralPath $prelogin -Force
                if (-not $existing.PSIsContainer -or ($existing.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                    throw 'Unexpected pre-login directory type.'
                }
                $existingAcl = Get-Acl -LiteralPath $prelogin
                $raw = [Security.AccessControl.RawSecurityDescriptor]::new($existingAcl.GetSecurityDescriptorBinaryForm(), 0)
                if ($raw.Owner.Value -notin $trusted) { throw 'Untrusted pre-login directory owner.' }
                $publish = [Security.AccessControl.DirectorySecurity]::new()
                $publish.SetSecurityDescriptorSddlForm("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x001201bf;;;${UserSid})(A;OICIIO;0x001301bf;;;${UserSid})", $sections)
                Set-Acl -LiteralPath $prelogin -AclObject $publish
                if (-not $registered) { Add-BridgeService }
                Start-BridgeService
                $rule = Get-HostFirewallRule
                if ($rule) {
                    $filter = $rule | Get-NetFirewallPortFilter
                    if ($filter.LocalPort -ne 'Any') {
                        $filter | Set-NetFirewallPortFilter -LocalPort Any
                    }
                } else {
                    Add-HostFirewallRule
                }
            } catch {
                $failure = $_
                Restore-Backup
                throw $failure
            }
        }
        'Commit' { Remove-Backup }
        'Rollback' { Restore-Backup }
        'Uninstall' {
            Restore-Backup
            $registered = Get-BridgeService
            Save-Backup $registered
            try {
                Stop-BridgeService
                foreach ($path in $paths) {
                    if ([IO.File]::Exists($path)) { [IO.File]::Delete($path) }
                }
                Remove-BridgeService
                if ([IO.File]::Exists($log)) { [IO.File]::Delete($log) }
                Remove-HostFirewallRule
                # Stop-BridgeService released the SWD handle. Never force removal
                # of a package used by another application or take over its INF.
                if ($InstallName -eq 'RCRemote') {
                    $key = 'HKLM:\SOFTWARE\RCRemote\VirtualDisplay'
                    if (Test-Path -LiteralPath $key) {
                        $owned = Get-ItemPropertyValue -LiteralPath $key -Name OwnedInf -ErrorAction SilentlyContinue
                        Remove-ItemProperty -LiteralPath $key -Name Mode -ErrorAction SilentlyContinue
                        if ($owned -match '\Aoem[0-9]+\.inf\z') {
                            $inf = Join-Path $env:SystemRoot "INF\$owned"
                            if ([IO.File]::Exists($inf) -and
                                (Get-FileHash -LiteralPath $inf -Algorithm SHA256).Hash -eq '2CB2BBF71A3174BC37E5E12BE245EB8B767B6B3AAC0AB2B36DA55CCC61F943B9') {
                                & "$env:SystemRoot\System32\pnputil.exe" /delete-driver $owned | Out-Null
                            }
                        }
                        Remove-ItemProperty -LiteralPath $key -Name OwnedInf -ErrorAction SilentlyContinue
                    }
                }
                # Remove only the known machine-scope credentials. Never recurse
                # through content writable by the enrolled account.
                $prelogin = Join-Path $state 'prelogin'
                $existing = Get-Item -LiteralPath $prelogin -Force -ErrorAction SilentlyContinue
                if ($existing) {
                    if (-not $existing.PSIsContainer -or ($existing.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
                        throw 'Unexpected pre-login directory type.'
                    }
                    $existingAcl = Get-Acl -LiteralPath $prelogin
                    $raw = [Security.AccessControl.RawSecurityDescriptor]::new($existingAcl.GetSecurityDescriptorBinaryForm(), 0)
                    if ($raw.Owner.Value -notin $trusted) { throw 'Untrusted pre-login directory owner.' }
                    foreach ($name in @('prelogin-profile.dpapi', 'prelogin-access.dpapi')) {
                        [IO.File]::Delete((Join-Path $prelogin $name))
                    }
                    Get-ChildItem -LiteralPath $prelogin -File -Force | Where-Object {
                        $_.Name -match '^prelogin-(profile|access)\.[A-Za-z0-9_-]+\.tmp$'
                    } | ForEach-Object { [IO.File]::Delete($_.FullName) }
                }
                Remove-Backup
            } catch {
                $failure = $_
                Restore-Backup
                throw $failure
            }
        }
    }
} finally {
    $lock.Dispose()
}
