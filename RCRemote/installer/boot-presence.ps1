#Requires -Version 5.1
#Requires -RunAsAdministrator
<#
.SYNOPSIS
Provisions the optional RCRemote boot presence service.
.DESCRIPTION
Run from an elevated native Windows PowerShell or PowerShell session. Use an
RCRemote executable that supports --boot-presence-service and supply its
independently verified SHA-256. Use the Hub-issued rcr-boot- token for this
device. Omit -Token to enter it at a hidden prompt. For automation, pass a
SecureString obtained from a secret store in the same PowerShell session.

The Hub URL is an HTTPS origin, such as https://hub.example.com or
https://hub.example.com:8443. Use lowercase ASCII (punycode for IDNs) and
omit the trailing slash and default port.

Upgrade replaces the binary and retains the Hub configuration and the
service's running or stopped state. Uninstall removes the service and its
files from Program Files. The per-user setup and settings are independent.
.EXAMPLE
.\boot-presence.ps1 -ExePath .\rcr.exe -Sha256 $verifiedHash -HubUrl https://hub.example.com
.EXAMPLE
.\boot-presence.ps1 -Action Upgrade -ExePath .\rcr.exe -Sha256 $verifiedHash
.EXAMPLE
.\boot-presence.ps1 -Action Uninstall
#>
[CmdletBinding(PositionalBinding = $false)]
param(
    [ValidateSet('Install', 'Upgrade', 'Uninstall')]
    [string] $Action = 'Install',

    [string] $ExePath,

    [ValidatePattern('\A[0-9a-fA-F]{64}\z')]
    [string] $Sha256,

    [string] $HubUrl,

    [SecureString] $Token
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ($Action -ne 'Uninstall' -and (-not $ExePath -or -not $Sha256)) {
    throw 'Install and Upgrade require -ExePath and an explicit -Sha256.'
}
if ($Action -eq 'Install' -and -not $HubUrl) {
    throw 'Install requires -HubUrl.'
}
if ($Action -ne 'Install' -and ($PSBoundParameters.ContainsKey('HubUrl') -or $PSBoundParameters.ContainsKey('Token'))) {
    throw '-HubUrl and -Token are accepted on Install.'
}
if ($Action -eq 'Uninstall' -and ($PSBoundParameters.ContainsKey('ExePath') -or $PSBoundParameters.ContainsKey('Sha256'))) {
    throw 'Uninstall takes only -Action Uninstall.'
}
if ($env:OS -ne 'Windows_NT' -or
    ([Environment]::Is64BitOperatingSystem -and -not [Environment]::Is64BitProcess)) {
    throw 'Use a native PowerShell session on Windows.'
}

$serviceName = 'RCRemoteBootPresence'
$serviceAccount = 'NT AUTHORITY\LocalService'
$serviceKey = "HKLM:\SYSTEM\CurrentControlSet\Services\$serviceName"
$programFiles = [Environment]::GetFolderPath([Environment+SpecialFolder]::ProgramFiles)
$programFilesItem = Get-Item -LiteralPath $programFiles -Force
if (-not $programFilesItem.PSIsContainer -or
    ($programFilesItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
    throw 'The native Program Files folder must be a directory with no reparse point.'
}
$serviceDir = Join-Path $programFiles $serviceName
$installedExe = Join-Path $serviceDir 'rcr.exe'
$configPath = Join-Path $serviceDir 'boot-presence.json'
$stagedExe = Join-Path $serviceDir 'rcr.exe.new'
$previousExe = Join-Path $serviceDir 'rcr.exe.previous'
$imagePath = '"{0}" --boot-presence-service' -f $installedExe

# Built-in SIDs keep the ACLs independent of the Windows display language.
# O:BA makes Administrators the owner. D:P disables inherited permissions.
$aclSections = [Security.AccessControl.AccessControlSections]'Owner,Access'
$directoryAcl = [Security.AccessControl.DirectorySecurity]::new()
$directoryAcl.SetSecurityDescriptorSddlForm(
    'O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;;0x1200a9;;;LS)', $aclSections
)
$exeAcl = [Security.AccessControl.FileSecurity]::new()
$exeAcl.SetSecurityDescriptorSddlForm(
    'O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;LS)', $aclSections
)
$configAcl = [Security.AccessControl.FileSecurity]::new()
$configAcl.SetSecurityDescriptorSddlForm(
    'O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x120089;;;LS)', $aclSections
)

function Get-AclRules($Acl) {
    foreach ($rule in $Acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        '{0}/{1}/{2}/{3}/{4}/{5}' -f $rule.IdentityReference.Value, $rule.FileSystemRights,
            $rule.AccessControlType, $rule.InheritanceFlags, $rule.PropagationFlags, $rule.IsInherited
    }
}

function Assert-ProvisioningAcl($Item, $ExpectedAcl) {
    if ($Item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "Unexpected reparse point at '$($Item.FullName)'."
    }
    $actualAcl = Get-Acl -LiteralPath $Item.FullName
    $actualRules = (Get-AclRules $actualAcl | Sort-Object) -join ','
    $expectedRules = (Get-AclRules $ExpectedAcl | Sort-Object) -join ','
    if (-not $actualAcl.AreAccessRulesProtected -or $actualRules -cne $expectedRules -or
        $actualAcl.GetOwner([Security.Principal.SecurityIdentifier]).Value -ne 'S-1-5-32-544') {
        throw "Unexpected owner or permissions at '$($Item.FullName)'."
    }
}

function Get-ManagedDirectory {
    try {
        $directory = Get-Item -LiteralPath $serviceDir -Force -ErrorAction Stop
    }
    catch [System.Management.Automation.ItemNotFoundException] {
        return
    }
    if (-not $directory.PSIsContainer) {
        throw "Expected a service directory at '$serviceDir'."
    }
    Assert-ProvisioningAcl $directory $directoryAcl
    foreach ($item in Get-ChildItem -LiteralPath $serviceDir -Force) {
        if ($item.PSIsContainer -or $item.Name -notin @('rcr.exe', 'boot-presence.json', 'rcr.exe.new', 'rcr.exe.previous')) {
            throw "Unexpected item at '$($item.FullName)'."
        }
        $expected = $exeAcl
        if ($item.Name -eq 'boot-presence.json') {
            $expected = $configAcl
        }
        Assert-ProvisioningAcl $item $expected
    }
    return $directory
}

function New-ProtectedFile([string] $Path, [Security.AccessControl.FileSecurity] $Acl) {
    $rights = [Security.AccessControl.FileSystemRights]'Write,Synchronize'
    if ($PSVersionTable.PSEdition -eq 'Desktop') {
        return [IO.FileStream]::new($Path, 'CreateNew', $rights, 'None', 4096, 'None', $Acl)
    }
    return [IO.FileSystemAclExtensions]::Create([IO.FileInfo]::new($Path), 'CreateNew', $rights, 'None', 4096, 'None', $Acl)
}

function Copy-VerifiedExecutable($Source) {
    $inputFile = [IO.File]::Open($Source.FullName, 'Open', 'Read', 'Read')
    try {
        $outputFile = New-ProtectedFile $stagedExe $exeAcl
        try {
            $inputFile.CopyTo($outputFile)
            $outputFile.Flush($true)
        }
        finally {
            $outputFile.Dispose()
        }
    }
    finally {
        $inputFile.Dispose()
    }
    if ((Get-FileHash -LiteralPath $stagedExe -Algorithm SHA256).Hash -ne $Sha256) {
        throw 'The staged executable did not match the supplied SHA-256.'
    }
}

function Assert-HubOrigin {
    $uri = $null
    if (-not [Uri]::TryCreate($HubUrl, [UriKind]::Absolute, [ref] $uri) -or
        $uri.Scheme -cne 'https' -or $uri.Port -lt 1 -or
        $uri.HostNameType -notin @('Dns', 'IPv4', 'IPv6')) {
        throw 'Supply a canonical HTTPS Hub origin, for example https://hub.example.com.'
    }
    $hostName = $uri.IdnHost.ToLowerInvariant()
    if ($uri.HostNameType -eq 'IPv6') {
        $hostName = "[$hostName]"
    }
    $origin = "https://$hostName"
    if (-not $uri.IsDefaultPort) {
        $origin += ':' + $uri.Port.ToString([Globalization.CultureInfo]::InvariantCulture)
    }
    if ($HubUrl -cne $origin -or $hostName.EndsWith('.') -or
        $hostName -cnotmatch '\A[a-z0-9.:\[\]_-]+\z') {
        throw 'Supply a canonical HTTPS Hub origin with no credentials, path, query or fragment.'
    }
}

function Write-BootConfig([SecureString] $BootToken) {
    $secret = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($BootToken)
    $bytes = $null
    try {
        $plain = [Runtime.InteropServices.Marshal]::PtrToStringBSTR($secret)
        if ($plain -cnotmatch '\Arcr-boot-[0-9a-fA-F]{32}\z') {
            throw 'Use the dedicated rcr-boot- token issued for this device.'
        }
        # The validated origin and token alphabets contain no JSON escape characters.
        $json = '{{"hub_url":"{0}","token":"{1}"}}' -f $HubUrl, $plain
        $bytes = [Text.Encoding]::UTF8.GetBytes($json)
        $file = New-ProtectedFile $configPath $configAcl
        try {
            $file.Write($bytes, 0, $bytes.Length)
            $file.Flush($true)
        }
        finally {
            $file.Dispose()
        }
    }
    finally {
        if ($null -ne $bytes) {
            [Array]::Clear($bytes, 0, $bytes.Length)
        }
        [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($secret)
    }
}

function Get-BootService {
    Get-CimInstance -ClassName Win32_Service -Filter "Name='$serviceName'"
}

function Assert-BootService($Service) {
    if (-not $Service -or $Service.PathName -cne $imagePath -or $Service.StartName -ne $serviceAccount -or
        $Service.ServiceType -ne 'Own Process' -or $Service.DesktopInteract) {
        throw "Service '$serviceName' does not match the boot presence registration."
    }
}

function Invoke-BootServiceMethod($Service, [string] $Method, [uint32[]] $Allowed = @(0)) {
    $result = Invoke-CimMethod -InputObject $Service -MethodName $Method
    if ($result.ReturnValue -notin $Allowed) {
        throw "Windows service operation $Method failed with Win32_Service code $($result.ReturnValue)."
    }
}

function Wait-BootServiceState([string] $State) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        if ($State -eq 'Removed') {
            # Delete can return success while SCM still has open handles.
            if (-not (Test-Path -LiteralPath $serviceKey) -and -not (Get-BootService)) {
                return
            }
        }
        else {
            $current = Get-BootService
            if (-not $current) {
                throw "Service '$serviceName' disappeared while waiting for $State."
            }
            Assert-BootService $current
            if ($current.State -eq $State) {
                return
            }
            if ($State -eq 'Running' -and $current.State -eq 'Stopped') {
                throw "Service '$serviceName' stopped during startup (exit code $($current.ExitCode), service code $($current.ServiceSpecificExitCode))."
            }
        }
        Start-Sleep -Milliseconds 250
    } while ($timer.Elapsed.TotalSeconds -lt 30)
    throw "Timed out waiting for service '$serviceName' to reach $State."
}

function Start-BootService {
    $current = Get-BootService
    if (-not $current) {
        throw "Service '$serviceName' is missing."
    }
    Assert-BootService $current
    Invoke-BootServiceMethod $current 'StartService' @(0, 10)
    Wait-BootServiceState 'Running'
}

function Stop-BootService($Service) {
    if ($Service.State -ne 'Stopped') {
        if ($Service.State -ne 'Stop Pending') {
            Invoke-BootServiceMethod $Service 'StopService' @(0, 6)
        }
        Wait-BootServiceState 'Stopped'
    }
}

function Install-BootPresence {
    if ($service -or (Test-Path -LiteralPath $serviceKey)) {
        throw "Service '$serviceName' already exists or is pending deletion."
    }
    if ($directory -and (Get-ChildItem -LiteralPath $serviceDir -Force)) {
        throw 'Existing boot presence files were found. Run Uninstall before a new installation.'
    }
    Assert-HubOrigin
    $bootToken = $Token
    if ($null -eq $bootToken) {
        $bootToken = Read-Host -Prompt 'Boot presence token' -AsSecureString
    }

    if (-not $directory) {
        if ($PSVersionTable.PSEdition -eq 'Desktop') {
            [void] [IO.Directory]::CreateDirectory($serviceDir, $directoryAcl)
        }
        else {
            [void] [IO.FileSystemAclExtensions]::CreateDirectory($directoryAcl, $serviceDir)
        }
        [void] (Get-ManagedDirectory)
    }
    try {
        Copy-VerifiedExecutable $sourceExe
        Write-BootConfig $bootToken
        [IO.File]::Move($stagedExe, $installedExe)
        [void] (Get-ManagedDirectory)
        $result = Invoke-CimMethod -ClassName Win32_Service -MethodName Create -Arguments @{
            Name = $serviceName
            DisplayName = 'RCRemote Boot Presence'
            PathName = $imagePath
            ServiceType = [byte] 16 # SERVICE_WIN32_OWN_PROCESS
            ErrorControl = [byte] 1 # SERVICE_ERROR_NORMAL
            StartMode = 'Automatic'
            DesktopInteract = $false
            StartName = $serviceAccount
            StartPassword = ''
        }
        if ($result.ReturnValue -ne 0) {
            throw "Windows service creation failed with Win32_Service code $($result.ReturnValue)."
        }
        $created = Get-BootService
        Assert-BootService $created
        if ($created.StartMode -ne 'Auto') {
            throw "Service '$serviceName' was not registered for automatic start."
        }
        Start-BootService
    }
    catch {
        if (-not (Test-Path -LiteralPath $serviceKey) -and -not (Get-BootService)) {
            [IO.File]::Delete($stagedExe)
            [IO.File]::Delete($installedExe)
            [IO.File]::Delete($configPath)
        }
        throw
    }
    finally {
        if ($null -eq $Token -and $null -ne $bootToken) {
            $bootToken.Dispose()
        }
    }
    Write-Output "Installed and started $serviceName."
}

function Update-BootPresence {
    if (-not $service -or -not $directory -or -not [IO.File]::Exists($installedExe) -or
        -not [IO.File]::Exists($configPath)) {
        throw 'Upgrade requires an existing boot presence service, executable and configuration.'
    }
    if ($service.StartMode -ne 'Auto' -or $service.State -notin @('Running', 'Stopped')) {
        throw 'Upgrade requires an automatic service in a stable Running or Stopped state.'
    }
    if ([IO.File]::Exists($previousExe)) {
        throw "A previous upgrade left a rollback binary at '$previousExe'. Resolve it before retrying."
    }
    [IO.File]::Delete($stagedExe)
    $wasRunning = $service.State -eq 'Running'
    $stoppedForUpgrade = $false
    try {
        Copy-VerifiedExecutable $sourceExe
        Stop-BootService $service
        $stoppedForUpgrade = $true
        [IO.File]::Replace($stagedExe, $installedExe, $previousExe)
        [void] (Get-ManagedDirectory)
        if ($wasRunning) {
            Start-BootService
        }
    }
    catch {
        if ($stoppedForUpgrade) {
            try {
                if ([IO.File]::Exists($previousExe)) {
                    $current = Get-BootService
                    Assert-BootService $current
                    Stop-BootService $current
                    if ([IO.File]::Exists($installedExe)) {
                        [IO.File]::Replace($previousExe, $installedExe, [NullString]::Value)
                    }
                    else {
                        [IO.File]::Move($previousExe, $installedExe)
                    }
                    [void] (Get-ManagedDirectory)
                }
                if ($wasRunning) {
                    Start-BootService
                }
            }
            catch {
                Write-Warning "Upgrade rollback could not restore the previous running state. Check '$serviceDir' and the service status. $($_.Exception.Message)"
            }
        }
        throw
    }
    finally {
        [IO.File]::Delete($stagedExe)
    }
    [IO.File]::Delete($previousExe)
    Write-Output "Upgraded $serviceName."
}

function Uninstall-BootPresence {
    if ($service) {
        Stop-BootService $service
        $current = Get-BootService
        if ($current) {
            Assert-BootService $current
            Invoke-BootServiceMethod $current 'Delete' @(0, 16)
        }
    }
    Wait-BootServiceState 'Removed'
    if ($directory) {
        foreach ($path in @($stagedExe, $previousExe, $installedExe, $configPath)) {
            [IO.File]::Delete($path)
        }
        [IO.Directory]::Delete($serviceDir)
    }
    Write-Output "$serviceName is uninstalled."
}

$mutex = [Threading.Mutex]::new($false, 'Global\RCRemoteBootPresence.Provisioning')
$locked = $false
try {
    try {
        $locked = $mutex.WaitOne(0)
    }
    catch [Threading.AbandonedMutexException] {
        $locked = $true
    }
    if (-not $locked) {
        throw 'Another RCRemote boot presence provisioning operation is in progress.'
    }
    $service = Get-BootService
    if ($service) {
        Assert-BootService $service
    }
    $directory = Get-ManagedDirectory
    if ($Action -ne 'Uninstall') {
        $sourceExe = Get-Item -LiteralPath $ExePath -Force
        if ($sourceExe -isnot [IO.FileInfo]) {
            throw '-ExePath must identify an executable file.'
        }
    }
    switch ($Action) {
        'Install'   { Install-BootPresence }
        'Upgrade'   { Update-BootPresence }
        'Uninstall' { Uninstall-BootPresence }
    }
}
finally {
    if ($locked) {
        $mutex.ReleaseMutex()
    }
    $mutex.Dispose()
}
