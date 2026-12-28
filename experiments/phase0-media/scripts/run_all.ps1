param(
  [string]$Python
)

$ErrorActionPreference = 'Stop'
$base = Split-Path -Parent $PSScriptRoot
$logs = Join-Path $base 'logs'

if (-not $Python) {
  $candidates = @(
    $env:DSH_PYTHON,
    (Join-Path $env:USERPROFILE '.dsh\dsh-runtimes\dsh-primary-runtime\dependencies\python\python.exe'),
    'python'
  )
  foreach ($candidate in $candidates) {
    if (-not $candidate) { continue }
    $command = Get-Command $candidate -ErrorAction SilentlyContinue
    if ($command) { $Python = $command.Source; break }
  }
}
if (-not $Python -or -not (Test-Path -LiteralPath $Python)) {
  throw 'Python 3.10+ not found. Pass -Python <path> (this spike used the DSH bundled Python 3.12).'
}

function Invoke-Step {
  param([string]$Label, [string[]]$Arguments, [string]$LogName, [string]$Interpreter)
  Write-Output "== $Label =="
  & $Interpreter @Arguments 2>&1 | Tee-Object -FilePath (Join-Path $logs $LogName)
  if ($LASTEXITCODE -ne 0) {
    throw "$Label failed with exit code $LASTEXITCODE"
  }
}

Invoke-Step 'Generate fixtures' @(
  '-NoProfile', '-ExecutionPolicy', 'Bypass',
  '-File', (Join-Path $PSScriptRoot 'generate_fixtures.ps1')
) 'generate-fixtures-run.log' 'powershell.exe'
Invoke-Step 'FFmpeg remux/pipe/segmentation matrix' @(
  (Join-Path $PSScriptRoot 'run_ffmpeg_matrix.py')
) 'run-ffmpeg-matrix.log' $Python
Invoke-Step 'Host FLV splitter proof' @(
  (Join-Path $PSScriptRoot 'run_flv_split_suite.py')
) 'run-flv-split-suite.log' $Python
Invoke-Step 'mesio matrix' @(
  (Join-Path $PSScriptRoot 'run_mesio_matrix.py')
) 'run-mesio-matrix.log' $Python

Write-Output 'PHASE-0 MEDIA REPRODUCTION OK'
