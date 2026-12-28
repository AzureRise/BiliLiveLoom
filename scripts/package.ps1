param(
    [string]$Version = "0.1.0-alpha-1229",
    [string]$ToolsDir = "",
    [string]$EngineDir = "",
    [switch]$SkipBuild,
    [switch]$AllowMissingEngine
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$buildDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
Set-Location $root

if (-not $SkipBuild) {
    cargo build --release -p bililiveloom-desktop --bin BiliLiveLoom
    if ($LASTEXITCODE -ne 0) { throw "release build failed" }
}

$name = "BiliLiveLoom-$Version-win-x64"
$dist = Join-Path $root "dist"
$stage = Join-Path $dist $name
$zip = Join-Path $dist "$name.zip"

# Only the generated staging folder is removed; source and unrelated files stay.
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage "tools") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $stage "docs") | Out-Null

Copy-Item (Join-Path $buildDir "release\BiliLiveLoom.exe") (Join-Path $stage "BiliLiveLoom.exe")
foreach ($file in @("LICENSE", "README.md")) {
    Copy-Item (Join-Path $root $file) (Join-Path $stage $file)
}
# Release notes live in the repository / GitHub Releases, not in the portable archive.
Get-ChildItem -Path (Join-Path $root "docs") | Where-Object { $_.Name -ne "releases" } |
    ForEach-Object { Copy-Item $_.FullName (Join-Path $stage "docs") -Recurse }

$excludedTools = '^(brec(\.exe)?|bililive-v[23]|bililive|bililive-flv|bililive_flv|bililive-engine|BililiveRecorder\.Cli(\.exe)?|recorder_v2)$'
if ($ToolsDir) {
    if (-not (Test-Path $ToolsDir)) { throw "ToolsDir not found: $ToolsDir" }
    Get-ChildItem -Path $ToolsDir | Where-Object { $_.Name -notmatch $excludedTools } | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $stage "tools\$($_.Name)") -Recurse
    }
} elseif (Test-Path (Join-Path $root "tools")) {
    Get-ChildItem -Path (Join-Path $root "tools") | Where-Object { $_.Name -notmatch $excludedTools } | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $stage "tools\$($_.Name)") -Recurse
    }
} else {
    Write-Warning "No tools directory supplied. The application will use configured paths / PATH."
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
    $engineTarget = Join-Path $stage "tools\bililive-engine"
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

运行 BiliLiveLoom.exe。tools/ 中的 FFmpeg、FFprobe、DanmakuFactory、mesio、biliup 与 tools/bililive-engine 内嵌录播姬引擎会被自动发现。
$engineNote

- 便携版默认数据目录为应用文件夹（BiliLiveLoom.exe 所在目录）：settings.json、downloads/、output/、recordings/、logs/ 均位于应用文件夹内；可用环境变量 BLT_DATA_DIR 覆盖。
- 直播录制只支持 B 站。默认使用 FFmpeg 引擎，也可在 设置 -> 直播录制 选择 mesio（实验性，本包随附 tools/mesio.exe）或录播姬（内嵌引擎，随包分发，只录制 FLV，支持仅音频）；选择并保存后应用会自动运行所选引擎，无需手动启动录制器。引擎可按房间覆盖，非 FFmpeg 房间失败时最多自动回退一次 FFmpeg。外部录播姬可通过 WebHook 接入；内置的录播姬 v2 CLI/daemon 与旧 CLI 引擎已移除，不会作为回退启动。
- 登录/上传由 biliup 管理，本应用不保存 Cookie；请先在侧栏 工具 -> B站上传 中打开登录终端完成扫码，再刷新登录态、只读预检并上传。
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

if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path $stage -DestinationPath $zip -CompressionLevel Optimal
$zipHash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLowerInvariant()
Set-Content -Path "$zip.sha256" -Value "$zipHash  $name.zip" -Encoding ASCII

Write-Host "Packaged: $stage"
Write-Host "Archive:  $zip"
Write-Host "SHA-256:  $zipHash"
