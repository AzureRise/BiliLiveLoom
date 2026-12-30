param(
    [switch]$E2E,
    [switch]$Network
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

# Real-tool tests need FFmpeg/FFprobe, DanmakuFactory and biliup. Put them in
# .\tools\ next to the built exe, or set BLT_FFMPEG, BLT_FFPROBE, BLT_DANMAKU,
# BLT_BILIUP in the environment.
Write-Host "== core unit tests ==" -ForegroundColor Cyan
cargo test -p bililiveloom-core --lib
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

if ($E2E -or $env:BLT_E2E -eq "1") {
    $env:BLT_E2E = "1"
    if ($Network) { $env:BLT_E2E_NETWORK = "1" }
    Write-Host "== real-tool end-to-end tests ==" -ForegroundColor Cyan
    cargo test -p bililiveloom-core --test e2e_tools -- --test-threads=1 --nocapture
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo test -p bililiveloom-core --test size_segmentation_e2e -- --test-threads=1 --nocapture
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo test -p bililiveloom-core --test hls_reconnect -- --test-threads=1 --nocapture
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host "== desktop compile check ==" -ForegroundColor Cyan
cargo check -p bililiveloom-desktop --bins
exit $LASTEXITCODE
