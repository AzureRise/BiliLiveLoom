# BiliLiveLoom

用 **Rust + CPUI** 构建的 Windows 原生 B 站录播与后处理工作台：直播录制、弹幕压制、转码切片、素材管理、B 站投稿与录播订阅，都放在同一个本地桌面应用里。

- 无 Electron / WebView；界面由 CPUI CPU 渲染器直接绘制
- 本地数据与工具，当前仅支持 Windows 10/11 x64
- 版本：**0.1.1-Beta-1226**（仍在持续完善，范围与限制见下文）
- 许可证：[GPL-3.0-or-later](LICENSE)

> 这是独立实现的项目，不是 BiliLive-Tools 官方发行版。功能范围与部分默认值参考了 [BiliLive-Tools](https://github.com/renmu123/biliLive-tools) 与 [BililiveRecorder](https://github.com/BililiveRecorder/BililiveRecorder)；第三方程序与许可证见 [docs/THIRD_PARTY.md](docs/THIRD_PARTY.md)。

![概览页（浅色，CPUI 离屏渲染）](docs/screenshots/01-dashboard-light.png)

## 功能概览

| 模块 | 你能做什么 |
| --- | --- |
| 直播录制 | 在设置中选择 **FFmpeg 内置引擎** 或 **录播姬 v2 CLI**；自动启动、自动开播录制、手动开始/停止、房间管理；统一录制参数（命名规则、检查间隔、画质、格式/编码、分段、封面、转 MP4、重试、弹幕开关、监控时段等）；WebHook 事件、黑名单、自动化与录制通知 |
| 创作台 | 视频 + XML/ASS/SSA/SRT 弹幕 → 压制 MP4；样式/黑名单/字体/时间偏移/连续片段裁剪；单帧画面预览；编码与弹幕预设；完成后可自动创建投稿任务 |
| 媒体工具 | 转码（CPU / Intel QSV / NVIDIA NVENC / AMD AMF / 仅封装）、音频提取、XML→ASS、高能进度 PNG、弹幕压制、切片、合并、FLV 修复 |
| 素材库 | 递归扫描、搜索与类型筛选、FFprobe 元数据、快捷送往压制/转码/切片/上传、回收站与还原 |
| 发布中心 | biliup 扫码登录、投稿字段与模板、预检、上传、定时发布、追加分 P、视频/直播回放下载、录播订阅自动下载、WebDAV 同步 |
| 自动化与队列 | 按事件/直播间/标题筛选规则，完成后转码/压制/同步/投稿/通知；任务并发、暂停、重试、取消、日志、诊断导出；通知收件箱与 8 类通知渠道 |
| 桌面体验 | 浅色/深色主题；开机自启动、静默自启；关闭/最小化可选直接退出、最小化到任务栏或隐藏在系统托盘后台运行；退出时清理子进程 |

更多界面：[直播录制（录播姬 v2）](docs/screenshots/06-live-rooms-dark.png) · [统一录制设置](docs/screenshots/30-recorder-settings-light.png) · [FFmpeg 引擎直播页](docs/screenshots/31-live-ffmpeg-dark.png) · [全部截图](docs/screenshots)

## 下载与运行

预编译便携包会发布在 GitHub Releases（不提交到仓库）：

1. 下载并解压 `BiliLiveLoom-0.1.1-Beta-1226-win-x64.zip`。
2. 保持 `tools/` 与 `BiliLiveLoom.exe` 在同一个文件夹：

   ```text
   BiliLiveLoom.exe
   tools/
     ffmpeg.exe
     ffprobe.exe
     DanmakuFactory.exe
     biliup.exe
     bililive-v2/                 ← 录播姬 v2 CLI，整个目录都需要
       BililiveRecorder.Cli.exe
       ...
   ```

3. 双击运行。首次启动会在 `%APPDATA%\BiliLiveLoom` 创建数据目录，可在设置里修改目录、端口和工具路径。

外部工具也可以不放进 `tools/`，而在设置页指定，或使用环境变量：
`BLT_FFMPEG`、`BLT_FFPROBE`、`BLT_DANMAKU`、`BLT_BILIREC_V2`、`BLT_BILIUP`。
`BLT_DATA_DIR` 可覆盖数据目录。

> 录播姬 **v3 / brec 已移除**，当前只支持录播姬 v2 CLI；`tools/bililive-v2/` 是一个 .NET 应用目录，不能只复制单个 exe。

## 从源码构建

前置：

- Windows 10/11 x64
- Rust **1.89+**（开发与验证环境：Rust 1.101.0，`x86_64-pc-windows-gnu`；MSVC 工具链也可用）
- 可访问 crates.io（或你自己的 Cargo 镜像）；`Cargo.lock` 已提交，CPUI 固定为 `=0.4.3`

```powershell
cargo build --release -p bililiveloom-desktop --bin BiliLiveLoom
# 产物：target\release\BiliLiveLoom.exe
```

运行测试（默认不需要外部工具）：

```powershell
cargo test -p bililiveloom-core --lib
cargo test -p bililiveloom-desktop --bin BiliLiveLoom
cargo check -p bililiveloom-desktop --bins
```

可选的集成测试需要本机有 FFmpeg / FFprobe / DanmakuFactory / 录播姬 v2 CLI / biliup，且显式开启：

```powershell
$env:BLT_E2E="1"
$env:BLT_E2E_NETWORK="1"   # 需要联网（下载、订阅、直播探针）
cargo test -p bililiveloom-core --test e2e_tools -- --test-threads=1 --nocapture
cargo test -p bililiveloom-core --test bililive_v2_probe -- --nocapture
cargo test -p bililiveloom-core --test ffmpeg_engine_probe -- --nocapture
```

`ffmpeg_engine_probe` 与 `bililive_v2_probe` 依赖当时 B 站有直播间开播/可访问，不是离线确定性测试；`BLT_E2E_NETWORK=1` 才会真正访问网络。

离屏重新渲染界面截图（写入 `docs/screenshots`）：

```powershell
cargo run -p bililiveloom-desktop --bin screenshots
```

制作便携包（需自备 `tools/` 目录或 `-ToolsDir`）：

```powershell
pwsh -File scripts\package.ps1 -ToolsDir tools
```

## 配置与安全

- 数据默认保存在 `%APPDATA%\BiliLiveLoom`：`settings.json`、任务/规则/通知/订阅等 JSON；可用 `BLT_DATA_DIR` 隔离测试。
- 应用**不保存 B 站 Cookie**，登录/上传凭据由 biliup 管理；设置备份也不包含 biliup 登录态。
- 通知渠道 Token、WebDAV 密码等配置属于本机私密数据；**不要提交 `settings.json`、日志或带凭据的截图**。
- WebHook 只监听 `127.0.0.1`，仅接受本地 JSON POST，不提供公网暴露或签名。`custom` / `blrec` 的外部绝对路径默认被拒绝。
- 录制引擎和子进程随应用退出清理：FFmpeg 会先尝试优雅停止，Windows Job Object 在进程退出/异常终止时兜底终止残留子进程。

## 项目结构

```text
apps/desktop/        桌面界面（CPUI、托盘、窗口生命周期、设置、页面）
crates/bililiveloom-core/     纯 Rust 核心：录制器、FFmpeg 参数、任务、通知、WebHook、biliup、同步等
docs/                设计/产品说明、第三方许可、界面截图
scripts/             打包与本地验证脚本
.github/workflows/   Windows CI
```

核心模块：`ffmpeg_recorder.rs`（FFmpeg 直播录制）、`recorder.rs`（录播姬 v2 CLI GraphQL/HTTP 客户端与进程管理）、`backend.rs`（持久化、队列、自动化与录制引擎调度）、`tasks.rs`（媒体任务）、`webhook*.rs`（事件归一化与本机接收器）。

## 已知限制

- 目标对齐原版 BiliLive-Tools，但**尚未实现原版全部功能**；当前重点在 B 站直播录制与统一直播参数，其它平台的录制器、账号/Cookie 选择、部分高级后处理/通知模板等未覆盖。
- FFmpeg 录制引擎当前不录弹幕/礼物/SC/上舰；这些弹幕录制开关由录播姬 v2 引擎执行。服务端时间戳、弹幕统计入库等选项目前仅保存配置。
- 录播姬 v2 的真实联网录制受其 .NET TLS / 平台网络影响，需要在实际桌面环境验证；v2 的配置与房间镜像在应用侧维护。
- 系统托盘依赖 Windows 资源管理器通知区；托盘不可用时后台行为自动降级为显示窗口/普通最小化，不会留下不可恢复的隐藏进程。
- 仅支持 Windows；尚未实现单实例互斥（后台运行时重复启动可能产生第二个实例）。
- 更多设计与取舍见 [docs/DESIGN.md](docs/DESIGN.md)、[docs/PRODUCT.md](docs/PRODUCT.md)。

## 参与贡献

欢迎提交 Issue / PR。开发、测试和提交约定见 [CONTRIBUTING.md](CONTRIBUTING.md)；安全问题请按 [SECURITY.md](SECURITY.md) 私下报告，不要公开贴出凭据或完整日志。

## 致谢与许可

- 上游参照：[renmu123/biliLive-tools](https://github.com/renmu123/biliLive-tools)、[BililiveRecorder/BililiveRecorder](https://github.com/BililiveRecorder/BililiveRecorder)、[biliup](https://github.com/biliup/biliup)、DanmakuFactory、[CPUI](https://crates.io/crates/cpui)、FFmpeg。
- 本项目自助发布为 **GPL-3.0-or-later**；第三方工具保留各自许可证，详见 [docs/THIRD_PARTY.md](docs/THIRD_PARTY.md)。
