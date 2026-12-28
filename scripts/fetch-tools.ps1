param(
    [string]$DestDir = "",
    [switch]$Force
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $DestDir) { $DestDir = Join-Path $root "tools" }
New-Item -ItemType Directory -Force -Path $DestDir | Out-Null

$lock = Get-Content (Join-Path $root "tools.lock.json") -Raw -Encoding UTF8 | ConvertFrom-Json
$mesio = $lock.mesio
if (-not $mesio -or -not $mesio.url -or -not $mesio.sha256) {
    throw "tools.lock.json is missing the mesio entry"
}

$target = Join-Path $DestDir $mesio.file
$expected = ([string]$mesio.sha256).ToLowerInvariant()

function Get-Sha256([string]$Path) {
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

if ((Test-Path -LiteralPath $target) -and -not $Force -and ((Get-Sha256 $target) -eq $expected)) {
    Write-Host "mesio $($mesio.version) already present: $target"
    exit 0
}

$temp = Join-Path $DestDir ("mesio.download." + [guid]::NewGuid().ToString("N"))
$ProgressPreference = "SilentlyContinue"
try {
    Write-Host "Downloading mesio $($mesio.version) from $($mesio.url)"
    Invoke-WebRequest -Uri $mesio.url -OutFile $temp -UseBasicParsing
    $actual = Get-Sha256 $temp
    if ($actual -ne $expected) {
        throw "mesio SHA256 mismatch: expected $expected, got $actual"
    }
    Move-Item -LiteralPath $temp -Destination $target -Force
} finally {
    if (Test-Path -LiteralPath $temp) {
        Remove-Item -LiteralPath $temp -Force -ErrorAction SilentlyContinue
    }
}

Write-Host "mesio $($mesio.version) ready: $target"
