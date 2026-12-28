param(
  [string]$Ffmpeg,
  [string]$SourceFlv
)

$ErrorActionPreference = 'Stop'
$base = Split-Path -Parent $PSScriptRoot
$repo = Split-Path -Parent (Split-Path -Parent $base)
$workspace = Split-Path -Parent $repo
if (-not $Ffmpeg) {
  $Ffmpeg = Join-Path $workspace '.dev-toolchains\ffmpeg-bundled\ffmpeg.exe'
}
if (-not $SourceFlv) {
  $SourceFlv = Join-Path $repo 'native\fixtures\sample20s.flv'
}
$fixtures = Join-Path $base 'fixtures'
$logPath = Join-Path $base 'logs\fixture-generation.log'
New-Item -ItemType Directory -Force -Path (Split-Path -Parent $logPath) | Out-Null
if (Test-Path -LiteralPath $fixtures) {
  Remove-Item -LiteralPath $fixtures -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $fixtures, (Join-Path $fixtures 'hls_ts'), (Join-Path $fixtures 'hls_fmp4') | Out-Null
$log = New-Object System.Collections.Generic.List[string]

function Invoke-Logged {
  param([string]$Label, [string[]]$Arguments, [string]$WorkingDirectory = '')
  # Windows PowerShell 5.1 surfaces native stderr through the error stream;
  # keep warnings from terminating the script. Success is decided solely by
  # ffmpeg's exit code below.
  $ErrorActionPreference = 'Continue'
  $display = "ffmpeg " + ($Arguments -join ' ')
  if ($WorkingDirectory) { $display = "[cwd=$WorkingDirectory] " + $display }
  $log.Add("== $Label =="); $log.Add("> $display")
  $output = @()
  if ($WorkingDirectory) {
    Push-Location -LiteralPath $WorkingDirectory
    try { $output = & $Ffmpeg @Arguments 2>&1 | ForEach-Object { "$_" }; $code = $LASTEXITCODE }
    finally { Pop-Location }
  } else {
    $output = & $Ffmpeg @Arguments 2>&1 | ForEach-Object { "$_" }; $code = $LASTEXITCODE
  }
  $output | ForEach-Object { $log.Add($_) }
  $log.Add("exit=$code")
  if ($code -ne 0) {
    [IO.File]::WriteAllLines($logPath, $log)
    throw "$Label failed with exit $code"
  }
}

$common = @('-hide_banner', '-nostdin', '-y', '-v', 'warning')
Copy-Item -LiteralPath $SourceFlv -Destination (Join-Path $fixtures 'h264_aac_20s.flv')
$source = Join-Path $fixtures 'h264_aac_20s.flv'

Invoke-Logged 'HLS TS (H.264/AAC copy, 4s)' ($common + @(
  '-i', $source, '-c', 'copy', '-f', 'hls', '-hls_time', '4', '-hls_list_size', '0',
  '-hls_playlist_type', 'vod',
  '-hls_segment_filename', (Join-Path $fixtures 'hls_ts\seg_%03d.ts'),
  (Join-Path $fixtures 'hls_ts\index.m3u8')
))

# FFmpeg writes a relative hls_fmp4_init_filename in the process CWD, so run
# this one from the playlist directory. init.mp4 must be next to the playlist.
Invoke-Logged 'HLS fMP4 (H.264/AAC copy, 4s)' ($common + @(
  '-i', $source, '-c', 'copy', '-f', 'hls', '-hls_time', '4', '-hls_list_size', '0',
  '-hls_playlist_type', 'vod', '-hls_segment_type', 'fmp4',
  '-hls_fmp4_init_filename', 'init.mp4',
  '-hls_segment_filename', 'seg_%03d.m4s', 'index.m3u8'
)) (Join-Path $fixtures 'hls_fmp4')

$hevcMp4 = Join-Path $fixtures 'hevc_aac_4s.mp4'
Invoke-Logged 'HEVC/AAC 4s source' ($common + @(
  '-f', 'lavfi', '-i', 'testsrc2=size=160x120:rate=15',
  '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100',
  '-t', '4', '-c:v', 'libx265', '-preset', 'ultrafast',
  '-x265-params', 'log-level=error', '-pix_fmt', 'yuv420p',
  '-g', '30', '-keyint_min', '30',
  '-tag:v', 'hvc1', '-c:a', 'aac', '-b:a', '32k', '-shortest', $hevcMp4
))
Invoke-Logged 'HEVC/AAC 4s Enhanced-FLV' ($common + @(
  '-i', $hevcMp4, '-map', '0:v:0', '-map', '0:a:0?', '-c', 'copy', '-f', 'flv',
  (Join-Path $fixtures 'hevc_aac_4s.flv')
))

$av1Mp4 = Join-Path $fixtures 'av1_aac_4s.mp4'
Invoke-Logged 'AV1/AAC 4s source' ($common + @(
  '-f', 'lavfi', '-i', 'testsrc2=size=160x120:rate=15',
  '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=44100',
  '-t', '4', '-c:v', 'libsvtav1', '-preset', '12', '-crf', '50',
  '-pix_fmt', 'yuv420p', '-g', '30', '-c:a', 'aac', '-b:a', '32k',
  '-shortest', $av1Mp4
))
Invoke-Logged 'AV1/AAC 4s Enhanced-FLV' ($common + @(
  '-i', $av1Mp4, '-map', '0:v:0', '-map', '0:a:0?', '-c', 'copy', '-f', 'flv',
  (Join-Path $fixtures 'av1_aac_4s.flv')
))

Invoke-Logged 'Audio-only 20s FLV' ($common + @(
  '-i', $source, '-vn', '-c:a', 'copy', '-f', 'flv', (Join-Path $fixtures 'audio_only_20s.flv')
))

$bytes = [IO.File]::ReadAllBytes($source)
$cut = 600000
if ($bytes.Length -lt $cut) { throw "source fixture is shorter than $cut bytes" }
[IO.File]::WriteAllBytes((Join-Path $fixtures 'h264_aac_20s_truncated.flv'), $bytes[0..($cut - 1)])
$log.Add("== Truncated H.264/AAC FLV ==")
$log.Add("first $cut bytes of h264_aac_20s.flv (deliberately cuts the final tags)")

$log.Add('== Fixtures ==')
Get-ChildItem -LiteralPath $fixtures -Recurse -File | Sort-Object FullName | ForEach-Object {
  $log.Add(("{0}  {1}" -f $_.FullName.Substring($fixtures.Length + 1), $_.Length))
}
[IO.File]::WriteAllLines($logPath, $log)
Write-Output "Fixtures generated under $fixtures"
Get-ChildItem -LiteralPath $fixtures -Recurse -File | Sort-Object FullName | ForEach-Object {
  "{0}  {1}" -f $_.FullName.Substring($fixtures.Length + 1), $_.Length
}
