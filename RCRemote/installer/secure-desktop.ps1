#Requires -Version 5.1
#Requires -RunAsAdministrator
<#
.SYNOPSIS
安装 / 卸载 RCRemote 的 UAC 安全桌面桥接服务（RCRemoteSecureDesktop）。
.DESCRIPTION
由 GUI 内的「安全桌面」设置页通过一次系统提权确认调用，也可手工运行。
Install：在 %ProgramData%\RCRemoteSecureDesktop 写入随机密钥与配置，允许登记的
SID 只读访问，把受保护的 GUI 可执行文件复制到该目录并以 --secure-desktop-service 注册为
LocalSystem 自启动服务。Uninstall：停止并删除服务、删除受保护副本与密钥配置。
.EXAMPLE
.\secure-desktop.ps1 -Action Install -ClientPath C:\path\rcr.exe -UserSid S-1-5-21-...
.EXAMPLE
.\secure-desktop.ps1 -Action Uninstall
#>
[CmdletBinding(PositionalBinding = $false)]
param(
    [ValidateSet('Install', 'Uninstall')]
    [string] $Action = 'Install',

    [string] $ClientPath,

    [string] $UserSid
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$env:PSModulePath = Join-Path $PSHOME 'Modules'

if ($env:OS -ne 'Windows_NT') { throw '仅支持 Windows。' }
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw '需要本机管理员授权。'
}
if ($Action -eq 'Install') {
    if (-not $ClientPath) { throw 'Install 需要 -ClientPath（GUI 可执行文件完整路径）。' }
    if (-not (Test-Path -LiteralPath $ClientPath -PathType Leaf)) {
        throw "找不到 GUI 可执行文件：$ClientPath"
    }
    if ($UserSid -notmatch '\AS-1-5-21-(?:[0-9]+-){3}[0-9]+\z') {
        throw "用户 SID 格式非法：$UserSid"
    }
    $UserSid = [Security.Principal.SecurityIdentifier]::new($UserSid).Value
}

$serviceName = 'RCRemoteSecureDesktop'
$dataDir = Join-Path ([Environment]::GetFolderPath([Environment+SpecialFolder]::CommonApplicationData)) 'RCRemoteSecureDesktop'
$keyPath = Join-Path $dataDir 'secure-desktop.key'
$configPath = Join-Path $dataDir 'secure-desktop.json'
$logPath = Join-Path $dataDir 'secure-desktop.log'
$serviceExe = Join-Path $dataDir 'rcr-secure.exe'
$imagePath = '"{0}" --secure-desktop-service' -f $serviceExe

# 内置 SID，避免依赖显示语言；D:P 关闭继承。
$aclSections = [Security.AccessControl.AccessControlSections]'Owner,Access'
$dirAcl = [Security.AccessControl.DirectorySecurity]::new()
$dirAcl.SetSecurityDescriptorSddlForm('O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)', $aclSections)
$adminOnlyAcl = [Security.AccessControl.FileSecurity]::new()
$adminOnlyAcl.SetSecurityDescriptorSddlForm('O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)', $aclSections)
$trustedOwners = @('S-1-5-18', 'S-1-5-32-544', 'S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464')

function Assert-ProtectedItem($Path, [int] $UnsafeRights = 0x500D0156) {
    $item = Get-Item -LiteralPath $Path -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "拒绝重解析点：$Path"
    }
    $acl = Get-Acl -LiteralPath $Path
    $raw = [Security.AccessControl.RawSecurityDescriptor]::new($acl.GetSecurityDescriptorBinaryForm(), 0)
    if ($null -eq $raw.DiscretionaryAcl) { throw "路径缺少访问控制列表：$Path" }
    if ($acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $trustedOwners) {
        throw "路径必须由管理员、SYSTEM 或 TrustedInstaller 所有：$Path"
    }
    foreach ($rule in $acl.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier])) {
        if ($rule.AccessControlType -eq 'Allow' -and
            -not ($rule.PropagationFlags -band [Security.AccessControl.PropagationFlags]::InheritOnly) -and
            $rule.IdentityReference.Value -notin $trustedOwners -and
            ([int]$rule.FileSystemRights -band $UnsafeRights)) {
            throw "路径授予非特权主体写入或替换权限：$Path"
        }
    }
}

function Stop-BridgeService {
    $svc = Get-Service -Name $serviceName -ErrorAction SilentlyContinue
    if ($null -eq $svc) { return }
    if ($svc.Status -ne 'Stopped') {
        Stop-Service -Name $serviceName -Force
        $deadline = (Get-Date).AddSeconds(15)
        while ((Get-Service -Name $serviceName).Status -ne 'Stopped' -and (Get-Date) -lt $deadline) {
            Start-Sleep -Milliseconds 300
        }
        if ((Get-Service -Name $serviceName).Status -ne 'Stopped') { throw '服务停止超时。' }
    }
}

$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'
function Remove-BridgeService {
    if (-not (Get-Service -Name $serviceName -ErrorAction SilentlyContinue)) { return }
    Stop-BridgeService
    & $sc delete $serviceName | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "删除服务失败（sc.exe 退出码 $LASTEXITCODE）。" }
    # SCM 删除是异步的：等待句柄释放，避免随后创建同名服务失败。
    $deadline = (Get-Date).AddSeconds(15)
    while ((Get-Service -Name $serviceName -ErrorAction SilentlyContinue) -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 300
    }
    if (Get-Service -Name $serviceName -ErrorAction SilentlyContinue) { throw '服务删除超时。' }
}

function Invoke-BridgeSetup {
    $registered = Get-CimInstance Win32_Service -Filter "Name='$serviceName'"
    if ($registered -and ($registered.PathName -ne $imagePath -or $registered.StartName -ne 'LocalSystem')) {
        throw '现有同名服务的映像路径或账户不符，请先由管理员核查原安装。'
    }
    foreach ($p in @($serviceExe, $keyPath, $configPath, $logPath)) {
        if (Test-Path -LiteralPath $p) { Assert-ProtectedItem $p }
    }

    if ($Action -eq 'Uninstall') {
        Remove-BridgeService
        foreach ($p in @($serviceExe, $keyPath, $configPath, $logPath)) {
            if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
        }
        Write-Host "已卸载 $serviceName。"
        return
    }

    # ---- Install ----
    $resolvedClient = (Resolve-Path -LiteralPath $ClientPath).ProviderPath
    if ($resolvedClient -notmatch '\A[A-Za-z]:\\' -or
        [IO.DriveInfo]::new([IO.Path]::GetPathRoot($resolvedClient)).DriveType -ne 'Fixed' -or
        [IO.Path]::GetExtension($resolvedClient) -ne '.exe') {
        throw 'GUI 必须是本机固定磁盘上的受保护可执行文件。'
    }
    for ($p = $resolvedClient; $p -and $p -ne [IO.Path]::GetPathRoot($p); $p = Split-Path -Parent $p) {
        Assert-ProtectedItem $p
    }
    Assert-ProtectedItem ([IO.Path]::GetPathRoot($resolvedClient)) 0x100C0040
    if ($resolvedClient -eq $serviceExe) { throw '请选择用于交互的 GUI 可执行文件。' }

    Set-Acl -LiteralPath $dataDir -AclObject $dirAcl
    $clientReadAcl = [Security.AccessControl.FileSecurity]::new()
    $clientReadAcl.SetSecurityDescriptorSddlForm("O:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;${UserSid})", $aclSections)

    $suffix = [Guid]::NewGuid().ToString('N')
    $files = @($keyPath, $configPath, $serviceExe)
    $staged = @($files | ForEach-Object { "$_.$suffix.new" })
    $backup = @($files | ForEach-Object { "$_.$suffix.bak" })
    $published = @()
    $created = $false
    $stopped = $false
    $wasRunning = $registered -and $registered.State -eq 'Running'
    try {
        $keyBytes = [byte[]]::new(32)
        $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
        try { $rng.GetBytes($keyBytes) } finally { $rng.Dispose() }
        [IO.File]::WriteAllBytes($staged[0], $keyBytes)
        $config = [ordered]@{ client_path = $resolvedClient; user_sid = $UserSid }
        [IO.File]::WriteAllText($staged[1], ($config | ConvertTo-Json -Compress), [Text.UTF8Encoding]::new($false))
        [IO.File]::Copy($resolvedClient, $staged[2], $false)
        Set-Acl -LiteralPath $staged[0] -AclObject $clientReadAcl
        Set-Acl -LiteralPath $staged[1] -AclObject $clientReadAcl
        Set-Acl -LiteralPath $staged[2] -AclObject $adminOnlyAcl

        Stop-BridgeService
        $stopped = $true
        for ($i = 0; $i -lt $files.Count; $i++) {
            if (Test-Path -LiteralPath $files[$i]) { [IO.File]::Move($files[$i], $backup[$i]) }
            [IO.File]::Move($staged[$i], $files[$i])
            $published += $files[$i]
        }
        if (-not $registered) {
            New-Service -Name $serviceName -BinaryPathName $imagePath -StartupType Automatic `
                -DisplayName 'RCRemote Secure Desktop Bridge' -Description 'RCRemote UAC 安全桌面远程授权桥接' | Out-Null
            $created = $true
        }
        Start-Service -Name $serviceName
        (Get-Service -Name $serviceName).WaitForStatus('Running', [TimeSpan]::FromSeconds(15))
    } catch {
        $installError = $_
        try {
            if ($created) { Remove-BridgeService }
            elseif ($stopped -and $registered) { Stop-BridgeService }
        } catch {
            throw "安装失败：$installError。回滚时无法停止或删除服务：$_。旧文件备份保留在 $dataDir（$suffix）。"
        }
        try {
            foreach ($p in $published) { Remove-Item -LiteralPath $p -Force }
            for ($i = 0; $i -lt $files.Count; $i++) {
                if (Test-Path -LiteralPath $backup[$i]) { [IO.File]::Move($backup[$i], $files[$i]) }
            }
            if ($stopped -and $wasRunning) { Start-Service -Name $serviceName }
        } catch {
            throw "安装失败：$installError。恢复旧版本失败：$_。剩余备份位于 $dataDir（$suffix）。"
        }
        throw $installError
    } finally {
        foreach ($p in $staged) {
            if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
        }
    }
    foreach ($p in $backup) {
        if (Test-Path -LiteralPath $p) { Remove-Item -LiteralPath $p -Force }
    }
    Write-Host "已安装并启动 $serviceName。"
}
$parent = Split-Path -Parent $dataDir
for ($p = $parent; $p; $p = Split-Path -Parent $p) {
    # A writable ancestor must still deny deleting the child or changing its own ACL.
    Assert-ProtectedItem $p 0x100C0040
    if ($p -eq [IO.Path]::GetPathRoot($p)) { break }
}
if (-not (Test-Path -LiteralPath $dataDir)) {
    [IO.Directory]::CreateDirectory($dataDir, $dirAcl) | Out-Null
}
Assert-ProtectedItem $dataDir
$lockPath = Join-Path $dataDir 'setup.lock'
if (Test-Path -LiteralPath $lockPath) { Assert-ProtectedItem $lockPath }
$lock = [IO.FileStream]::new($lockPath, 'OpenOrCreate', [Security.AccessControl.FileSystemRights]'ReadData,WriteData',
    'None', 4096, 'None', $adminOnlyAcl)
try { Invoke-BridgeSetup } finally { $lock.Dispose() }
