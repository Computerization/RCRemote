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

function Start-Setup($Fixture, [string] $Scenario, [string[]] $Extra = @()) {
    $log = Join-Path $Fixture.Build "setup-$Scenario.log"
    $arguments = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', '/SP-', "/RCRUSERSID=$sid", "/LOG=`"$log`"") + $Extra
    $process = Start-Process -FilePath $Fixture.Setup -ArgumentList $arguments -WindowStyle Hidden -PassThru
    [pscustomobject]@{ Process = $process; Log = $log; Scenario = $Scenario }
}

function Wait-TestProcess($Run, [bool] $Success) {
    if (-not $Run.Process.WaitForExit(150000)) {
        throw "Installer scenario '$($Run.Scenario)' timed out (PID $($Run.Process.Id))."
    }
    if (($Run.Process.ExitCode -eq 0) -ne $Success) {
        throw "Installer scenario '$($Run.Scenario)' returned unexpected exit code $($Run.Process.ExitCode)."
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
    $vote = if ($Accept) { 'accept' } else { 'reject' }
    $run = Start-Setup $Fixture "health-$vote" @("/RCRUPDATE=$token")
    $readyEvent = $voteEvent = $null
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(100)
        $ready = $false
        while (-not $ready -and [DateTime]::UtcNow -lt $deadline) {
            if ($run.Process.HasExited) {
                throw "Setup exited with code $($run.Process.ExitCode) before authorizing the '$vote' vote."
            }
            if (-not $readyEvent) {
                try { $readyEvent = [Threading.EventWaitHandle]::OpenExisting("Local\RCRemote-update-$token-ready") }
                catch [Threading.WaitHandleCannotBeOpenedException] { Start-Sleep -Milliseconds 100 }
            }
            if ($readyEvent) { $ready = $readyEvent.WaitOne(100) }
        }
        if (-not $ready) { throw "Setup never authorized the '$vote' vote." }
        $voteEvent = [Threading.EventWaitHandle]::OpenExisting("Local\RCRemote-update-$token-$vote")
        $voteEvent.Set() | Out-Null
        Wait-TestProcess $run $Accept
        if (-not (Select-String -LiteralPath $run.Log -SimpleMatch "RCRemote desktop startup vote ${vote}ed." -Quiet)) {
            throw "Setup did not record the '$vote' vote."
        }
        if (-not $Accept -and -not (Select-String -LiteralPath $run.Log -SimpleMatch 'RCRemote rollback completed.' -Quiet)) {
            throw 'Setup observed the rejection but did not complete rollback.'
        }
        Write-Host "Setup received the '$vote' vote."
    } finally {
        if ($readyEvent) { $readyEvent.Dispose() }
        if ($voteEvent) { $voteEvent.Dispose() }
    }
}

function Uninstall-Fixture {
    $uninstaller = Get-ChildItem -LiteralPath $app -Filter 'unins*.exe' -File -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($uninstaller) {
        $log = Join-Path $root 'uninstall.log'
        $arguments = @('/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART', "/LOG=`"$log`"")
        $process = Start-Process -FilePath $uninstaller.FullName -ArgumentList $arguments -WindowStyle Hidden -PassThru
        Wait-TestProcess ([pscustomobject]@{ Process = $process; Log = $log; Scenario = 'uninstall' }) $true
        # Inno's temporary child can still own the log after the launcher exits.
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        while (Test-Path -LiteralPath $log -PathType Leaf) {
            try {
                [IO.File]::Open($log, 'Open', 'Read', 'None').Dispose()
                break
            } catch [IO.IOException] {
                if ([DateTime]::UtcNow -ge $deadline) { throw }
                Start-Sleep -Milliseconds 200
            }
        }
    }
}

New-Item -ItemType Directory -Path $root | Out-Null
$testFailed = $false
$uninstallCompleted = $false
try {
    $first = New-Setup '1.0.0' $false
    $second = New-Setup '1.0.1' $false
    $bad = New-Setup '1.0.2' $true
    if ($CompileOnly) {
        Write-Host "Compiled all machine-Setup fixtures."
        return
    }
    $outside = Join-Path $root 'wrong-destination'
    Wait-TestProcess (Start-Setup $first 'wrong-directory' @("/DIR=`"$outside`"")) $false
    if (Test-Path -LiteralPath $outside) { throw 'Setup wrote to an arbitrary install directory.' }

    Wait-TestProcess (Start-Setup $first 'initial-install') $true
    Assert-Version $first
    $keyHash = (Get-FileHash -LiteralPath (Join-Path $state 'secure-desktop.key')).Hash
    Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in" |
        Get-NetFirewallPortFilter | Set-NetFirewallPortFilter -LocalPort '9000-9010'
    Test-HealthVote $second $false
    Assert-Version $first $keyHash '9000-9010'
    Test-HealthVote $second $true
    Assert-Version $second $keyHash
    Wait-TestProcess (Start-Setup $bad 'service-start-failure') $false
    Assert-Version $second $keyHash

    Uninstall-Fixture
    if ((Get-Service -Name $service -ErrorAction SilentlyContinue) -or
        (Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in" -ErrorAction SilentlyContinue) -or
        (Test-Path -LiteralPath (Join-Path $state 'secure-desktop.key')) -or
        (Test-Path -LiteralPath (Join-Path $app 'rcr.exe'))) {
        throw 'The uninstaller left behind a service, key or executable.'
    }
    $uninstallCompleted = $true
    Write-Host 'Machine install, protected upgrade, both rollback paths, and uninstall passed.'
} catch {
    $testFailed = $true
    Get-ChildItem -LiteralPath $root -Filter '*.log' -Recurse -ErrorAction SilentlyContinue | ForEach-Object {
        Write-Host "----- $($_.Name) -----"
        Get-Content -LiteralPath $_.FullName -Tail 45 -ErrorAction Continue
    }
    throw
} finally {
    try {
        if (-not $CompileOnly -and -not $uninstallCompleted) { Uninstall-Fixture }
        $resolved = (Resolve-Path -LiteralPath $root).ProviderPath
        if ($resolved -eq [IO.Path]::GetFullPath($root) -and (Split-Path -Leaf $resolved) -eq $name) {
            Remove-Item -LiteralPath $resolved -Recurse -Force
        }
    } catch {
        if (-not $testFailed) { throw }
        Write-Warning "Fixture cleanup also failed. $($_.Exception.Message)"
    }
}
