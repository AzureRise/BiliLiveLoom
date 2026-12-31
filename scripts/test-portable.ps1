#requires -Version 7.2
# Only pass a trusted, locally built ZIP. Checksums detect packaging errors.
# -RunLocalFlows starts the packaged application and tools in a fresh directory.
param(
    [Parameter(Mandatory)][string]$Archive,
    [switch]$RunLocalFlows
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$zip = Get-Item -LiteralPath $Archive
if ($zip.Name -notmatch '^BiliLiveLoom-[a-zA-Z0-9._-]+-win-x64\.zip$') { throw 'Expected a Windows x64 portable ZIP' }
$checksum = (Get-Content -LiteralPath "$($zip.FullName).sha256" -TotalCount 1).Split(' ')[0]
if ((Get-FileHash -LiteralPath $zip.FullName -Algorithm SHA256).Hash -ne $checksum) { throw 'Bad ZIP checksum' }

# Exercise non-ASCII paths and spaces. Keep evidence in target, never open dist in place.
$work = Join-Path $root "target/便携 测试-$([guid]::NewGuid().ToString('N'))"
[IO.Compression.ZipFile]::ExtractToDirectory($zip.FullName, $work)
$dir = Join-Path $work $zip.BaseName
Write-Host "Test directory: $dir"
$manifest = Join-Path $dir 'SHA256SUMS.txt'
$files = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
foreach ($line in (Get-Content -LiteralPath $manifest)) {
    if ($line -notmatch '^([a-fA-F0-9]{64})  (.+)$') { throw 'Malformed manifest entry' }
    $expected = $Matches[1]
    $file = [IO.Path]::GetFullPath((Join-Path $dir $Matches[2]))
    if (!$file.StartsWith("$dir\", [StringComparison]::OrdinalIgnoreCase) -or !$files.Add($file) -or $file -eq $manifest) {
        throw "Invalid manifest path: $file"
    }
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $expected) { throw "Bad checksum for $file" }
}
if (@(Get-ChildItem -LiteralPath $work -Recurse -File -Force).Count -ne $files.Count + 1) { throw 'Unexpected files in ZIP' }
foreach ($rel in @('BiliLiveLoom.exe', 'tools/ffmpeg.exe', 'tools/ffprobe.exe', 'tools/mesio.exe',
                   'tools/biliup.exe', 'tools/DanmakuFactory.exe', 'tools/bililive-engine/BililiveFlvEngine.dll')) {
    if (!$files.Contains([IO.Path]::GetFullPath((Join-Path $dir $rel)))) { throw "Missing $rel" }
}
foreach ($rel in @('settings.json', 'instance.lock', 'flows.json', 'tasks.json', 'accounts.json', 'accounts',
                   'logs', 'recordings', 'recording', 'webhook-ledger.json', 'tools/mpv.exe', 'tools/mpv.com')) {
    if (Test-Path -LiteralPath (Join-Path $dir $rel)) { throw "Unexpected package content: $rel" }
}
Write-Host "Verified ZIP and $($files.Count) files including the embedded engine."
if (!$RunLocalFlows) { return }
if (!$IsWindows) { throw 'Launch check requires Windows.' }

$exe = Join-Path $dir 'BiliLiveLoom.exe'
$config = Join-Path $dir 'settings.json'
$flows = Join-Path $dir 'flows.json'
$tasks = Join-Path $dir 'tasks.json'
$archiveDir = Join-Path $dir '本地归档'

function Invoke-TestInstance([scriptblock]$Check) {
    $old = $env:BLT_NO_AUTO_RECORDER
    $oldData = $env:BLT_DATA_DIR
    $app = $null
    $stderrFile = Join-Path $work "startup-$([guid]::NewGuid()).log"
    try {
        $env:BLT_NO_AUTO_RECORDER = '1'
        $env:BLT_DATA_DIR = $dir
        $app = Start-Process -FilePath $exe -WorkingDirectory $dir -ArgumentList '--silent' -WindowStyle Hidden -RedirectStandardError $stderrFile -PassThru
        & $Check $app
        if ($app.HasExited) { throw "Unexpected app exit $($app.ExitCode)" }
    } finally {
        $env:BLT_NO_AUTO_RECORDER = $old
        $env:BLT_DATA_DIR = $oldData
        if ($app -and !$app.HasExited) {
            if (!$app.CloseMainWindow() -or !$app.WaitForExit(3000)) {
                if (!$app.HasExited) { $app.Kill(); $app.WaitForExit() }
            }
        }
        if (Test-Path -LiteralPath $stderrFile) { Get-Content -LiteralPath $stderrFile -Tail 8 | Write-Host }
    }
}

Invoke-TestInstance {
    param($process)
    for ($i = 0; $i -lt 100 -and !$process.HasExited -and !(Test-Path -LiteralPath $config); $i++) {
        Start-Sleep -Milliseconds 200
    }
    Start-Sleep -Seconds 3
    if ($process.HasExited) { throw 'Fresh startup failed' }
    $defaults = Get-Content -LiteralPath $config -Raw | ConvertFrom-Json
    $expected = @{
        recorder_max_concurrent = 3; recording_space_threshold_gib = 0; max_concurrent = -1
        recorder_danmaku_chat = $false; recorder_danmaku_gift = $false
        recorder_danmaku_superchat = $false; recorder_danmaku_guard = $false
        recorder_danmaku_room_change = $false; recorder_danmaku_server_timestamp = $true
        recorder_danmaku_raw = $false
        max_concurrent_encode = 1; max_concurrent_sync = 1; max_concurrent_upload = 1
        max_concurrent_download = 2; max_concurrent_other = 2
    }
    foreach ($key in $expected.Keys) {
        if ($defaults.$key -ne $expected[$key]) { throw "Unexpected default $key = $($defaults.$key)" }
    }
    if ($defaults.PSObject.Properties.Name -contains 'recorder_danmaku') { throw 'Unexpected master danmaku switch' }
    if ($defaults.records_dir -ne (Join-Path $dir 'recordings')) { throw 'Recordings are not portable' }
    Write-Host "Verified fresh startup and defaults: $($expected | ConvertTo-Json -Compress)"
}

# Seed an isolated pair of published workflows, then use the actual HTTP listener.
$settings = Get-Content -LiteralPath $config -Raw | ConvertFrom-Json
$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
try {
    $listener.Start()
    $port = $listener.LocalEndpoint.Port
} finally { $listener.Stop() }
$settings.webhook_port = $port
$settings | ConvertTo-Json -Depth 50 | Set-Content -LiteralPath $config -Encoding utf8NoBOM
$source = Join-Path $settings.records_dir '测试 片段_part001.flv'
$second = Join-Path $settings.records_dir '测试 片段_part002.flv'
$cover = Join-Path $settings.records_dir '测试 片段.cover.jpg'
& (Join-Path $dir 'tools/ffmpeg.exe') -nostdin -loglevel error -n -f lavfi -i 'color=black:s=160x90:r=25' -f lavfi -i 'anullsrc=sample_rate=44100:channel_layout=stereo' -t 2 -c:v libx264 -c:a aac $source
if ($LASTEXITCODE) { throw 'Sample generation failed' }
$original = (Get-FileHash -LiteralPath $source).Hash
Copy-Item -LiteralPath $source -Destination $second
& (Join-Path $dir 'tools/ffmpeg.exe') -nostdin -loglevel error -n -i $source -frames:v 1 -update 1 $cover
if ($LASTEXITCODE) { throw 'Cover generation failed' }
$originalCover = (Get-FileHash -LiteralPath $cover).Hash
$targetId = [guid]::NewGuid().ToString()
$presetsFile = Join-Path $dir 'presets.json'
$presets = if (Test-Path -LiteralPath $presetsFile) {
    Get-Content -LiteralPath $presetsFile -Raw | ConvertFrom-Json -AsHashtable
} else { @{} }
$presets.synchronizers = @(@{
    id = $targetId; name = '本地归档'
    target = @{ kind = 'local'; directory = $archiveDir; recursive = $true; conflict = 'skip' }
})
$presets | ConvertTo-Json -Depth 50 | Set-Content -LiteralPath $presetsFile -Encoding utf8NoBOM
$definitions = foreach ($kind in @('audio_extract', 'clip')) {
    $spec = if ($kind -eq 'audio_extract') {
        @{ kind = $kind; input = ''; output = '{stem}-{step}.mp3'; format = 'mp3' }
    } else {
        @{ kind = $kind; input = ''; output = '{stem}-{step}.mp4'; start_seconds = 0; duration_seconds = 1 }
    }
    $sync = @{ kind = 'sync'; source = ''; directory_target = $true; destination = $archiveDir }
    $flow = @{
        id = [guid]::NewGuid().ToString(); name = $kind; targets = @(@{ source = 'custom'; room_id = 5440 })
        whole = $false; title_filter = ''; minimum_mib = 0; limit = 0
        steps = @(
            @{ id = 'media'; name = $kind; action = @{ Task = $spec }; inputs = @('Video')
               after = @(); gate = 'Success'; retries = 0; clip_project = '' }
            @{ id = 'archive'; name = '本地同步'; action = @{ Task = $sync }; inputs = @(@{ Output = 'media' }, 'Cover')
               cover_required = $true; synchronizer = @{ id = $targetId; name = '本地归档' }
               after = @(); gate = 'Success'; retries = 0; clip_project = '' }
        )
    }
    @{ draft = $flow; published = $flow; version = 1; enabled = $true }
}
@{ list = $definitions; runs = @(); accepted = @() } | ConvertTo-Json -Depth 20 |
    Set-Content -LiteralPath $flows -Encoding utf8NoBOM
$event = @{
    id = 'test-1'; event = 'FileClosed'; roomId = 5440; filePath = $source
    time = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds(); title = '本地回归'; username = '测试'
}
$eventBody = $event | ConvertTo-Json -Compress
$event.id = 'test-2'
$event.filePath = $second
$secondBody = $event | ConvertTo-Json -Compress

function Send-TestEvent($Process, $Body = $eventBody) {
    for ($i = 0; $i -lt 60 -and !$Process.HasExited; $i++) {
        if (netstat.exe -ano -p tcp | Select-String "127\.0\.0\.1:$port\s+0\.0\.0\.0:0\s+\S+\s+$($Process.Id)\s*$") {
            Invoke-RestMethod -Uri "http://127.0.0.1:$port/webhook/custom" -NoProxy -MaximumRedirection 0 -TimeoutSec 10 -Method Post -ContentType 'application/json; charset=utf-8' -Body $Body | Out-Null
            return
        }
        Start-Sleep -Milliseconds 250
    }
    throw 'No test-owned loopback receiver'
}

function Get-CompletedTaskIds {
    $runs = (Get-Content -LiteralPath $flows -Raw | ConvertFrom-Json).runs
    $queue = (Get-Content -LiteralPath $tasks -Raw | ConvertFrom-Json).tasks
    if ($runs.Count -ne 4 -or $queue.Count -ne 8 -or @($queue | Where-Object status -ne 'succeeded').Count) {
        throw "Expected four completed runs and eight successful tasks. See $dir"
    }
    foreach ($run in $runs) {
        if ($null -eq $run.results.media.Success -or $null -eq $run.results.archive.Success -or $run.error) { throw "Failed run $($run.id)" }
    }
    return ($queue.id | Sort-Object) -join ','
}

Invoke-TestInstance {
    param($process)
    Send-TestEvent $process
    Send-TestEvent $process $secondBody
    Send-TestEvent $process
    for ($i = 0; $i -lt 180 -and !$process.HasExited; $i++) {
        $runs = (Get-Content -LiteralPath $flows -Raw | ConvertFrom-Json).runs
        if (@($runs | Where-Object { $null -ne $_.results.archive.Success }).Count -eq 4) { break }
        Start-Sleep -Milliseconds 250
    }
}
$ids = Get-CompletedTaskIds
Invoke-TestInstance {
    param($process)
    Send-TestEvent $process
    Send-TestEvent $process $secondBody
    Start-Sleep -Seconds 2
}
if ($ids -ne (Get-CompletedTaskIds)) { throw 'Duplicate event started new work after restart' }
if ($original -ne (Get-FileHash -LiteralPath $source).Hash) { throw 'Source was modified' }
if ($original -ne (Get-FileHash -LiteralPath $second).Hash) { throw 'Second source was modified' }
$covers = @(Get-ChildItem -LiteralPath $archiveDir -Filter '*.jpg' -File)
if ($covers.Count -ne 1 -or (Get-FileHash -LiteralPath $covers[0].FullName).Hash -ne $originalCover -or
    (Get-FileHash -LiteralPath $cover).Hash -ne $originalCover) { throw 'Expected one intact shared cover' }
foreach ($ext in @('mp3', 'mp4')) {
    $result = @(Get-ChildItem -LiteralPath $archiveDir -Filter "*.$ext" -File)
    if ($result.Count -ne 2) { throw "Expected two $ext files" }
    foreach ($item in $result) {
        $duration = & (Join-Path $dir 'tools/ffprobe.exe') -v error -show_entries format=duration -of default=nw=1:nk=1 $item.FullName
        if ($LASTEXITCODE -or [double]$duration -le 0) { throw "Unreadable $ext" }
        Write-Host "Verified $ext ($duration s)"
    }
}
Write-Host 'Passed: two workflows, two videos, eight tasks, one cover, repeated delivery and restart, originals unchanged.'
