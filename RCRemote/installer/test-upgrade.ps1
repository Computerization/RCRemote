param([string]$Compiler,[switch]$Legacy)
$ErrorActionPreference='Stop'
$root = Join-Path $env:TEMP ('RCRemote upgrade ' + [guid]::NewGuid())
$app = "$root\App"
$stage = "$app\.rcr-update-test"
$exe = "$app\rcr.exe"
$payload = "$root\payload.exe"
New-Item -Type Directory -Path $stage | Out-Null
Copy-Item "$env:WINDIR\System32\where.exe" $payload
$source = Get-Content -Raw "$PSScriptRoot/windows.iss"
$source = $source -replace '(?m)^AppId=.*',"AppId=RCRemoteTest$([guid]::NewGuid())`nUninstallable=no`nCreateUninstallRegKey=no`nUsePreviousAppDir=no" -replace '(?m)^SetupIconFile=.*','' -replace '(?s)\[Icons\].*?\[Code\]','[Code]'
if ($Legacy) { $source = $source -replace '(?s)\[Code\].*','' }
Set-Content "$root\test.iss" $source -Encoding utf8
& $Compiler /Q /DAppVersion=1.0.0 "/DAppExe=$payload" "/DUpdaterExe=$payload" "/O$stage" "$root\test.iss"
if ($LASTEXITCODE) { throw 'Test setup compilation failed' }
@"
using System;
using System.Windows.Forms;
class Fixture {
  [STAThread] static void Main() {
    var form = new Form { Text = "RCRemote" };
    var handle = form.Handle;
    System.IO.File.WriteAllText(Application.ExecutablePath + System.Diagnostics.Process.GetCurrentProcess().Id, "ready");
    Application.Run();
    GC.KeepAlive(form);
  }
}
"@ | Set-Content "$root\fixture.cs"
& "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$exe" "$root\fixture.cs"
if ($LASTEXITCODE) { throw 'Fixture compilation failed' }
Copy-Item $exe "$root\rcr.exe"
Copy-Item $exe "$stage.exe"
New-Item -Type File "$stage\armed" | Out-Null
$children = @()
try {
    foreach ($path in @($exe,$exe,"$root\rcr.exe")) {
        $proc = Start-Process $path -WindowStyle Hidden -PassThru
        $children += $proc
        for ($i=0; $i -lt 100 -and !(Test-Path "$path$($proc.Id)"); $i++) { Start-Sleep -Milliseconds 50 }
        if (!(Test-Path "$path$($proc.Id)")) { throw 'Fixture failed to start' }
    }
    $argsList = "/CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /SP- /NOCLOSEAPPLICATIONS /RESTARTEXITCODE=3010 /DIR=`"$app`" /LOG=`"$root\setup.log`""
    $start = [Diagnostics.ProcessStartInfo]::new("$stage\rcr-windows-x64-setup.exe", $argsList)
    $start.UseShellExecute = $false
    $start.WindowStyle = 'Hidden'
    $start.EnvironmentVariables['RCR_UPDATE_CURRENT'] = $exe
    $start.EnvironmentVariables['RCR_UPDATE_DIR'] = $stage
    $start.EnvironmentVariables['RCR_UPDATE_BACKUP'] = "$stage.exe"
    $installer = [Diagnostics.Process]::Start($start)
    if (!$installer.WaitForExit(60000)) { throw 'Setup timed out' }
    $same = (Get-FileHash $exe).Hash -eq (Get-FileHash $payload).Hash
    Write-Host "exit=$($installer.ExitCode) replaced=$same exited=$($children.HasExited)"
    if ($children[2].HasExited) { throw 'Other installation affected' }
    if ($Legacy) {
        if ($installer.ExitCode -ne 5 -or $same) { throw 'Legacy failure not reproduced' }
    } elseif ($installer.ExitCode -ne 0 -or !$same -or !$children[0].HasExited -or !$children[1].HasExited) {
        Get-Content "$root\setup.log" -Tail 25
        throw 'Upgrade regression'
    }
} finally {
    foreach ($child in $children) { if (!$child.HasExited) { $child.Kill(); $child.WaitForExit() } }
}
