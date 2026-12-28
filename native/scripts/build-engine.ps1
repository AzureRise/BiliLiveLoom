# Builds a distributable BililiveFlvEngine layout under native/dist/engine/<rid>/<mode>/.
#
# Modes:
#   Aot     NativeAOT shared library (BililiveFlvEngine.dll with blf_engine_* exports).
#           Requires MSVC C++ Build Tools + Windows SDK on the build machine.
#   HostFxr Managed engine + an app-local .NET runtime in standard DOTNET_ROOT layout
#           (host/fxr + shared/Microsoft.NETCore.App) taken from the SDK used to build.
#           No user-installed .NET runtime is required at run time.
#   Auto    Aot when a Visual Studio C++ toolchain is detected, otherwise HostFxr.
#           An Aot failure also falls back to HostFxr in Auto mode.
#
# Layouts (win-x64 example, all ignored by git):
#   dist/engine/win-x64/aot/BililiveFlvEngine.dll, blf_engine.h, engine.json, licenses/...
#   dist/engine/win-x64/hostfxr/engine/...             managed engine + deps + runtimeconfig
#   dist/engine/win-x64/hostfxr/engine/runtime/host/fxr/<ver>/hostfxr.dll
#   dist/engine/win-x64/hostfxr/engine/runtime/shared/Microsoft.NETCore.App/<ver>/...
#   dist/engine/win-x64/hostfxr/blf_engine.h, engine.json, licenses/...
#
# HostFxr usage (validated layout, see PHASE0.md section 13):
#   set DOTNET_ROOT=<...>\hostfxr\engine\runtime
#   set DOTNET_MULTILEVEL_LOOKUP=0
#   call hostfxr_initialize_for_runtime_config on <...>\hostfxr\engine\BililiveFlvEngine.runtimeconfig.json
#   (hostfxr.dll is <...>\hostfxr\engine\runtime\host\fxr\<ver>\hostfxr.dll)
# The runtime sits inside engine\runtime so the Rust host (crates/bililiveloom-core
# native_engine.rs) finds it from BILILIVELOOM_NATIVE_ENGINE_DIR=<...>\hostfxr\engine
# without a separate runtime-directory setting.
#
# AOT is only reported as built here; it is verified by running it on a machine with MSVC
# (scripts/verify-aot-host.ps1 / the native CI workflow). This script never claims the AOT
# library was executed.
[CmdletBinding()]
param(
    [ValidateSet('Auto', 'Aot', 'HostFxr')]
    [string]$Mode = 'Auto',
    [string]$Runtime = 'win-x64',
    [string]$Configuration = 'Release',
    [string]$Dotnet = '',
    [string]$OutputRoot = '',
    [switch]$FailOnAotWarnings
)

$ErrorActionPreference = 'Stop'
$native = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $native -Parent
$workspace = Split-Path $repo -Parent
$toolchains = Join-Path $workspace '.dev-toolchains'

if ([string]::IsNullOrWhiteSpace($Dotnet)) {
    $private = Join-Path $toolchains 'dotnet-sdk\dotnet.exe'
    if (Test-Path $private) { $Dotnet = $private }
    else {
        $cmd = Get-Command dotnet -ErrorAction SilentlyContinue
        if ($null -eq $cmd) { throw 'dotnet not found. Pass -Dotnet <path> or make dotnet available on PATH.' }
        $Dotnet = $cmd.Source
    }
}
$Dotnet = (Resolve-Path $Dotnet).Path
$dotnetRoot = Split-Path $Dotnet -Parent
$env:PATH = "$dotnetRoot;$env:PATH"
$env:DOTNET_CLI_TELEMETRY_OPTOUT = '1'
$env:DOTNET_NOLOGO = '1'
if (Test-Path $toolchains) {
    if (-not $env:DOTNET_CLI_HOME) { $env:DOTNET_CLI_HOME = Join-Path $toolchains 'tmp\dotnet-home' }
    if (-not $env:NUGET_PACKAGES) { $env:NUGET_PACKAGES = Join-Path $toolchains 'tmp\nuget-packages' }
}

if ([string]::IsNullOrWhiteSpace($OutputRoot)) { $OutputRoot = Join-Path $native 'dist\engine' }
if (-not [IO.Path]::IsPathRooted($OutputRoot)) { $OutputRoot = Join-Path $native $OutputRoot }
$OutputRoot = [IO.Path]::GetFullPath($OutputRoot)

$csproj = Join-Path $native 'BililiveFlvEngine\BililiveFlvEngine.csproj'
$header = Join-Path $native 'BililiveFlvEngine\blf_engine.h'
$publishRoot = Join-Path $native 'artifacts\engine-publish'
$artifacts = Join-Path $native 'artifacts'
New-Item -ItemType Directory -Force -Path $OutputRoot, $publishRoot, $artifacts | Out-Null

$headerText = Get-Content $header -Raw
if ($headerText -notmatch '#define BLF_ABI_VERSION\s+(\d+)') { throw "Cannot read BLF_ABI_VERSION from $header" }
$abiVersion = [int]$Matches[1]
$sdkVersion = (& $Dotnet --version | Out-String).Trim()
$sourceCommit = ''
try { $sourceCommit = (& git -C $repo describe --always --dirty 2>$null | Out-String).Trim() } catch { }

function Test-MsvcInstalled {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (-not (Test-Path $vswhere)) { return $false }
    $install = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null | Out-String).Trim()
    return -not [string]::IsNullOrWhiteSpace($install)
}

function Write-Manifest([string]$Directory, [System.Collections.IDictionary]$Data) {
    $entries = @()
    foreach ($file in (Get-ChildItem $Directory -Recurse -File | Sort-Object FullName)) {
        if ($file.Name -eq 'engine.json' -and $file.DirectoryName -eq $Directory) { continue }
        $relative = $file.FullName.Substring($Directory.Length + 1).Replace('\', '/')
        $entries += [ordered]@{
            path   = $relative
            bytes  = $file.Length
            sha256 = (Get-FileHash $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
    # Keep a stable key order; ConvertTo-Json renders an ordered dictionary in insertion order.
    $manifest = [ordered]@{}
    foreach ($key in $Data.Keys) { $manifest[$key] = $Data[$key] }
    $manifest['files'] = $entries
    $json = ($manifest | ConvertTo-Json -Depth 8) + "`n"
    [IO.File]::WriteAllText((Join-Path $Directory 'engine.json'), $json, (New-Object System.Text.UTF8Encoding($false)))
}

function Copy-Notices([string]$Directory) {
    # GPL v3 source/notice obligations for the vendored upstream code, plus the third-party
    # inventory and StructLinq MIT text. Keep the file names explicit in the layout.
    $licenses = Join-Path $Directory 'licenses'
    New-Item -ItemType Directory -Force -Path $licenses | Out-Null
    $map = @(
        @{ Source = (Join-Path $repo 'LICENSE'); Name = 'BiliLiveLoom-GPL-3.0-or-later.txt' },
        @{ Source = (Join-Path $native 'upstream\LICENSE-BililiveRecorder'); Name = 'BililiveRecorder-GPL-3.0.txt' },
        @{ Source = (Join-Path $native 'upstream\NOTICE.md'); Name = 'BililiveRecorder-NOTICE.md' },
        @{ Source = (Join-Path $native 'upstream\DEPENDENCIES.md'); Name = 'DEPENDENCIES.md' },
        @{ Source = (Join-Path $native 'upstream\SNAPSHOT.md'); Name = 'BililiveRecorder-SNAPSHOT.md' }
    )
    foreach ($item in $map) {
        if (Test-Path $item.Source) { Copy-Item $item.Source (Join-Path $licenses $item.Name) -Force }
        else { throw "License/notice file not found (a distributable engine layout must include it): $($item.Source)" }
    }
}

function Publish-Aot {
    $target = Join-Path $OutputRoot "$Runtime\aot"
    $publishDir = Join-Path $publishRoot "aot-$Runtime"
    $log = Join-Path $artifacts 'engine-build-aot.log'
    if (Test-Path $target) { Remove-Item -Recurse -Force $target }
    if (Test-Path $publishDir) { Remove-Item -Recurse -Force $publishDir }

    Write-Host "== NativeAOT publish ($Runtime, $Configuration) =="
    & $Dotnet publish $csproj -r $Runtime -c $Configuration -p:PublishAot=true -p:NativeLib=Shared -p:IlcGenerateStackTraceData=false -o $publishDir *> $log
    $exit = $LASTEXITCODE
    $ilWarnings = 0
    if (Test-Path $log) {
        $ilWarnings = @(Select-String -Path $log -Pattern 'warning IL\d+|warning AOT\d+' -ErrorAction SilentlyContinue).Count
    }
    Write-Host "AOT publish exit=$exit; IL/AOT warning lines=$ilWarnings (log: $log)"

    $nativeDll = Join-Path $publishDir 'BililiveFlvEngine.dll'
    $stillManaged = Test-Path (Join-Path $publishDir 'BililiveFlvEngine.runtimeconfig.json')
    if ($exit -ne 0 -or -not (Test-Path $nativeDll) -or $stillManaged) {
        $reason = if ($stillManaged) { 'publish output is still a managed assembly (no native link)' } else { "publish failed (exit $exit)" }
        if (Test-Path $log) { Get-Content $log -Tail 8 | ForEach-Object { Write-Host "  $_" } }
        return [pscustomobject]@{ Succeeded = $false; Mode = 'Aot'; Log = $log; ExitCode = $exit; IlWarnings = $ilWarnings; Reason = $reason }
    }

    if ($FailOnAotWarnings -and $ilWarnings -gt 0) {
        return [pscustomobject]@{ Succeeded = $false; Mode = 'Aot'; Log = $log; ExitCode = $exit; IlWarnings = $ilWarnings; Reason = "IL/AOT warnings present ($ilWarnings warning lines)" }
    }

    New-Item -ItemType Directory -Force -Path $target | Out-Null
    Copy-Item $nativeDll (Join-Path $target 'BililiveFlvEngine.dll') -Force
    foreach ($extra in @('BililiveFlvEngine.pdb')) {
        if (Test-Path (Join-Path $publishDir $extra)) { Copy-Item (Join-Path $publishDir $extra) (Join-Path $target $extra) -Force }
    }
    Copy-Item $header (Join-Path $target 'blf_engine.h') -Force
    Copy-Notices $target

    $size = (Get-ChildItem $publishDir -File -Recurse | Measure-Object Length -Sum).Sum
    Write-Manifest $target ([ordered]@{
        schemaVersion   = 1
        mode            = 'aot'
        abiVersion      = $abiVersion
        runtimeIdentifier = $Runtime
        configuration   = $Configuration
        builtAtUtc      = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
        dotnetSdk       = $sdkVersion
        sourceCommit    = $sourceCommit
        nativeLibrary   = 'BililiveFlvEngine.dll'
        entryPoints     = @('blf_engine_version', 'blf_engine_start', 'blf_engine_stop', 'blf_engine_cut', 'blf_engine_wait', 'blf_engine_release', 'blf_engine_repair')
        load            = 'LoadLibrary(<this dir>\BililiveFlvEngine.dll) then GetProcAddress(blf_engine_*)'
        aotIlWarnings   = $ilWarnings
        verifiedByThisScript = $false
        verificationNote = 'Build only. Run scripts/verify-aot-host.ps1 on a machine with MSVC (the native CI job does) to prove the linked library runs.'
        publishPayloadBytes = [int64]$size
    })
    return [pscustomobject]@{ Succeeded = $true; Mode = 'Aot'; Log = $log; Target = $target; IlWarnings = $ilWarnings }
}

function Publish-HostFxr {
    $target = Join-Path $OutputRoot "$Runtime\hostfxr"
    $publishDir = Join-Path $publishRoot "hostfxr-$Runtime"
    $log = Join-Path $artifacts 'engine-build-hostfxr.log'
    if (Test-Path $target) { Remove-Item -Recurse -Force $target }
    if (Test-Path $publishDir) { Remove-Item -Recurse -Force $publishDir }

    Write-Host "== framework-dependent engine publish ($Runtime, $Configuration) =="
    & $Dotnet publish $csproj -c $Configuration -r $Runtime --no-self-contained -o $publishDir *> $log
    $exit = $LASTEXITCODE
    if ($exit -ne 0 -or -not (Test-Path (Join-Path $publishDir 'BililiveFlvEngine.runtimeconfig.json'))) {
        if (Test-Path $log) { Get-Content $log -Tail 8 | ForEach-Object { Write-Host "  $_" } }
        return [pscustomobject]@{ Succeeded = $false; Mode = 'HostFxr'; Log = $log; ExitCode = $exit; Reason = "engine publish failed (exit $exit)" }
    }

    $runtimeRoot = Join-Path $dotnetRoot 'shared\Microsoft.NETCore.App'
    if (-not (Test-Path $runtimeRoot)) { return [pscustomobject]@{ Succeeded = $false; Mode = 'HostFxr'; Log = $log; Reason = "no shared runtime under $runtimeRoot" } }
    $runtimeDir = Get-ChildItem $runtimeRoot -Directory | Where-Object { $_.Name -match '^10\.' } | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
    if ($null -eq $runtimeDir) { return [pscustomobject]@{ Succeeded = $false; Mode = 'HostFxr'; Log = $log; Reason = "no .NET 10 runtime under $runtimeRoot" } }

    $fxrRoot = Join-Path $dotnetRoot 'host\fxr'
    $fxrDir = $null
    if (Test-Path $fxrRoot) {
        $major = $runtimeDir.Name.Split('.')[0]
        $fxrDir = Get-ChildItem $fxrRoot -Directory | Where-Object { $_.Name -match "^$major\." } | Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
    }
    if ($null -eq $fxrDir) { return [pscustomobject]@{ Succeeded = $false; Mode = 'HostFxr'; Log = $log; Reason = "no hostfxr for the runtime under $fxrRoot" } }

    # The runtime lives under engine\runtime: hostfxr discovery in the Rust host checks
    # engine_dir\runtime, and the layout still works with an explicit DOTNET_ROOT.
    $engineTarget = Join-Path $target 'engine'
    New-Item -ItemType Directory -Force -Path $engineTarget | Out-Null
    Copy-Item (Join-Path $publishDir '*') $engineTarget -Recurse -Force
    $runtimeTarget = Join-Path $engineTarget "runtime\shared\Microsoft.NETCore.App\$($runtimeDir.Name)"
    New-Item -ItemType Directory -Force -Path $runtimeTarget | Out-Null
    Copy-Item (Join-Path $runtimeDir.FullName '*') $runtimeTarget -Recurse -Force
    $fxrTarget = Join-Path $engineTarget "runtime\host\fxr\$($fxrDir.Name)"
    New-Item -ItemType Directory -Force -Path $fxrTarget | Out-Null
    Copy-Item (Join-Path $fxrDir.FullName '*') $fxrTarget -Recurse -Force
    Copy-Item $header (Join-Path $target 'blf_engine.h') -Force
    Copy-Notices $target

    Write-Manifest $target ([ordered]@{
        schemaVersion     = 1
        mode              = 'hostfxr'
        abiVersion        = $abiVersion
        runtimeIdentifier = $Runtime
        configuration     = $Configuration
        builtAtUtc        = [DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ')
        dotnetSdk         = $sdkVersion
        sourceCommit      = $sourceCommit
        dotnetRuntime     = $runtimeDir.Name
        hostfxrVersion    = $fxrDir.Name
        engineDir         = 'engine'
        runtimeDir        = 'engine/runtime'
        hostfxr           = "engine/runtime/host/fxr/$($fxrDir.Name)/hostfxr.dll"
        runtimeConfig     = 'engine/BililiveFlvEngine.runtimeconfig.json'
        environment       = [ordered]@{ DOTNET_ROOT = '<absolute path to this layout>\engine\runtime'; DOTNET_MULTILEVEL_LOOKUP = '0' }
        rustHostEnv       = [ordered]@{ BILILIVELOOM_NATIVE_ENGINE_DIR = '<absolute path to this layout>\engine' }
        load              = 'hostfxr_initialize_for_runtime_config(engine\BililiveFlvEngine.runtimeconfig.json) -> hdt_load_assembly_and_get_function_pointer("BililiveFlvEngine.EngineNative, BililiveFlvEngine", <managed blf_engine_* name>, UNMANAGEDCALLERSONLY_METHOD)'
        verifiedByThisScript = $false
        verificationNote  = 'Layout validated by the hostfxr C host in native CI/local runs; DOTNET_ROOT must point at engine\runtime so no user-installed .NET is needed. The Rust host can discover the runtime from BILILIVELOOM_NATIVE_ENGINE_DIR=engine.'
    })
    return [pscustomobject]@{ Succeeded = $true; Mode = 'HostFxr'; Log = $log; Target = $target }
}

$result = $null
if ($Mode -eq 'Aot' -or ($Mode -eq 'Auto' -and (Test-MsvcInstalled))) {
    $result = Publish-Aot
    if (-not $result.Succeeded -and $Mode -eq 'Auto') {
        Write-Warning "NativeAOT build did not complete ($($result.Reason)); falling back to the bundled hostfxr layout."
        $result = $null
    }
}
elseif ($Mode -eq 'Auto') {
    Write-Host 'MSVC C++ toolchain not detected; NativeAOT requires it. Building the bundled hostfxr runtime layout instead.'
}
if ($null -eq $result) { $result = Publish-HostFxr }

if (-not $result.Succeeded) {
    Write-Host "ENGINE BUILD FAILED: mode=$($result.Mode) reason=$($result.Reason) log=$($result.Log)"
    exit 1
}

$total = (Get-ChildItem $result.Target -Recurse -File | Measure-Object Length -Sum)
Write-Host "engine layout: $($result.Target) (mode=$($result.Mode), abi=$abiVersion, files=$($total.Count), bytes=$($total.Sum))"
Write-Host "manifest: $(Join-Path $result.Target 'engine.json')"
Write-Host 'ENGINE BUILD OK'
exit 0
