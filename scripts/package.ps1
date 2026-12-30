param(
    [string]$Version = "0.1.0-alpha-1229",
    [string]$ToolsDir = "",
    [string]$MpvDir = "",
    [string]$EngineDir = "",
    [switch]$SkipBuild,
    [switch]$AllowMissingEngine,
    [switch]$AllowMissingTools
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$buildDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
Set-Location $root

if ($Version -notmatch '^[a-zA-Z0-9][a-zA-Z0-9._-]*$') {
    throw "Invalid package version: $Version"
}
$requiredTools = @("ffmpeg.exe", "ffprobe.exe", "DanmakuFactory.exe", "biliup.exe", "mesio.exe")
if (-not $ToolsDir) { $ToolsDir = Join-Path $root "tools" }
if (-not $MpvDir) { $MpvDir = $ToolsDir }
$missing = @($requiredTools | Where-Object {
    -not (Test-Path -LiteralPath (Join-Path $ToolsDir $_) -PathType Leaf)
})
$hasMpv = Test-Path -LiteralPath (Join-Path $MpvDir "mpv.exe") -PathType Leaf
if (-not $hasMpv) {
    $missing += "mpv.exe"
}
if ($missing.Count -gt 0) {
    $message = "Missing portable executables: " + ($missing -join ", ")
    if (-not $AllowMissingTools) { throw "$message. Supply -ToolsDir and use -MpvDir if mpv is in a separate directory." }
    Write-Warning $message
}

if (-not $SkipBuild) {
    cargo build --release -p bililiveloom-desktop --bin BiliLiveLoom
    if ($LASTEXITCODE -ne 0) { throw "release build failed" }
}

$name = "BiliLiveLoom-$Version-win-x64"
$dist = Join-Path $root "dist"
$stage = Join-Path $dist $name
$packageTools = Join-Path $stage "tools"
$zip = Join-Path $dist "$name.zip"

foreach ($existing in @($stage, $zip, "$zip.sha256")) {
    if (Test-Path -LiteralPath $existing) { throw "Package output already exists: $existing" }
}
New-Item -ItemType Directory -Force -Path $stage | Out-Null
New-Item -ItemType Directory -Force -Path $packageTools | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage "docs") | Out-Null

Copy-Item (Join-Path $buildDir "release\BiliLiveLoom.exe") (Join-Path $stage "BiliLiveLoom.exe")
foreach ($file in @("LICENSE", "README.md")) {
    Copy-Item (Join-Path $root $file) (Join-Path $stage $file)
}
# Release notes live in the repository / GitHub Releases, not in the portable archive.
Get-ChildItem -Path (Join-Path $root "docs") | Where-Object { $_.Name -ne "releases" } |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $stage "docs") -Recurse }

$excludedTools = '^(brec(\.exe)?|bililive-v[23]|bililive|bililive-flv|bililive_flv|bililive-engine|BililiveRecorder\.Cli(\.exe)?|recorder_v2)$'
if (Test-Path -LiteralPath $ToolsDir -PathType Container) {
    Get-ChildItem -LiteralPath $ToolsDir | Where-Object { $_.Name -notmatch $excludedTools } | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $packageTools $_.Name) -Recurse
    }
}
if ($hasMpv) {
    # Keep the player and its app-local DLLs together under tools/.
    Get-ChildItem -LiteralPath $MpvDir -File | Where-Object {
        $_.Name -in @("mpv.exe", "mpv.com") -or $_.Extension -eq ".dll"
    } | Copy-Item -Destination $packageTools -Force
    $mpvBuild = Join-Path $MpvDir "build-details.md"
    if (Test-Path -LiteralPath $mpvBuild -PathType Leaf) {
        Copy-Item -LiteralPath $mpvBuild -Destination (Join-Path $stage "docs/mpv-build-details.md")
    }
}
$toolsNote = if ($missing.Count -eq 0) {
    "已附 FFmpeg、FFprobe、DanmakuFactory、mesio、biliup、mpv 及其运行库，位于 tools/。"
} else {
    "此测试包缺少以下二进制文件，需另行配置：" + ($missing -join "、")
}

# Ship the embedded BililiveRecorder engine in the same layout the loader
# resolves under tools/bililive-engine. NativeAOT is preferred; a hostfxr layout
# must include its app-local runtime/ (engine/runtime in native/dist).
$engineSource = ""
if ($EngineDir) {
    $candidate = $EngineDir
    if (Test-Path (Join-Path $candidate "engine\BililiveFlvEngine.dll")) {
        $candidate = Join-Path $candidate "engine"
    }
    if (-not (Test-Path (Join-Path $candidate "BililiveFlvEngine.dll"))) {
        throw "EngineDir does not contain BililiveFlvEngine.dll: $EngineDir"
    }
    $engineSource = $candidate
} else {
    foreach ($candidate in @(
        (Join-Path $root "native\dist\engine\win-x64\aot"),
        (Join-Path $root "native\dist\engine\win-x64\hostfxr\engine")
    )) {
        if (Test-Path (Join-Path $candidate "BililiveFlvEngine.dll")) {
            $engineSource = $candidate
            break
        }
    }
}
$engineLayout = ""
if ($engineSource) {
    $engineTarget = Join-Path $packageTools "bililive-engine"
    New-Item -ItemType Directory -Force -Path $engineTarget | Out-Null
    Copy-Item (Join-Path $engineSource "*") $engineTarget -Recurse -Force
    if (Test-Path (Join-Path $engineSource "BililiveFlvEngine.runtimeconfig.json")) {
        if (-not (Test-Path (Join-Path $engineSource "runtime\host\fxr"))) {
            throw "hostfxr engine layout is missing its app-local runtime/: $engineSource"
        }
        $layoutRoot = Split-Path -Parent $engineSource
        foreach ($extra in @("blf_engine.h", "engine.json", "licenses")) {
            $from = Join-Path $layoutRoot $extra
            $to = Join-Path $engineTarget $extra
            if ((Test-Path $from) -and -not (Test-Path $to)) {
                Copy-Item $from $to -Recurse -Force
            }
        }
        $engineLayout = "hostfxr"
    } else {
        $engineLayout = "NativeAOT"
    }
    Write-Host "Embedded engine: $engineSource ($engineLayout) -> tools/bililive-engine"
} elseif ($AllowMissingEngine) {
    Write-Warning "Embedded BililiveRecorder engine not included (-AllowMissingEngine); the 录播姬 engine will be unavailable and rooms will fall back to FFmpeg."
} else {
    throw "Embedded BililiveRecorder engine artifact not found. Build it with native\scripts\build-engine.ps1 -Mode Auto, pass -EngineDir <layout>\engine, or use -AllowMissingEngine only for non-release testing."
}
$engineNote = if ($engineLayout) {
    "内嵌录播姬引擎：$engineLayout 布局，位于 tools/bililive-engine。"
} else {
    "本次打包未包含内嵌录播姬引擎（仅测试用 -AllowMissingEngine）。"
}

$readme = @"
BiliLiveLoom $Version - Windows x64 便携版

完整解压后运行 BiliLiveLoom.exe。

$toolsNote
$engineNote

- 便携版的数据保存在应用文件夹（BiliLiveLoom.exe 所在目录）。请解压到可写目录。更新已有安装前请退出程序，并保留 settings.json、录制目录和其他数据。
- 直播录制只支持 B 站。默认使用 FFmpeg 引擎，也可在 设置 -> 直播录制 选择 mesio（实验性，本包随附 tools/mesio.exe）或录播姬（内嵌引擎，随包分发，只录制 FLV，支持仅音频）；选择并保存后应用会自动运行所选引擎，无需手动启动录制器。引擎可按房间覆盖，非 FFmpeg 房间失败时最多自动回退一次 FFmpeg。外部录播姬可通过 WebHook 接入；内置的录播姬 v2 CLI/daemon 与旧 CLI 引擎已移除，不会作为回退启动。
- 登录由 biliup 管理。手动投稿前请从侧栏「账户」登录。
- 可在「设置 → 工具与引擎」查看工具与引擎的探测结果和路径，在「直播录制 → 监控室」查看 mpv 的检测结果。
- 架构、设计取舍、第三方组件与已知边界见 docs/DESIGN.md、docs/PRODUCT.md、docs/THIRD_PARTY.md。
- 本目录随附第三方程序，各自许可证与来源见 docs\THIRD_PARTY.md；项目自身为 GPL-3.0-or-later。

不要在程序运行时移动或删除 tools/。录制保存目录（默认应用文件夹内的 recordings/）会包含各录制引擎的录制文件与日志。内嵌录播姬引擎固定从随包 tools/bililive-engine 加载，没有手动目录设置。
"@
Set-Content -Path (Join-Path $stage "QUICKSTART.txt") -Value $readme -Encoding UTF8

# SHA-256 for every shipped file except the manifest itself.
$manifest = Join-Path $stage "SHA256SUMS.txt"
$lines = Get-ChildItem -Path $stage -Recurse -File | Where-Object { $_.FullName -ne $manifest } |
    Sort-Object FullName |
    ForEach-Object {
        $rel = $_.FullName.Substring($stage.Length + 1).Replace('\', '/')
        "{0}  {1}" -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $rel
    }
Set-Content -Path $manifest -Value $lines -Encoding ASCII

Compress-Archive -Path $stage -DestinationPath $zip -CompressionLevel Optimal
$zipHash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -Path "$zip.sha256" -Value "$zipHash  $name.zip" -Encoding ASCII

Write-Host "Packaged: $stage"
Write-Host "Archive:  $zip"
Write-Host "SHA-256:  $zipHash"
