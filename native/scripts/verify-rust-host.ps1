# Gates the Rust in-process host (crates/bililiveloom-core/src/native_engine.rs) against a
# built engine layout by running:
#   cargo test -p bililiveloom-core --test native_engine_host -- --nocapture
# and FAILING unless every #[test] in native_engine_host.rs actually ran. The tests print
# "skipped: native engine artifacts not built" and return early when the engine env/DLL is
# missing; this script treats that message (or an unexpected passed/ignored count) as a
# failure so CI cannot silently skip the Rust gate.
#
# Used by .github/workflows/native.yml after each layout is built:
#   verify-rust-host.ps1 -Mode Aot     -LayoutDir native/dist/engine/win-x64/aot
#   verify-rust-host.ps1 -Mode HostFxr -LayoutDir native/dist/engine/win-x64/hostfxr
#
# Mode Aot: -LayoutDir holds BililiveFlvEngine.dll without a .runtimeconfig.json. The DLL
# alone is copied to native/artifacts/rust-host-gate/aot-engine and
# BILILIVELOOM_NATIVE_ENGINE_DIR points there, so native_engine::load() must take the
# NativeAOT path (no managed assembly/runtimeconfig is available next to it).
# Mode HostFxr: -LayoutDir is the bundle root (or the engine dir itself).
# BILILIVELOOM_NATIVE_ENGINE_DIR=<layout>\engine (DLL + runtimeconfig) and
# BILILIVELOOM_NATIVE_RUNTIME_DIR=<layout>\engine\runtime (host/fxr + shared framework).
#
# Outputs native/artifacts/rust-host-{aot,hostfxr}.log. Exit 0 only when the cargo test
# command succeeds and all expected tests are reported as passed with zero ignored/skipped.
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [ValidateSet('Aot', 'HostFxr')]
    [string]$Mode,
    [string]$LayoutDir = '',
    [string]$Cargo = '',
    [int]$ExpectedTests = 0
)

$ErrorActionPreference = 'Stop'
$native = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $native -Parent
$workspace = Split-Path $repo -Parent

function Resolve-Cargo {
    param([string]$Explicit)
    if (-not [string]::IsNullOrWhiteSpace($Explicit)) {
        if (-not (Test-Path $Explicit)) { throw "cargo not found: $Explicit" }
        return (Resolve-Path $Explicit).Path
    }
    $cmd = Get-Command cargo -ErrorAction SilentlyContinue
    if ($null -ne $cmd) { return $cmd.Source }
    # Local development toolchain (not part of the repo): set CARGO_HOME/RUSTUP_HOME and
    # put the MinGW linker used by the installed stable-gnu toolchain on PATH.
    $local = Join-Path $workspace '.dev-toolchains\rust\cargo\bin\cargo.exe'
    if (Test-Path $local) {
        if (-not $env:CARGO_HOME) { $env:CARGO_HOME = Join-Path $workspace '.dev-toolchains\rust\cargo' }
        if (-not $env:RUSTUP_HOME) { $env:RUSTUP_HOME = Join-Path $workspace '.dev-toolchains\rust\rustup' }
        $gccDir = Join-Path $workspace '.dev-toolchains\msys2\mingw64\bin'
        $env:PATH = "$(Split-Path $local);$gccDir;$env:PATH"
        return $local
    }
    throw 'cargo not found. Install the Rust toolchain (dtolnay/rust-toolchain@stable in CI) or pass -Cargo <path>.'
}

if ([string]::IsNullOrWhiteSpace($LayoutDir)) { $LayoutDir = Join-Path $native "dist\engine\win-x64\$($Mode.ToLowerInvariant())" }
$LayoutDir = [IO.Path]::GetFullPath($LayoutDir)
$cargoExe = Resolve-Cargo -Explicit $Cargo
if (-not (Test-Path $LayoutDir)) {
    throw "Engine layout not found: $LayoutDir. Build it first with scripts/build-engine.ps1 -Mode $Mode."
}
$artifacts = Join-Path $native 'artifacts'
New-Item -ItemType Directory -Force -Path $artifacts | Out-Null

if ($Mode -eq 'Aot') {
    $sourceDll = Join-Path $LayoutDir 'BililiveFlvEngine.dll'
    if (-not (Test-Path $sourceDll)) {
        throw "NativeAOT engine not found: $sourceDll. Build it first with scripts/build-engine.ps1 -Mode Aot on a machine with MSVC C++ build tools."
    }
    if (Test-Path (Join-Path $LayoutDir 'BililiveFlvEngine.runtimeconfig.json')) {
        throw "$LayoutDir is a managed/hostfxr layout (it has BililiveFlvEngine.runtimeconfig.json); -Mode Aot needs the linked NativeAOT shared library."
    }
    $engineEnvDir = Join-Path $artifacts 'rust-host-gate\aot-engine'
    if (Test-Path $engineEnvDir) { Remove-Item -Recurse -Force $engineEnvDir }
    New-Item -ItemType Directory -Force -Path $engineEnvDir | Out-Null
    Copy-Item $sourceDll (Join-Path $engineEnvDir 'BililiveFlvEngine.dll') -Force
    $env:BILILIVELOOM_NATIVE_ENGINE_DIR = $engineEnvDir
    Remove-Item Env:\BILILIVELOOM_NATIVE_RUNTIME_DIR -ErrorAction SilentlyContinue
    $logName = 'rust-host-aot.log'
}
else {
    $engineDir = Join-Path $LayoutDir 'engine'
    if (-not (Test-Path (Join-Path $engineDir 'BililiveFlvEngine.runtimeconfig.json'))) {
        if (Test-Path (Join-Path $LayoutDir 'BililiveFlvEngine.runtimeconfig.json')) { $engineDir = $LayoutDir }
    }
    if (-not (Test-Path (Join-Path $engineDir 'BililiveFlvEngine.dll')) -or -not (Test-Path (Join-Path $engineDir 'BililiveFlvEngine.runtimeconfig.json'))) {
        throw "Not a hostfxr engine layout (need engine\BililiveFlvEngine.dll + .runtimeconfig.json, or pass the engine directory itself): $LayoutDir"
    }
    $runtimeDir = Join-Path $engineDir 'runtime'
    if (-not (Test-Path (Join-Path $runtimeDir 'host\fxr')) -or -not (Test-Path (Join-Path $runtimeDir 'shared\Microsoft.NETCore.App'))) {
        throw "Bundled runtime not found under $runtimeDir (expected host\fxr and shared\Microsoft.NETCore.App)."
    }
    $env:BILILIVELOOM_NATIVE_ENGINE_DIR = $engineDir
    $env:BILILIVELOOM_NATIVE_RUNTIME_DIR = $runtimeDir
    $logName = 'rust-host-hostfxr.log'
}

$testFile = Join-Path $repo 'crates\bililiveloom-core\tests\native_engine_host.rs'
if (-not (Test-Path $testFile)) { throw "Rust host test file not found: $testFile" }
if ($ExpectedTests -le 0) {
    $ExpectedTests = ([regex]::Matches((Get-Content $testFile -Raw), '(?m)^[ \t]*#\[test\]')).Count
}
if ($ExpectedTests -lt 1) { throw "Could not determine the number of #[test] functions in $testFile" }
# Deleting tests must not silently weaken the mandatory host gate. New tests may
# raise the count; this floor is intentionally pinned to the current suite.
$minimumExpectedTests = 8
if ($ExpectedTests -lt $minimumExpectedTests) {
    throw "Rust host test count $ExpectedTests is below the pinned minimum $minimumExpectedTests; refusing to weaken the gate."
}

$logPath = Join-Path $artifacts $logName
$env:CARGO_TERM_COLOR = 'never'
Write-Host "== Rust host gate: cargo test -p bililiveloom-core --test native_engine_host -- --nocapture (mode=$Mode) =="
Write-Host "BILILIVELOOM_NATIVE_ENGINE_DIR=$($env:BILILIVELOOM_NATIVE_ENGINE_DIR)"
if ($env:BILILIVELOOM_NATIVE_RUNTIME_DIR) { Write-Host "BILILIVELOOM_NATIVE_RUNTIME_DIR=$($env:BILILIVELOOM_NATIVE_RUNTIME_DIR)" } else { Write-Host 'BILILIVELOOM_NATIVE_RUNTIME_DIR=(unset)' }

Push-Location $repo
try {
    # Cargo writes progress and compiler diagnostics to stderr. Windows PowerShell 5.1
    # turns redirected native stderr into ErrorRecords; with $ErrorActionPreference=Stop
    # that would abort on (for example) "Blocking waiting for file lock on build
    # directory". Let cargo finish and judge it by its exit code and the parsed output.
    $savedErrorPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $cargoExe test -p bililiveloom-core --test native_engine_host -- --nocapture *> $logPath
        $cargoExit = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $savedErrorPreference
    }
}
finally {
    Pop-Location
}
if (Test-Path $logPath) { Get-Content $logPath | ForEach-Object { Write-Host $_ } }
Write-Host "cargo test exit=$cargoExit (log: $logPath)"

if ($cargoExit -ne 0) {
    Write-Host "RUST HOST GATE FAILED: cargo test exited $cargoExit"
    exit 1
}

$text = Get-Content $logPath -Raw
$skipMarker = 'skipped: native engine artifacts not built'
$sawSkip = $text.Contains($skipMarker)
$passedTestLines = ([regex]::Matches($text, '(?m)^test [A-Za-z0-9_:]+ \.\.\. ok\b')).Count
$summaryPattern = 'test result: ok\. ' + $ExpectedTests + ' passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;'
$summaryOk = [regex]::IsMatch($text, $summaryPattern)
Write-Host "rust host gate: mode=$Mode engine=$($env:BILILIVELOOM_NATIVE_ENGINE_DIR) expected=$ExpectedTests passedTestLines=$passedTestLines resultSummaryOk=$summaryOk sawSkipMessage=$sawSkip"
if ($sawSkip -or -not $summaryOk -or $passedTestLines -ne $ExpectedTests) {
    Write-Host 'RUST HOST GATE FAILED: the Rust host tests did not all execute (a skip guard fired or the pass/ignore count differs).'
    exit 1
}
Write-Host "RUST HOST GATE OK: $ExpectedTests/$ExpectedTests Rust host tests passed against the $Mode layout; no skips"
exit 0
