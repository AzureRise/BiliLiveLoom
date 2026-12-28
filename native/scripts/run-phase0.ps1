# Compatible with Windows PowerShell 5.1 and PowerShell 7.
<#
Phase-0/2/3 reproduction script.

Builds the managed engine + harness, runs all recording and repair scenarios against the local
in-process HTTP-FLV test server, validates every produced FLV with ffprobe and a full ffmpeg
decode, and (unless skipped) loads the engine through hostfxr from a plain C host. All output
stays under native/artifacts; no network ports are left listening.

Usage (execution policy may be restricted on this machine, hence -ExecutionPolicy Bypass):
    powershell -NoProfile -ExecutionPolicy Bypass -File native/scripts/run-phase0.ps1
    powershell -NoProfile -ExecutionPolicy Bypass -File native/scripts/run-phase0.ps1 -SkipHostFxr -SkipFfprobe

Tool discovery: the workspace's private .dev-toolchains is preferred when present; otherwise
dotnet/ffprobe/ffmpeg/gcc are taken from PATH. Use -Dotnet/-Ffprobe/-Ffmpeg/-Gcc to override.
The upstream patch-set verification runs only when a pinned reference checkout exists
(reference/kira-BililiveRecorder, or -UpstreamRepo); use -SkipPatches to skip it explicitly.
#>
[CmdletBinding()]
param(
    [switch]$SkipHostFxr,
    [switch]$SkipFfprobe,
    [switch]$SkipPatches,
    [switch]$SkipHarness,
    [switch]$RequireFfprobe,
    [string]$Dotnet = '',
    [string]$Ffprobe = '',
    [string]$Ffmpeg = '',
    [string]$Gcc = '',
    [string]$UpstreamRepo = '',
    # Optional: validate a built dist layout instead of the SDK engine output.
    # -HostFxrEngineDir is the directory containing BililiveFlvEngine.dll/.runtimeconfig.json;
    # -HostFxrRuntimeRoot is the directory containing host/fxr and shared/Microsoft.NETCore.App.
    [string]$HostFxrEngineDir = '',
    [string]$HostFxrRuntimeRoot = ''
)

$ErrorActionPreference = 'Stop'
$native = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $native -Parent
$workspace = Split-Path $repo -Parent
$toolchains = Join-Path $workspace '.dev-toolchains'

function Resolve-Tool {
    param([string]$Explicit, [string]$Bundled, [string]$CommandName)
    if (-not [string]::IsNullOrWhiteSpace($Explicit)) {
        if (-not (Test-Path $Explicit)) { throw "Tool not found: $Explicit" }
        return (Resolve-Path $Explicit).Path
    }
    if (-not [string]::IsNullOrWhiteSpace($Bundled) -and (Test-Path $Bundled)) { return (Resolve-Path $Bundled).Path }
    $cmd = Get-Command $CommandName -ErrorAction SilentlyContinue
    if ($null -ne $cmd) { return $cmd.Source }
    return $null
}

$dotnet = Resolve-Tool -Explicit $Dotnet -Bundled (Join-Path $toolchains 'dotnet-sdk\dotnet.exe') -CommandName 'dotnet'
if ($null -eq $dotnet) { throw 'dotnet not found (private SDK or PATH). Pass -Dotnet <path>.' }
$dotnetRoot = Split-Path $dotnet -Parent

$env:PATH = "$dotnetRoot;$env:PATH"
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_NOLOGO = '1'
# The private toolchain cache is machine-specific; CI uses the default per-user caches.
if (Test-Path $toolchains) {
    if (-not $env:DOTNET_CLI_HOME) { $env:DOTNET_CLI_HOME = Join-Path $toolchains 'tmp\dotnet-home' }
    if (-not $env:NUGET_PACKAGES) { $env:NUGET_PACKAGES = Join-Path $toolchains 'tmp\nuget-packages' }
}

$artifacts = Join-Path $native 'artifacts'
$work = Join-Path $artifacts 'phase0'
New-Item -ItemType Directory -Force -Path $artifacts | Out-Null
$harnessExit = 0
if (-not $SkipHarness) {
    if (Test-Path $work) { Remove-Item -Recurse -Force $work }

    Write-Host '== build =='
    & $dotnet build (Join-Path $native 'BililiveFlvEngine.Harness\BililiveFlvEngine.Harness.csproj') -c Release -v:q
    if ($LASTEXITCODE -ne 0) { throw 'build failed' }

    Write-Host '== managed harness (in-process recording + repair + native ABI) =='
    $harnessLog = Join-Path $artifacts 'harness-run.log'
    & $dotnet (Join-Path $native 'BililiveFlvEngine.Harness\bin\Release\net10.0\BililiveFlvEngine.Harness.dll') (Join-Path $native 'fixtures') $work *> $harnessLog
    $harnessExit = $LASTEXITCODE
    Get-Content $harnessLog | Select-String -Pattern '^===|PASS|FAIL|ALL CHECKS|CHECK\(S\)|process:|parts:|output:|clean:|damaged:|truncated:|SKIP' | ForEach-Object { $_.Line }
}
else {
    Write-Host '== harness skipped (-SkipHarness) =='
}

$ffprobeFailures = 0
$ffprobeChecked = $false
if (-not $SkipFfprobe) {
    $ffprobe = Resolve-Tool -Explicit $Ffprobe -Bundled (Join-Path $toolchains 'ffmpeg-bundled\ffprobe.exe') -CommandName 'ffprobe'
    $ffmpeg = Resolve-Tool -Explicit $Ffmpeg -Bundled (Join-Path $toolchains 'ffmpeg-bundled\ffmpeg.exe') -CommandName 'ffmpeg'
    if ($null -ne $ffprobe -and $null -ne $ffmpeg -and (Test-Path $ffprobe) -and (Test-Path $ffmpeg)) {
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
        $ffprobeChecked = $true
        Write-Host "validated $($files.Count) FLV outputs, failures=$ffprobeFailures (log: $validationLog)"
    }
    elseif ($RequireFfprobe) {
        throw "ffprobe/ffmpeg not found (-RequireFfprobe was specified): ffprobe='$ffprobe' ffmpeg='$ffmpeg'"
    }
    else {
        Write-Host 'ffprobe/ffmpeg not found; skipping FLV validation'
    }
}

$hostExit = 0
if (-not $SkipHostFxr) {
    Write-Host '== hostfxr C host (JIT hosting fallback) =='
    $gcc = Resolve-Tool -Explicit $Gcc -Bundled (Join-Path $toolchains 'msys2\mingw64\bin\gcc.exe') -CommandName 'gcc'
    if ($null -eq $gcc) { throw 'MinGW gcc not found (needed to build the C host). Pass -Gcc <path> or -SkipHostFxr.' }
    if ([string]::IsNullOrWhiteSpace($HostFxrRuntimeRoot)) { $runtimeRoot = $dotnetRoot } else { $runtimeRoot = [IO.Path]::GetFullPath($HostFxrRuntimeRoot) }
    $hostFxrRoot = Join-Path $runtimeRoot 'host\fxr'
    if (-not (Test-Path $hostFxrRoot)) { throw "hostfxr directory not found: $hostFxrRoot" }
    $hostfxrDir = Get-ChildItem $hostFxrRoot -Directory | Sort-Object Name -Descending | Select-Object -First 1

    # hostfxr.h / coreclr_delegates.h come from the apphost pack (SDK packs or the NuGet cache).
    $include = $null
    $packCandidates = @(
        (Join-Path $dotnetRoot 'packs\Microsoft.NETCore.App.Host.win-x64'),
        (Join-Path $env:USERPROFILE '.nuget\packages\microsoft.netcore.app.host.win-x64')
    )
    if ($env:NUGET_PACKAGES) { $packCandidates += (Join-Path $env:NUGET_PACKAGES 'microsoft.netcore.app.host.win-x64') }
    foreach ($packRoot in $packCandidates) {
        if ([string]::IsNullOrWhiteSpace($packRoot) -or -not (Test-Path $packRoot)) { continue }
        foreach ($pack in (Get-ChildItem $packRoot -Directory | Sort-Object Name -Descending)) {
            $candidate = Join-Path $pack.FullName 'runtimes\win-x64\native'
            if (Test-Path (Join-Path $candidate 'hostfxr.h')) { $include = $candidate; break }
        }
        if ($null -ne $include) { break }
    }
    if ($null -eq $include) { throw 'hostfxr.h not found (Microsoft.NETCore.App.Host.win-x64 pack missing from SDK packs and NuGet cache)' }
    $hostDir = Join-Path $native 'hostfxr-harness'
    $hostExe = Join-Path $hostDir 'hostfxr_host.exe'
    $env:PATH = "$(Split-Path $gcc);$env:PATH"
    & $gcc -O2 -municode -I $include -I (Join-Path $native 'BililiveFlvEngine') -o $hostExe (Join-Path $hostDir 'hostfxr_host.c') -lpsapi -lws2_32
    if ($LASTEXITCODE -ne 0) { throw 'C host build failed' }
    if ([string]::IsNullOrWhiteSpace($HostFxrEngineDir)) { $engineDir = Join-Path $native 'BililiveFlvEngine\bin\Release\net10.0' } else { $engineDir = [IO.Path]::GetFullPath($HostFxrEngineDir) }
    if (-not (Test-Path (Join-Path $engineDir 'BililiveFlvEngine.runtimeconfig.json'))) { throw "Not a hostfxr/managed engine directory (no BililiveFlvEngine.runtimeconfig.json): $engineDir" }
    $hostOut = Join-Path $artifacts 'hostfxr'
    if (Test-Path $hostOut) { Remove-Item -Recurse -Force $hostOut }
    New-Item -ItemType Directory -Force -Path $hostOut | Out-Null
    $env:DOTNET_ROOT = $runtimeRoot
    $env:DOTNET_MULTILEVEL_LOOKUP = '0'
    $hostLog = Join-Path $artifacts 'hostfxr-run.log'
    & $hostExe $hostfxrDir.FullName $engineDir (Join-Path $native 'fixtures\tiny.flv') (Join-Path $hostOut 'tiny') *> $hostLog
    $hostExit = $LASTEXITCODE
    Get-Content $hostLog | Select-String -Pattern 'hostfxr_host:' | ForEach-Object { $_.Line }
}

if ($harnessExit -ne 0 -or $ffprobeFailures -ne 0 -or $hostExit -ne 0) {
    Write-Host "FAILED: harness=$harnessExit ffprobeFailures=$ffprobeFailures hostfxr=$hostExit"
    exit 1
}
if ($RequireFfprobe -and -not $SkipFfprobe -and -not $ffprobeChecked) {
    Write-Host 'FAILED: -RequireFfprobe was specified but ffprobe validation did not run'
    exit 1
}

if (-not $SkipPatches) {
    $patchGen = Join-Path $PSScriptRoot 'generate-upstream-patches.ps1'
    if ([string]::IsNullOrWhiteSpace($UpstreamRepo)) { $UpstreamRepo = Join-Path $workspace 'reference\kira-BililiveRecorder' }
    if ((Test-Path $patchGen) -and (Test-Path $UpstreamRepo)) {
        Write-Host '== upstream patch set verification =='
        & $patchGen -UpstreamRepo $UpstreamRepo
    }
    else {
        Write-Host "== upstream patch set verification skipped (no pinned checkout at $UpstreamRepo; pass -UpstreamRepo) =="
    }
}

Write-Host 'PHASE-0 REPRODUCTION OK'
exit 0
