#Requires -Version 5.1
# Load only function definitions. No provisioning entry point or SCM calls run.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$tokens = $null
$errors = $null
$ast = [System.Management.Automation.Language.Parser]::ParseFile(
    (Join-Path $PSScriptRoot 'boot-presence.ps1'), [ref] $tokens, [ref] $errors
)
if ($errors.Count) { throw ($errors -join [Environment]::NewLine) }
foreach ($definition in $ast.EndBlock.Statements) {
    if ($definition -is [System.Management.Automation.Language.FunctionDefinitionAst]) {
        . ([scriptblock]::Create($definition.Extent.Text))
    }
}

function Assert-True([bool] $Condition, [string] $Message) {
    if (-not $Condition) { throw $Message }
}

$root = Join-Path ([IO.Path]::GetTempPath()) ('rcr-boot-test-' + [Guid]::NewGuid())
[void] [IO.Directory]::CreateDirectory($root)
try {
    $serviceName = 'RCRemoteBootPresenceTest'
    $serviceAccount = 'NT AUTHORITY\LocalService'
    $serviceDir = Join-Path $root 'presence'
    $directory = [IO.Directory]::CreateDirectory($serviceDir)
    $serviceKey = Join-Path $root 'mock-service-registration'
    $installedExe = Join-Path $serviceDir 'rcr.exe'
    $stagedExe = Join-Path $serviceDir 'rcr.exe.new'
    $previousExe = Join-Path $serviceDir 'rcr.exe.previous'
    $configPath = Join-Path $serviceDir 'boot-presence.json'
    $stagedConfig = Join-Path $serviceDir 'boot-presence.json.new'
    $imagePath = '"{0}" --boot-presence-service' -f $installedExe
    $HubUrl = 'https://hub.example'
    $plain = 'rcr-boot-' + ('a' * 32)
    $Token = ConvertTo-SecureString $plain -AsPlainText -Force
    $source = Join-Path $root 'payload'
    [IO.File]::WriteAllText($source, 'executable fixture')
    $sourceExe = Get-Item -LiteralPath $source
    $Sha256 = (Get-FileHash -LiteralPath $source).Hash
    $script:registration = $null
    $script:rejectStart = $true
    $script:operations = [Collections.Generic.List[string]]::new()

    function Get-ManagedDirectory { Get-Item -LiteralPath $serviceDir }
    function Get-CimInstance { throw 'Unexpected CIM query' }
    function Get-BootService { $script:registration }
    function New-ProtectedFile($Path, $Acl) {
        [IO.File]::Open($Path, 'CreateNew', 'Write', 'None')
    }
    function Invoke-CimMethod($ClassName, $InputObject, $MethodName, $Arguments) {
        $script:operations.Add($MethodName)
        switch ($MethodName) {
            'Create' {
                $script:registration = [pscustomobject] @{
                    PathName = $Arguments.PathName
                    StartName = $Arguments.StartName
                    ServiceType = 'Own Process'
                    DesktopInteract = $false
                    StartMode = 'Auto'
                    State = 'Stopped'
                }
            }
            'StartService' {
                if ($script:rejectStart) { return @{ ReturnValue = 8 } }
                $InputObject.State = 'Running'
            }
            'StopService' { $InputObject.State = 'Stopped' }
            'Delete' { $script:registration = $null }
            default { throw "Unexpected CIM method $MethodName" }
        }
        @{ ReturnValue = 0 }
    }

    $configAcl = $null
    $exeAcl = $null
    $service = $null
    try {
        Install-BootPresence
        throw 'Expected the injected startup failure.'
    }
    catch {
        if ($_.Exception.Message -notlike '*StartService*code 8*') { throw }
    }
    Assert-True (($operations -join ',') -eq 'Create,StartService,Delete') 'Failed install did not delete its registration.'
    Assert-True (@(Get-ChildItem -LiteralPath $serviceDir).Count -eq 0) 'Failed install left staged or installed files.'

    $script:rejectStart = $false
    [IO.File]::WriteAllText($stagedConfig, 'partial configuration from interrupted install')
    Install-BootPresence | Out-Null
    $service = Get-BootService
    $operations.Clear()
    Install-BootPresence | Out-Null
    Update-BootPresence | Out-Null
    Assert-True ($operations.Count -eq 0) 'Repeat install or same-version upgrade changed the running service.'
    Assert-True (-not [IO.File]::Exists($stagedConfig)) 'Install left a staged configuration.'

    $Token.Dispose()
    $Token = ConvertTo-SecureString ('rcr-boot-' + ('b' * 32)) -AsPlainText -Force
    try {
        Install-BootPresence
        throw 'Expected the conflicting token to be rejected.'
    }
    catch {
        if ($_.Exception.Message -notlike '*different token*') { throw }
    }
    Assert-True ($operations.Count -eq 0) 'Conflicting install changed the running service.'

    Uninstall-BootPresence | Out-Null
    $service = Get-BootService
    $directory = $null
    Uninstall-BootPresence | Out-Null
    Assert-True (($operations -join ',') -eq 'StopService,Delete') 'Repeated uninstall issued extra service operations.'
    Assert-True (-not [IO.Directory]::Exists($serviceDir)) 'Uninstall left the managed directory.'
    Write-Output 'Boot presence provisioning tests passed.'
}
finally {
    if ($null -ne (Get-Variable Token -ValueOnly -ErrorAction SilentlyContinue)) {
        $Token.Dispose()
    }
    if ([IO.Directory]::Exists($serviceDir)) {
        foreach ($path in @($stagedExe, $previousExe, $installedExe, $stagedConfig, $configPath)) {
            [IO.File]::Delete($path)
        }
        [IO.Directory]::Delete($serviceDir)
    }
    [IO.File]::Delete($source)
    [IO.Directory]::Delete($root)
}
