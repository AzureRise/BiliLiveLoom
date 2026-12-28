# Compatible with Windows PowerShell 5.1 and PowerShell 7.
<#
Phase-0 reproduction script.

Builds the managed engine + harness with the workspace's private .NET SDK, runs all recording and
repair scenarios against the local in-process HTTP-FLV test server, validates every produced FLV
with ffprobe and a full ffmpeg decode, and (unless skipped) loads the engine through hostfxr from
a plain C host. All output stays under native/artifacts; no network ports are left listening.

Usage (execution policy may be restricted on this machine, hence -ExecutionPolicy Bypass):
    powershell -NoProfile -ExecutionPolicy Bypass -File native/scripts/run-phase0.ps1
    powershell -NoProfile -ExecutionPolicy Bypass -File native/scripts/run-phase0.ps1 -SkipHostFxr -SkipFfprobe
#>
[CmdletBinding()]
param(
    [switch]$SkipHostFxr,
    [switch]$SkipFfprobe
)

$ErrorActionPreference = 'Stop'
$native = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $native -Parent
$workspace = Split-Path $repo -Parent
$toolchains = Join-Path $workspace '.dev-toolchains'
$dotnet = Join-Path $toolchains 'dotnet-sdk\dotnet.exe'
if (-not (Test-Path $dotnet)) {
    throw "Private .NET SDK not found: $dotnet"
}

$env:PATH = "$(Split-Path $dotnet);$env:PATH"
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_NOLOGO = '1'
$env:DOTNET_CLI_HOME = Join-Path $toolchains 'tmp\dotnet-home'
$env:NUGET_PACKAGES = Join-Path $toolchains 'tmp\nuget-packages'

$artifacts = Join-Path $native 'artifacts'
$work = Join-Path $artifacts 'phase0'
New-Item -ItemType Directory -Force -Path $artifacts | Out-Null
if (Test-Path $work) { Remove-Item -Recurse -Force $work }

Write-Host '== build =='
& $dotnet build (Join-Path $native 'BililiveFlvEngine.Harness\BililiveFlvEngine.Harness.csproj') -c Release -v:q
if ($LASTEXITCODE -ne 0) { throw 'build failed' }

Write-Host '== managed harness (in-process recording + repair) =='
$harnessLog = Join-Path $artifacts 'harness-run.log'
& $dotnet (Join-Path $native 'BililiveFlvEngine.Harness\bin\Release\net10.0\BililiveFlvEngine.Harness.dll') (Join-Path $native 'fixtures') $work *> $harnessLog
$harnessExit = $LASTEXITCODE
Get-Content $harnessLog | Select-String -Pattern '^===|PASS|FAIL|ALL CHECKS|CHECK\(S\)|process:|parts:|output:|clean:|damaged:|truncated:' | ForEach-Object { $_.Line }

$ffprobeFailures = 0
if (-not $SkipFfprobe) {
    $ffprobe = Join-Path $toolchains 'ffmpeg-bundled\ffprobe.exe'
    $ffmpeg = Join-Path $toolchains 'ffmpeg-bundled\ffmpeg.exe'
    if ((Test-Path $ffprobe) -and (Test-Path $ffmpeg)) {
        Write-Host '== ffprobe + full decode validation =='
        $validationLog = Join-Path $artifacts 'ffprobe-validation.log'
        if (Test-Path $validationLog) { Remove-Item $validationLog }
        $files = Get-ChildItem $work -Recurse -Filter *.flv -File | Where-Object { $_.FullName -notmatch 'input\.flv$' }
        foreach ($file in $files) {
            $path = $file.FullName
            $duration = (& $ffprobe -v error -show_entries format=duration -of default=nw=1:nk=1 $path 2>&1 | Out-String).Trim()
            $probeExit = $LASTEXITCODE
            & $ffmpeg -v error -i $path -f null - 2>$null
            $decodeExit = $LASTEXITCODE
            $ok = ($probeExit -eq 0 -and $decodeExit -eq 0)
            if (-not $ok) { $ffprobeFailures++ }
            $line = "{0,-5} probe={1} decode={2} dur={3} bytes={4} {5}" -f $(if ($ok) { 'OK' } else { 'FAIL' }), $probeExit, $decodeExit, $duration, $file.Length, $file.FullName.Substring($work.Length + 1)
            Add-Content $validationLog $line
        }
        Write-Host "validated $($files.Count) FLV outputs, failures=$ffprobeFailures (log: $validationLog)"
    }
    else {
        Write-Host 'ffprobe/ffmpeg not found; skipping FLV validation'
    }
}

$hostExit = 0
if (-not $SkipHostFxr) {
    Write-Host '== hostfxr C host (JIT hosting fallback) =='
    $gcc = Join-Path $toolchains 'msys2\mingw64\bin\gcc.exe'
    $hostFxrRoot = Join-Path $toolchains 'dotnet-sdk\host\fxr'
    $hostPackRoot = Join-Path $toolchains 'dotnet-sdk\packs\Microsoft.NETCore.App.Host.win-x64'
    if (-not (Test-Path $gcc)) { throw "MinGW gcc not found: $gcc" }
    $hostfxrDir = Get-ChildItem $hostFxrRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
    $hostPack = Get-ChildItem $hostPackRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1
    $include = Join-Path $hostPack.FullName 'runtimes\win-x64\native'
    $hostDir = Join-Path $native 'hostfxr-harness'
    $hostExe = Join-Path $hostDir 'hostfxr_host.exe'
    $env:PATH = "$(Split-Path $gcc);$env:PATH"
    & $gcc -O2 -municode -I $include -I (Join-Path $native 'BililiveFlvEngine') -o $hostExe (Join-Path $hostDir 'hostfxr_host.c') -lpsapi -lws2_32
    if ($LASTEXITCODE -ne 0) { throw 'C host build failed' }
    $engineDir = Join-Path $native 'BililiveFlvEngine\bin\Release\net10.0'
    $hostOut = Join-Path $artifacts 'hostfxr'
    if (Test-Path $hostOut) { Remove-Item -Recurse -Force $hostOut }
    New-Item -ItemType Directory -Force -Path $hostOut | Out-Null
    $env:DOTNET_ROOT = Join-Path $toolchains 'dotnet-sdk'
    $hostLog = Join-Path $artifacts 'hostfxr-run.log'
    & $hostExe $hostfxrDir.FullName $engineDir (Join-Path $native 'fixtures\tiny.flv') (Join-Path $hostOut 'tiny') *> $hostLog
    $hostExit = $LASTEXITCODE
    Get-Content $hostLog | Select-String -Pattern 'hostfxr_host:' | ForEach-Object { $_.Line }
}

if ($harnessExit -ne 0 -or $ffprobeFailures -ne 0 -or $hostExit -ne 0) {
    Write-Host "FAILED: harness=$harnessExit ffprobeFailures=$ffprobeFailures hostfxr=$hostExit"
    exit 1
}

$patchGen = Join-Path $PSScriptRoot 'generate-upstream-patches.ps1'
$upstreamRef = Join-Path $workspace 'reference\kira-BililiveRecorder'
if ((Test-Path $patchGen) -and (Test-Path $upstreamRef)) {
    Write-Host '== upstream patch set verification =='
    & $patchGen -UpstreamRepo $upstreamRef
}

Write-Host 'PHASE-0 REPRODUCTION OK'
exit 0
