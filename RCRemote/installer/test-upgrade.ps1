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
$appId = ([Guid]$id).ToString('B')
$installKey = "HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\${appId}_is1"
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
using System.Windows.Forms;
using System.Runtime.InteropServices;
[assembly: AssemblyVersion("$Version.0")]
class Desktop : NativeWindow {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int RegisterWindowMessage(string name);
    readonly int quit = RegisterWindowMessage("RCRemote.QuitForSetup.v1");
    readonly bool legacy;
    public Desktop(string caption, bool old) {
        legacy = old;
        CreateHandle(new CreateParams { Caption = caption });
    }
    protected override void WndProc(ref Message m) {
        if (!legacy && m.Msg == quit && quit != 0) {
            Application.ExitThread();
            return;
        }
        base.WndProc(ref m);
    }
}
class Fixture : ServiceBase {
    Fixture() { ServiceName = "$service"; }
    protected override void OnStart(string[] args) { }
    static int Main(string[] args) {
        if (args.Length == 1 && args[0] == "--secure-desktop-service") { $serviceBody }
        if (args.Length == 2) {
            var root = new Desktop("RCRemote", args[0] == "--legacy");
            var session = new Desktop("Remote session", false);
            System.IO.File.WriteAllText(args[1], "ready");
            Application.Run();
            GC.KeepAlive(root);
            GC.KeepAlive(session);
            return 42;
        }
        return 0;
    }
}
"@ | Set-Content -LiteralPath $fixture
    $csc = Join-Path $env:WINDIR 'Microsoft.NET/Framework64/v4.0.30319/csc.exe'
    & $csc /nologo /target:winexe /r:System.ServiceProcess.dll /r:System.Windows.Forms.dll "/out:$client" $fixture
    if ($LASTEXITCODE) { throw "Fixture compilation failed ($LASTEXITCODE)." }
    Copy-Item -LiteralPath $client -Destination $updater
    & $Compiler /Q "/DAppVersion=$Version" "/DAppExe=$client" "/DUpdaterExe=$updater" "/DInstallName=$name" "/DInstallId={$appId" "/O$build" "$PSScriptRoot/windows.iss"
    if ($LASTEXITCODE) { throw "Setup compilation failed ($LASTEXITCODE)." }
    [pscustomobject]@{ Setup = (Join-Path $build 'rcr-windows-x64-machine-setup.exe'); Hash = (Get-FileHash $client).Hash; Build = $build }
}

function Test-DesktopExit([string] $Installed, [scriptblock] $Upgrade) {
    # Both instances have a hidden root and a second top-level window. A copy
    # with the same image name and window title must be left entirely alone.
    $other = Join-Path $root 'rcr.exe'
    Copy-Item -LiteralPath $Installed -Destination $other
    $clients = @{}
    try {
        foreach ($mode in 'current', 'legacy', 'unrelated') {
            $path = if ($mode -eq 'unrelated') { $other } else { $Installed }
            $ready = Join-Path $root "$mode.ready"
            $child = Start-Process -FilePath $path -ArgumentList @("--$mode", ('"{0}"' -f $ready)) -WindowStyle Hidden -PassThru
            $clients[$mode] = $child
            $until = [DateTime]::UtcNow.AddSeconds(15)
            while (-not (Test-Path -LiteralPath $ready)) {
                if ($child.HasExited -or [DateTime]::UtcNow -ge $until) { throw "Desktop fixture failed to start: $mode" }
                Start-Sleep -Milliseconds 50
            }
        }
        & $Upgrade
        if (-not $clients.current.WaitForExit(3000) -or $clients.current.ExitCode -ne 42) {
            throw 'The tray client did not exit cooperatively.'
        }
        if (-not $clients.legacy.WaitForExit(3000) -or $clients.legacy.ExitCode -ne 0) {
            throw 'The old client remained open.'
        }
        if ($clients.unrelated.HasExited) { throw 'Setup closed an unrelated installation.' }
        Write-Host 'Desktop exit, hidden windows, legacy timeout and unrelated installation passed.'
    } finally {
        foreach ($child in $clients.Values) {
            if (-not $child.HasExited) { $child.Kill(); $child.WaitForExit() }
            $child.Dispose()
        }
    }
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

function Assert-InstallLocation {
    $location = Get-ItemPropertyValue -LiteralPath $installKey -Name 'InstallLocation'
    if ($location.TrimEnd('\') -ne $app) { throw "Setup registered an unexpected install location: $location" }
}

function Assert-Version($Fixture, [string] $KeyHash = '', [string] $LocalPort = 'Any') {
    Assert-InstallLocation
    $paths = @((Join-Path $app 'rcr.exe'), (Join-Path $app 'rcr-updater.exe'), (Join-Path $state 'rcr-secure.exe'))
    # Read the Unicode Shell property. WScript.Shell can return an ANSI or
    # short-name alias when the install folder is outside the system code page.
    $programs = [Environment]::GetFolderPath('CommonPrograms')
    $folder = (New-Object -ComObject Shell.Application).NameSpace($programs)
    $shortcuts = [ordered]@{
        "$name.lnk" = ''
    }
    foreach ($shortcut in $shortcuts.Keys) {
        $link = $folder.ParseName($shortcut)
        if (-not $link) { throw "Missing Start menu shortcut: $shortcut" }
        $target = $link.ExtendedProperty('System.Link.TargetParsingPath')
        if (-not $target -or [IO.Path]::GetFullPath($target) -ne $paths[0]) {
            throw "Start menu shortcut '$shortcut' points to '$target', expected '$($paths[0])'."
        }
        if ([string] $link.GetLink.Arguments -ne $shortcuts[$shortcut]) {
            throw "Start menu shortcut '$shortcut' has unexpected launch arguments."
        }
    }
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
    $deployment = Get-Content -LiteralPath (Join-Path $state 'secure-desktop.json') -Raw -Encoding UTF8 | ConvertFrom-Json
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
        Assert-InstallLocation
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
    $unsafeParent = (New-Item -ItemType Directory -Path (Join-Path $root 'unsafe')).FullName
    $outside = Join-Path $unsafeParent 'wrong-destination'
    $unsafeAcl = Get-Acl -LiteralPath $unsafeParent
    $users = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
    $unsafeAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($users, 'DeleteSubdirectoriesAndFiles', 'Allow'))
    Set-Acl -LiteralPath $unsafeParent -AclObject $unsafeAcl
    Wait-TestProcess (Start-Setup $first 'wrong-directory' @("/DIR=`"$outside`"")) $false
    if (Test-Path -LiteralPath $outside) { throw 'Setup wrote under an unsafe parent.' }

    Wait-TestProcess (Start-Setup $first 'default-install') $true
    Assert-Version $first
    $choices = (Get-ItemPropertyValue -LiteralPath $installKey -Name 'Inno Setup: Selected Tasks') -split ','
    if ('adminprompt' -in $choices -or 'ffmpeg' -notin $choices) {
        throw "Unexpected default desktop tasks: $choices"
    }
    Uninstall-Fixture
    if (Test-Path -LiteralPath $installKey) { throw 'Uninstall left a stale installation path.' }

    $default = $app
    $customParent = Join-Path ([IO.Path]::GetPathRoot($default)) "$name Apps"
    $app = Join-Path $customParent ("RCRemote " + [char]0x8FDC + [char]0x7A0B)
    Wait-TestProcess (Start-Setup $first 'custom-install' @("/DIR=`"$app`"")) $true
    Assert-Version $first
    Wait-TestProcess (Start-Setup $second 'redirect-upgrade' @("/DIR=`"$default`"")) $false
    if (Test-Path -LiteralPath (Join-Path $default 'rcr.exe')) { throw 'Upgrade created a second installation.' }
    Assert-Version $first
    $keyHash = (Get-FileHash -LiteralPath (Join-Path $state 'secure-desktop.key')).Hash
    Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in" |
        Get-NetFirewallPortFilter | Set-NetFirewallPortFilter -LocalPort '9000-9010'
    Test-HealthVote $second $false
    Assert-Version $first $keyHash '9000-9010'
    # Emulate the saved choices and extra shortcut of the previous release.
    Set-ItemProperty -LiteralPath $installKey -Name 'Inno Setup: Selected Tasks' -Value 'ffmpeg,adminprompt'
    $programs = [Environment]::GetFolderPath('CommonPrograms')
    $legacyShortcut = Join-Path $programs "$name (standard permissions).lnk"
    # Reuse Setup's Unicode shortcut; WScript.Shell can reject its target path
    # when the test's Chinese folder name is outside the runner's code page.
    Copy-Item -LiteralPath (Join-Path $programs "$name.lnk") -Destination $legacyShortcut
    Test-DesktopExit (Join-Path $app 'rcr.exe') { Test-HealthVote $second $true }
    Assert-Version $second $keyHash
    if (Test-Path -LiteralPath $legacyShortcut) { throw 'Upgrade left the retired permissions shortcut.' }
    if ('adminprompt' -in ((Get-ItemPropertyValue -LiteralPath $installKey -Name 'Inno Setup: Selected Tasks') -split ',')) {
        throw 'Silent upgrade restored the retired administrator prompt task.'
    }
    Wait-TestProcess (Start-Setup $bad 'service-start-failure') $false
    Assert-Version $second $keyHash

    $prelogin = Join-Path $state 'prelogin'
    foreach ($credentialName in @('prelogin-profile.dpapi', 'prelogin-access.dpapi', 'prelogin-access.stale.tmp')) {
        [IO.File]::WriteAllText((Join-Path $prelogin $credentialName), 'fixture')
    }
    [IO.File]::WriteAllText((Join-Path $prelogin 'unrelated.txt'), 'keep')
    Uninstall-Fixture
    foreach ($credentialName in @('prelogin-profile.dpapi', 'prelogin-access.dpapi', 'prelogin-access.stale.tmp')) {
        if (Test-Path -LiteralPath (Join-Path $prelogin $credentialName)) { throw 'Uninstall left pre-login credentials.' }
    }
    if (-not (Test-Path -LiteralPath (Join-Path $prelogin 'unrelated.txt'))) { throw 'Uninstall removed an unrelated file.' }
    if ((Get-Service -Name $service -ErrorAction SilentlyContinue) -or
        (Get-NetFirewallRule -PolicyStore PersistentStore -Name "$name-host-udp-in" -ErrorAction SilentlyContinue) -or
        (Test-Path -LiteralPath (Join-Path $state 'secure-desktop.key')) -or
        (Test-Path -LiteralPath $installKey) -or
        (Test-Path -LiteralPath (Join-Path $app 'rcr.exe')) -or
        (Test-Path -LiteralPath (Join-Path $app 'rcr-updater.exe'))) {
        throw 'The uninstaller left behind a service, key, registration or executable.'
    }
    if (Test-Path -LiteralPath $customParent) { [IO.Directory]::Delete($customParent, $false) }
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
