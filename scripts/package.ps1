param(
    [string]$Version = "0.1.0-Beta-0101",
    [string]$ToolsDir = "",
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
$missing = @($requiredTools | Where-Object {
    -not (Test-Path -LiteralPath (Join-Path $ToolsDir $_) -PathType Leaf)
})
if ($missing.Count -gt 0) {
    $message = "Missing portable executables: " + ($missing -join ", ")
    if (-not $AllowMissingTools) { throw "$message. Supply -ToolsDir." }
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
foreach ($file in @("LICENSE", "README.md", "CHANGELOG.md", "SECURITY.md", "CONTRIBUTING.md")) {
    Copy-Item (Join-Path $root $file) (Join-Path $stage $file)
}
# Release notes live in the repository / GitHub Releases, not in the portable archive.
Get-ChildItem -Path (Join-Path $root "docs") | Where-Object { $_.Name -ne "releases" } |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $stage "docs") -Recurse }

$excludedTools = '^(brec(\.exe)?|bililive-v[23]|bililive|bililive-flv|bililive_flv|bililive-engine|BililiveRecorder\.Cli(\.exe)?|recorder_v2|mpv(\.exe|\.com)?|libmpv[^\\]*\.dll)$'
if (Test-Path -LiteralPath $ToolsDir -PathType Container) {
    Get-ChildItem -LiteralPath $ToolsDir | Where-Object { $_.Name -notmatch $excludedTools } | ForEach-Object {
        Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $packageTools $_.Name) -Recurse
    }
}
$toolsNote = if ($missing.Count -eq 0) {
    "已附 FFmpeg、FFprobe、DanmakuFactory、mesio、biliup 及其运行库，位于 tools/。"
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

- 请解压到新的可写目录，保留旧安装及数据。默认在程序所在目录保存设置、流程和录制记录。
- 软件设置与单房间配置自动保存，批量编辑先预览。检查并发只限制查询。磁盘空间阈值在通知设置中。队列总并发默认为 -1（不限）。
- 弹幕五类内容默认全部关闭。需要录制哪类内容，可到「设置 → 直播录制」直接选择。命名规则和投稿变量悬停显示含义。
- 「文件同步」是一级入口。自动化可调用工具预设和已保存的同步器。含自动投稿、WebDAV、下载或外部通知的流程仅可模拟。
- 可直接编辑多段切片或导入 LosslessCut 工程。使用外部编辑器需要另行安装。
- 直播录制支持 B 站，可选 FFmpeg、mesio 或内嵌录播姬。切换全局引擎后，新开录使用新配置。
- 从侧栏「账户」登录后可选择录制账户。投稿预览和记录在「B站投稿」页。
- 如果关闭主窗口时选择了后台运行，可从托盘还原窗口或退出程序。
- 可在「设置 → 工具与引擎」查看工具与引擎的探测结果和路径。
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
