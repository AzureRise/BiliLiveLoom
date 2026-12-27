param(
    [string]$Version = "0.1.0-alpha-1227",
    [string]$ToolsDir = "",
    [switch]$SkipBuild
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

if ($ToolsDir) {
    if (-not (Test-Path $ToolsDir)) { throw "ToolsDir not found: $ToolsDir" }
    Get-ChildItem -Path $ToolsDir | Where-Object { $_.Name -notmatch '^(brec(\.exe)?|bililive-v3)$' } | ForEach-Object {
        Copy-Item $_.FullName (Join-Path $stage "tools\$($_.Name)") -Recurse
    }
} elseif (Test-Path (Join-Path $root "tools")) {
    Copy-Item (Join-Path $root "tools\*") (Join-Path $stage "tools") -Recurse
} else {
    Write-Warning "No tools directory supplied. The application will use configured paths / PATH."
}

$readme = @"
BiliLiveLoom $Version - Windows x64 便携版

运行 BiliLiveLoom.exe。tools/ 中的 FFmpeg、FFprobe、DanmakuFactory、录播姬与 biliup 会被自动发现。

- 便携版默认数据目录为应用文件夹（BiliLiveLoom.exe 所在目录）：settings.json、downloads/、output/、recordings/、logs/ 均位于应用文件夹内；可用环境变量 BLT_DATA_DIR 覆盖。
- 直播录制只支持 B 站。录制器为 FFmpeg 内置引擎或录播姬 v2 CLI（tools\bililive-v2\BililiveRecorder.Cli.exe），在 设置 -> 直播录制 选择并保存后应用会自动运行所选引擎，无需手动启动录制器；录播姬 v2 是整个 .NET 目录，必须保留 bililive-v2 下所有文件。
- 登录/上传由 biliup 管理，本应用不保存 Cookie；请先在侧栏 工具 -> B站上传 中打开登录终端完成扫码，再刷新登录态、只读预检并上传。
- 架构、设计取舍、第三方组件与已知边界见 docs/DESIGN.md、docs/PRODUCT.md、docs/THIRD_PARTY.md。
- 本目录随附第三方程序，各自许可证与来源见 docs\THIRD_PARTY.md；项目自身为 GPL-3.0-or-later。

不要在程序运行时移动或删除 tools/。录制保存目录（默认应用文件夹内的 recordings/）会包含录播姬 v2 的 config.json 与录制文件。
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
