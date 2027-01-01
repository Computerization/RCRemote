[CmdletBinding()]
param(
    [string]$BaselineRef,
    [switch]$ReportOnly
)

$ErrorActionPreference = 'Stop'
# Quality failures are an expected exit code when recording a historical baseline.
$PSNativeCommandUseErrorActionPreference = $false

$nativeDir = Split-Path -Parent $PSScriptRoot
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
    throw 'MSVC Build Tools discovery requires Visual Studio Installer (vswhere.exe).'
}
$vsDir = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if ($LASTEXITCODE -ne 0 -or -not $vsDir) {
    throw 'Install the Visual Studio C++ x64 build tools and a Windows SDK.'
}
$vcvars = Join-Path $vsDir 'VC\Auxiliary\Build\vcvars64.bat'
$sdkBin = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
$fxc = Get-ChildItem -Path "$sdkBin\10.*\x64\fxc.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
if (-not $fxc) {
    throw 'Windows SDK x64 fxc.exe was not found.'
}

$shaders = [ordered]@{
    fullscreen_vertex = 'vs_5_0'
    estimate_motion = 'ps_5_0'
    interpolate_frame = 'ps_5_0'
    spatial_upscale = 'ps_5_0'
    spatial_sharpen = 'ps_5_0'
}
$sources = 'video_effects.h', 'video_effects.hlsl', 'fsr1/ffx_a.h', 'fsr1/ffx_fsr1.h'
$testSource = 'windows_motion_frames.cpp'

if ($BaselineRef) {
    $baselineCommit = & git -C $nativeDir rev-parse --verify --end-of-options "$BaselineRef^{commit}"
    if ($LASTEXITCODE -ne 0) { throw "Could not resolve baseline revision $BaselineRef." }
    $gitPrefix = & git -C $nativeDir rev-parse --show-prefix
    if ($LASTEXITCODE -ne 0) { throw 'Could not locate the native directory in Git.' }
}

function Stage-MotionTest([string]$stage, [string]$commit) {
    New-Item -Path (Join-Path $stage 'fsr1') -ItemType Directory | Out-Null
    $files = $sources
    $header = if ($commit) { git -C $nativeDir show "${commit}:${gitPrefix}video_effects.h" } else { Get-Content (Join-Path $nativeDir 'video_effects.h') }
    if ($header -match 'core/estimate_motion.inc') {
        New-Item -Path (Join-Path $stage 'core') -ItemType Directory | Out-Null
        $files += 'core/estimate_motion.inc', 'core/interpolate_frame.inc'
    }
    foreach ($file in $files) {
        $destination = Join-Path $stage $file
        if ($commit) {
            $content = & git -C $nativeDir show "${commit}:$gitPrefix$file"
            if ($LASTEXITCODE -ne 0) { throw "Could not read $file at $commit." }
            [IO.File]::WriteAllLines($destination, [string[]]$content)
        } else {
            Copy-Item -LiteralPath (Join-Path $nativeDir $file) -Destination $destination
        }
    }
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot $testSource) -Destination $stage
}

function Build-MotionTest([string]$stage) {
    $shaderHash = (Get-FileHash -LiteralPath (Join-Path $stage 'video_effects.hlsl')).Hash
    Write-Host "Staged HLSL SHA-256 $shaderHash"
    Push-Location -LiteralPath $stage
    try {
        foreach ($entry in $shaders.Keys) {
            if (Test-Path "core/$entry.inc") { continue }
            $compilerOutput = & $fxc.FullName /nologo /WX /O3 /T $shaders[$entry] /E $entry /Fh "$entry.inc" /Vn $entry video_effects.hlsl
            if ($LASTEXITCODE -ne 0) {
                $compilerOutput | Out-Host
                throw "fxc failed for $entry."
            }
        }
        $build = 'call "{0}" >nul && cl.exe /nologo /std:c++17 /EHsc /W4 /WX /O2 /utf-8 /I. {1} /Fe:windows_motion_frames.exe /link d3d11.lib' -f $vcvars, $testSource
        & $env:ComSpec /d /c $build | Out-Host
        if ($LASTEXITCODE -ne 0) { throw 'The native test build failed.' }
    } finally {
        Pop-Location
    }
}

$testRoot = (Resolve-Path -LiteralPath $PSScriptRoot).ProviderPath
$scratch = Join-Path $testRoot ('.windows-motion-' + [guid]::NewGuid().ToString('N'))
New-Item -Path $scratch -ItemType Directory | Out-Null
$scratch = (Resolve-Path -LiteralPath $scratch).ProviderPath
$resolvedParent = Split-Path -Parent $scratch
if ($resolvedParent -ne $testRoot -or (Split-Path -Leaf $scratch) -notmatch '^\.windows-motion-[0-9a-f]{32}$') {
    throw "Unexpected native test scratch path $scratch."
}

try {
    Write-Host "FXC $($fxc.Directory.Parent.Name)"
    $currentStage = Join-Path $scratch 'current'
    Stage-MotionTest $currentStage
    if ($BaselineRef) {
        $baselineStage = Join-Path $scratch 'baseline'
        Stage-MotionTest $baselineStage $baselineCommit
        Write-Host "Baseline $BaselineRef ($baselineCommit)"
        Build-MotionTest $baselineStage
        & (Join-Path $baselineStage 'windows_motion_frames.exe')
        if ($LASTEXITCODE -notin 0, 1) { throw "Baseline execution failed with exit code $LASTEXITCODE." }
    }

    Write-Host 'Current working tree'
    Build-MotionTest $currentStage
    & (Join-Path $currentStage 'windows_motion_frames.exe')
    $result = $LASTEXITCODE
    if ($result -notin 0, 1) { throw "Test execution failed with exit code $result." }
    if ($ReportOnly) { $result = 0 }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force
}
exit $result
