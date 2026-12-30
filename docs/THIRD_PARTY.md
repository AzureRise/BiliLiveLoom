# 第三方组件与许可证

本项目自身以 **GPL-3.0-or-later** 发布（见根目录 `LICENSE`）。预编译便携版 `tools/` 中随附的独立程序不由本项目重新授权，它们保留各自许可证与版权；需要时请从对应上游获取完整源码与许可文本。GitHub 仓库源码不含这些外部二进制。

| 组件 | 参考版本/来源 | 用途 | 许可证（以上游为准） |
| --- | --- | --- | --- |
| CPUI 0.4.3 | crates.io `cpui = 0.4.3`（`DEEIX-AI/cpui`） | Rust 原生 CPU 渲染 UI；随程序静态链接 | Apache-2.0 |
| BiliLive-Tools 4.4.0 | `renmu123/biliLive-tools`（行为参照快照） | 功能范围、默认值与交互语义参考；不包含其 Vue/Electron 运行时代码 | GPL-3.0 |
| FFmpeg / FFprobe | n7.1.1 系列 Windows 构建（`renmu123/FFmpeg-Builds` 来源） | 转码、压制、音频、切片、合并、重封装、FFprobe | GPL-3.0-or-later（所用构建启用了 GPL/version3 组件） |
| DanmakuFactory | 2.1.2 CLI（`renmu123/DanmakuFactory` fork） | XML 弹幕 → ASS、样式/黑名单排版 | MIT |
| mesio CLI | 0.9.3（[hua0512/rust-srec 发布页](https://github.com/hua0512/rust-srec/releases/tag/mesio-v0.9.3)） | 可选直播 FLV 录制引擎和 FLV 修复，完整便携包随附 | 以可执行文件附带的上游许可为准（rust-srec 为 MIT OR Apache-2.0） |
| 录播姬 FLV 内嵌库 | `kira1928/BililiveRecorder` `mod` 分支固定提交 `952a7da9c1004482696062672c7f9c745cf7ebf4` 的 downloader 文件与完整 FLV 工程 | 进程内直播 FLV 录制、分段、手动切割与 FLV 修复；由 `native/` 构建并随 Loom 进程加载（NativeAOT 为发布目标，hostfxr 为开发/回退布局） | GPL-3.0（上游 BililiveRecorder；本项目亦为 GPL-3.0-or-later） |
| 内嵌库的 .NET 依赖 | 见 `native/upstream/DEPENDENCIES.md`；Microsoft.Extensions.DependencyInjection 10.0.16、Serilog 4.4.2、Newtonsoft.Json 13.0.3、JsonSubTypes 2.0.1、Polly 7.2.3、FastHashes 2.5.0、StructLinq 0.28.1、Microsoft.Bcl.HashCode 1.1.1、System.IO.Pipelines 7.0.0、System.Memory 4.5.5 | 内嵌引擎运行时/构建依赖；hostfxr 布局还含 .NET 10 共享框架 | MIT / Apache-2.0 / BSD-3-Clause；StructLinq NuGet 未声明许可，按上游仓库 MIT 记录并附许可文本 |
| biliup CLI | 1.5.1（`biliup/biliup-rs` 系列） | B 站登录凭据、上传、下载 | 以该构建附带的许可证/第三方声明为准（通常为 MIT） |
| mpv | [mpv 官方 Windows 构建](https://github.com/mpv-player/mpv/releases/tag/git-release)，本包构建详情见 `docs/mpv-build-details.md` | 直播录制页监控室的 FLV/HLS 播放 | [mpv 上游许可](https://github.com/mpv-player/mpv/blob/79b60256433fa170eef34523b9eab89fa81b2802/Copyright)，随附依赖及源码地址见构建详情 |
| biliup `crates/danmaku` | `biliup/biliup` 参考源码（2025 快照） | 独立 B 站直播弹幕协议、WBI/Token 与 XML 写入的概念参考；`bililiveloom-danmaku` 为重新实现，未直接复制源码 | MIT OR Apache-2.0 |

## 未作为运行依赖/未捆绑

- yt-dlp：下载全部由 biliup 提供，不随包、不调用 yt-dlp。
- 官方 BililiveRecorder v2 CLI：本应用不再随附、启动或调用它；用户可自行运行外部录播姬，本应用只通过本机 WebHook 接收其事件（事件格式兼容参照）。
- 云盘 SDK、AI 模型/推理运行时：没有。
- Rust crates：具体版本、校验和记录在 `Cargo.lock`；主要包括 `cpui`（Apache-2.0）、`ureq`/`rustls`（MIT/Apache/ISC 等）、`serde`/`serde_json`（MIT/Apache-2.0）、`chrono`（MIT/Apache-2.0）、`uuid`（Apache-2.0/MIT）、`png`（MIT/Apache-2.0）、`windows-sys`（MIT/Apache-2.0）等。可用 `cargo metadata` 复核。

## 分发注意

- 若分发包含 FFmpeg（所用构建启用了 GPL/version3 组件）的便携包，请按 GPL 兼容方式处理，并保留本说明、根目录 `LICENSE`、FFmpeg 的构建配置/许可证（`ffmpeg -L` 可查看）及各工具上游的许可文本。
- 内嵌录播姬引擎受 GPL-3.0 约束：分发构建产物时必须随附/提供对应源码、`native/upstream/LICENSE-BililiveRecorder`、`NOTICE.md`、补丁集与第三方声明。NativeAOT 产物静态链接上述 .NET 依赖；hostfxr 产物还包含 .NET 10 运行时，须保留其许可与第三方声明。`scripts/build-engine.ps1` 会把许可文件复制到每个布局的 `licenses/`。
- 录播姬 FLV 录制仅由内嵌库承载：发布包把所选布局放在 `tools/bililive-engine`，应用内加载 `BililiveFlvEngine.dll`；旧的 fork `BililiveRecorder.Cli.exe`（`downloader` 命令）与 v2 CLI/daemon 都不是录制引擎，也不得作为回退被打包或启动。FFmpeg 与 mesio 仍是独立外部程序。
- 各 Release 资产由项目自行构建/打包，使用它们即表示同时遵守随包第三方程序的许可证。
