#Requires -Version 5.1
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string] $Compiler,
    [switch] $CompileOnly
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$id = [Guid]::NewGuid().ToString('N')
$name = "RCRemote-Test-$id"
$service = "${name}SecureDesktop"
$root = Join-Path ([IO.Path]::GetTempPath()) $name
$app = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) $name
$state = Join-Path ([Environment]::GetFolderPath('CommonApplicationData')) $service
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$sid = $identity.User.Value
$principal = [Security.Principal.WindowsPrincipal]::new($identity)
if (-not $CompileOnly -and -not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw 'Run the service lifecycle regression in an elevated Windows session, or pass -CompileOnly.'
}

function New-Setup([string] $Version, [bool] $FailService) {
    $build = Join-Path $root $Version
    New-Item -ItemType Directory -Path $build | Out-Null
    $fixture = Join-Path $build 'fixture.cs'
    $client = Join-Path $build 'client.exe'
    $updater = Join-Path $build 'updater.exe'
    $serviceBody = if ($FailService) { 'return 21;' } else { 'ServiceBase.Run(new Fixture());' }
    @"
using System;
using System.ServiceProcess;
using System.Reflection;
[assembly: AssemblyVersion("$Version.0")]
class Fixture : ServiceBase {
    Fixture() { ServiceName = "$service"; }
    protected override void OnStart(string[] args) { }
    static int Main(string[] args) {
        if (args.Length == 1 && args[0] == "--secure-desktop-service") { $serviceBody }
        return 0;
    }
}
"@ | Set-Content -LiteralPath $fixture
    $csc = Join-Path $env:WINDIR 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'
    & $csc /nologo /target:winexe /r:System.ServiceProcess.dll "/out:$client" $fixture
    if ($LASTEXITCODE) { throw "Fixture compilation failed ($LASTEXITCODE)." }
    Copy-Item -LiteralPath $client -Destination $updater
    & $Compiler /Q "/DAppVersion=$Version" "/DAppExe=$client" "/DUpdaterExe=$updater" "/DInstallName=$name" "/DInstallId=$id" "/O$build" "$PSScriptRoot/windows.iss"
    if ($LASTEXITCODE) { throw "Setup compilation failed ($LASTEXITCODE)." }
    [pscustomobject]@{ Setup = (Join-Path $build 'rcr-windows-x64-machine-setup.exe'); Hash = (Get-FileHash $client).Hash; Build = $build }
}

function Start-Setup($Fixture, [string[]] $Extra = @()) {
    $log = Join-Path $Fixture.Build ("setup-" + [Guid]::NewGuid().ToString('N') + '.log')
    $arguments = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', "/RCRUSERSID=$sid", "/LOG=`"$log`"") + $Extra
    Start-Process -FilePath $Fixture.Setup -ArgumentList $arguments -WindowStyle Hidden -PassThru
}

function Wait-TestProcess($Process, [bool] $Success) {
    if (-not $Process.WaitForExit(150000)) {
        throw "Installer process timed out: $($Process.Id)"
    }
    if (($Process.ExitCode -eq 0) -ne $Success) {
        Get-ChildItem -LiteralPath $root -Filter '*.log' -Recurse | ForEach-Object {
            Get-Content -LiteralPath $_.FullName -Tail 25
        }
        throw "Unexpected installer exit code $($Process.ExitCode)."
    }
}

function Assert-Version($Fixture, [string] $KeyHash = '', [string] $LocalPort = 'Any') {
    $paths = @((Join-Path $app 'rcr.exe'), (Join-Path $app 'rcr-updater.exe'), (Join-Path $state 'rcr-secure.exe'))
    foreach ($file in $paths) {
        if ((Get-FileHash -LiteralPath $file).Hash -ne $Fixture.Hash) { throw "Incorrect installed image: $file" }
        $raw = [Security.AccessControl.RawSecurityDescriptor]::new((Get-Acl -LiteralPath $file).Sddl)
        if ($raw.Owner.Value -ne 'S-1-5-32-544') { throw "Incorrect image owner: $file" }
    }
    if ((Get-Service -Name $service).Status -ne 'Running') { throw 'Bridge service is not running.' }
    $rule = Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in"
    $filter = $rule | Get-NetFirewallPortFilter
    if ($rule.Direction -ne 'Inbound' -or $rule.Action -ne 'Allow' -or
        $filter.Protocol -ne 'UDP' -or $filter.LocalPort -ne $LocalPort -or
        ($rule | Get-NetFirewallApplicationFilter).Program -ne $paths[0]) {
        throw 'Unexpected firewall rule scope.'
    }
    $deployment = Get-Content -LiteralPath (Join-Path $state 'secure-desktop.json') -Raw | ConvertFrom-Json
    if ($deployment.client_path -ne $paths[0] -or $deployment.user_sid -ne $sid) { throw 'Bridge enrollment changed.' }
    if ($KeyHash -and (Get-FileHash -LiteralPath (Join-Path $state 'secure-desktop.key')).Hash -ne $KeyHash) {
        throw 'Bridge key changed during upgrade.'
    }
    if (Test-Path -LiteralPath (Join-Path $state 'rollback')) { throw 'Active rollback journal was left behind.' }
}

function Test-HealthVote($Fixture, [bool] $Accept) {
    $token = if ($Accept) { 'ABCD-EFGH-JKLM' } else { '2345-6789-ABCD' }
    $process = Start-Setup $Fixture @("/RCRUPDATE=$token")
    $readyEvent = $voteEvent = $null
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(50)
        do {
            if ($process.HasExited) { Wait-TestProcess $process $true }
            try { $readyEvent = [Threading.EventWaitHandle]::OpenExisting("Local\RCRemote-update-$token-ready") }
            catch [Threading.WaitHandleCannotBeOpenedException] { Start-Sleep -Milliseconds 100 }
        } until ($readyEvent -or [DateTime]::UtcNow -ge $deadline)
        if (-not $readyEvent -or -not $readyEvent.WaitOne(50000)) { throw 'The elevated installer never authorized startup.' }
        $vote = if ($Accept) { 'accept' } else { 'reject' }
        $voteEvent = [Threading.EventWaitHandle]::OpenExisting("Local\RCRemote-update-$token-$vote")
        $voteEvent.Set() | Out-Null
        Wait-TestProcess $process $Accept
    } finally {
        if ($readyEvent) { $readyEvent.Dispose() }
        if ($voteEvent) { $voteEvent.Dispose() }
    }
}

function Uninstall-Fixture {
    $uninstaller = Get-ChildItem -LiteralPath $app -Filter 'unins*.exe' -File -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($uninstaller) {
        $process = Start-Process -FilePath $uninstaller.FullName -ArgumentList '/VERYSILENT /SUPPRESSMSGBOXES /NORESTART' -WindowStyle Hidden -PassThru
        Wait-TestProcess $process $true
    }
}

New-Item -ItemType Directory -Path $root | Out-Null
try {
    $first = New-Setup '1.0.0' $false
    $second = New-Setup '1.0.1' $false
    $bad = New-Setup '1.0.2' $true
    if ($CompileOnly) {
        Write-Host "Compiled all machine-Setup fixtures."
        return
    }
    $outside = Join-Path $root 'wrong-destination'
    Wait-TestProcess (Start-Setup $first @("/DIR=`"$outside`"")) $false
    if (Test-Path -LiteralPath $outside) { throw 'Setup wrote to an arbitrary install directory.' }

    Wait-TestProcess (Start-Setup $first) $true
    Assert-Version $first
    $keyHash = (Get-FileHash -LiteralPath (Join-Path $state 'secure-desktop.key')).Hash
    Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in" |
        Get-NetFirewallPortFilter | Set-NetFirewallPortFilter -LocalPort '9000-9010'
    Test-HealthVote $second $false
    Assert-Version $first $keyHash '9000-9010'
    Test-HealthVote $second $true
    Assert-Version $second $keyHash
    Wait-TestProcess (Start-Setup $bad) $false
    Assert-Version $second $keyHash

    Uninstall-Fixture
    if ((Get-Service -Name $service -ErrorAction SilentlyContinue) -or
        (Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in" -ErrorAction SilentlyContinue) -or
        (Test-Path -LiteralPath (Join-Path $state 'secure-desktop.key')) -or
        (Test-Path -LiteralPath (Join-Path $app 'rcr.exe'))) {
        throw 'The uninstaller left behind a service, key or executable.'
    }
    Write-Host 'Machine install, protected upgrade, both rollback paths, and uninstall passed.'
} finally {
    if (-not $CompileOnly) { Uninstall-Fixture }
    $resolved = (Resolve-Path -LiteralPath $root).ProviderPath
    if ($resolved -eq [IO.Path]::GetFullPath($root) -and (Split-Path -Leaf $resolved) -eq $name) {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
