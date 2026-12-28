# Builds the C proof host against a NativeAOT shared library (hostfxr_host.c with
# -DBLF_AOT) and runs its ABI lifecycle self-test. Requires MSVC C++ build tools
# (the same prerequisite as the NativeAOT link step). CI runs this after
# scripts/build-engine.ps1 -Mode Aot; on this repository's development machine there
# is no MSVC, so the managed harness + ILC probe are the local evidence instead.
#
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File native\scripts\verify-aot-host.ps1
#   ... -EngineDir native\dist\engine\win-x64\aot
#
# Outputs: native\artifacts\aot-host\{aot_host.exe,build-aot-host.cmd}, run\..., and logs
# native\artifacts\aot-host-build.log / aot-host-run.log. Exits 0 only when the host
# reports "ABI lifecycle checks PASS".
[CmdletBinding()]
param(
    [string]$EngineDir = '',
    [string]$OutputDir = ''
)

$ErrorActionPreference = 'Stop'
$native = Split-Path $PSScriptRoot -Parent

if ([string]::IsNullOrWhiteSpace($EngineDir)) { $EngineDir = Join-Path $native 'dist\engine\win-x64\aot' }
if (-not [IO.Path]::IsPathRooted($EngineDir)) { $EngineDir = Join-Path $native $EngineDir }
$EngineDir = [IO.Path]::GetFullPath($EngineDir)
$engineDll = Join-Path $EngineDir 'BililiveFlvEngine.dll'
if (-not (Test-Path $engineDll)) {
    throw "NativeAOT library not found: $engineDll. Build it first with scripts\build-engine.ps1 -Mode Aot on a machine with MSVC C++ build tools."
}
if (Test-Path (Join-Path $EngineDir 'BililiveFlvEngine.runtimeconfig.json')) {
    throw "$EngineDir contains BililiveFlvEngine.runtimeconfig.json; that is the managed/hostfxr engine, not a NativeAOT library."
}

if ([string]::IsNullOrWhiteSpace($OutputDir)) { $OutputDir = Join-Path $native 'artifacts\aot-host' }
if (-not [IO.Path]::IsPathRooted($OutputDir)) { $OutputDir = Join-Path $native $OutputDir }
$OutputDir = [IO.Path]::GetFullPath($OutputDir)
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path $vswhere)) {
    throw 'vswhere.exe not found: Visual Studio / Build Tools with the "Desktop development with C++" workload is required to build the AOT C host.'
}
$install = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Out-String).Trim()
if ([string]::IsNullOrWhiteSpace($install)) {
    throw 'MSVC C++ build tools are not installed. Install the "Desktop development with C++" workload (MSVC v143 + Windows SDK).'
}
$vcvars = Join-Path $install 'VC\Auxiliary\Build\vcvars64.bat'
if (-not (Test-Path $vcvars)) { throw "vcvars64.bat not found: $vcvars" }

$source = Join-Path $native 'hostfxr-harness\hostfxr_host.c'
$include = Join-Path $native 'BililiveFlvEngine'
$exe = Join-Path $OutputDir 'aot_host.exe'
$buildLog = Join-Path $native 'artifacts\aot-host-build.log'
$bat = Join-Path $OutputDir 'build-aot-host.cmd'
$batLines = @(
    '@echo off',
    "cd /d `"$OutputDir`"",
    "call `"$vcvars`" >nul",
    "cl /nologo /O2 /W3 /DBLF_AOT /I`"$include`" `"$source`" /Fe:`"$exe`" /link /ENTRY:wmainCRTStartup psapi.lib ws2_32.lib"
)
[IO.File]::WriteAllLines($bat, $batLines, [Text.Encoding]::ASCII)

Write-Host "== building AOT C host with MSVC =="
& cmd.exe /d /c "`"$bat`"" *> $buildLog
$buildExit = $LASTEXITCODE
if ($buildExit -ne 0 -or -not (Test-Path $exe)) {
    if (Test-Path $buildLog) { Get-Content $buildLog -Tail 20 | ForEach-Object { Write-Host "  $_" } }
    throw "AOT C host build failed (exit $buildExit). Log: $buildLog"
}

$fixture = Join-Path $native 'fixtures\tiny.flv'
$runDir = Join-Path $OutputDir 'run'
if (Test-Path $runDir) { Remove-Item -Recurse -Force $runDir }
New-Item -ItemType Directory -Force -Path $runDir | Out-Null
$runLog = Join-Path $native 'artifacts\aot-host-run.log'
$outputBase = Join-Path $runDir 'tiny'

Write-Host "== running aot_host.exe against $engineDll =="
& $exe $engineDll $fixture $outputBase *> $runLog
$runExit = $LASTEXITCODE
Get-Content $runLog | ForEach-Object { if ($_ -match '^aot_host:') { Write-Host "  $_" } }

if ($runExit -ne 0 -or -not (Select-String -Path $runLog -Pattern 'aot_host: ABI lifecycle checks PASS' -Quiet)) {
    Write-Host "AOT HOST VERIFICATION FAILED (exit $runExit). Log: $runLog"
    exit 1
}
if (-not (Test-Path (Join-Path $runDir 'tiny_record_PART000.flv'))) {
    Write-Host "AOT HOST VERIFICATION FAILED: recorded part missing. Log: $runLog"
    exit 1
}
Write-Host "aot-host run log: $runLog"
Write-Host 'AOT HOST VERIFICATION OK (linked NativeAOT library executed)'
exit 0
