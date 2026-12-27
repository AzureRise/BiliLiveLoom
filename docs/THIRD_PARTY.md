# 第三方组件与许可证

本项目自身以 **GPL-3.0-or-later** 发布（见根目录 `LICENSE`）。预编译便携版 `tools/` 中随附的独立程序不由本项目重新授权，它们保留各自许可证与版权；需要时请从对应上游获取完整源码与许可文本。GitHub 仓库源码不含这些外部二进制。

| 组件 | 参考版本/来源 | 用途 | 许可证（以上游为准） |
| --- | --- | --- | --- |
| CPUI 0.4.3 | crates.io `cpui = 0.4.3`（`DEEIX-AI/cpui`） | Rust 原生 CPU 渲染 UI；随程序静态链接 | Apache-2.0 |
| BiliLive-Tools 4.4.0 | `renmu123/biliLive-tools`（行为参照快照） | 功能范围、默认值与交互语义参考；不包含其 Vue/Electron 运行时代码 | GPL-3.0 |
| FFmpeg / FFprobe | n7.1.1 系列 Windows 构建（`renmu123/FFmpeg-Builds` 来源） | 转码、压制、音频、切片、合并、重封装、FFprobe | GPL-3.0-or-later（所用构建启用了 GPL/version3 组件） |
| DanmakuFactory | 2.1.2 CLI（`renmu123/DanmakuFactory` fork） | XML 弹幕 → ASS、样式/黑名单排版 | MIT |
| BililiveRecorder CLI | v2 CLI 2.20.0（`BililiveRecorder/BililiveRecorder`） | B 站直播录制（GraphQL/HTTP 与 `run`）及 FLV 修复（`tool fix`）。发布目录 `tools/bililive-v2/` 需整体保留 | GPL-3.0 |
| mesio CLI | 0.9.x（`hua0512/rust-srec` 的 `mesio-cli`；开发时参照 0.9.3 源码） | 可选直播 FLV 录制引擎；用户自行提供可执行文件，默认不随包 | 以可执行文件附带的上游许可为准（rust-srec 为 MIT OR Apache-2.0） |
| 录播姬 FLV CLI（renmu123 fork） | `renmu123/BililiveRecorder` 的 `BililiveRecorder.Cli`（`downloader` 命令）；参考 BiliLive-Tools 的调用方式，未捆绑二进制 | 可选直播 FLV 录制引擎；用户自行提供 fork 可执行文件，默认不随包 | 以上游附带许可为准（上游 BililiveRecorder 为 GPL-3.0） |
| biliup CLI | 1.5.1（`biliup/biliup-rs` 系列） | B 站登录凭据、上传、下载 | 以该构建附带的许可证/第三方声明为准（通常为 MIT） |
| biliup `crates/danmaku` | `biliup/biliup` 参考源码（2025 快照） | 独立 B 站直播弹幕协议、WBI/Token 与 XML 写入的概念参考；`bililiveloom-danmaku` 为重新实现，未直接复制源码 | MIT OR Apache-2.0 |

## 未作为运行依赖/未捆绑

- yt-dlp：下载全部由 biliup 提供，不随包、不调用 yt-dlp。
- 云盘 SDK、AI 模型/推理运行时：没有。
- Rust crates：具体版本、校验和记录在 `Cargo.lock`；主要包括 `cpui`（Apache-2.0）、`ureq`/`rustls`（MIT/Apache/ISC 等）、`serde`/`serde_json`（MIT/Apache-2.0）、`chrono`（MIT/Apache-2.0）、`uuid`（Apache-2.0/MIT）、`png`（MIT/Apache-2.0）、`windows-sys`（MIT/Apache-2.0）等。可用 `cargo metadata` 复核。

## 分发注意

- 若分发包含 FFmpeg（所用构建启用了 GPL/version3 组件）的便携包，请按 GPL 兼容方式处理，并保留本说明、根目录 `LICENSE`、FFmpeg 的构建配置/许可证（`ffmpeg -L` 可查看）及各工具上游的许可文本。
- 录播姬 v2 CLI 是 .NET 目录应用，必须连同其全部 DLL/runtime 文件一起分发。
- 各 Release 资产由项目自行构建/打包，使用它们即表示同时遵守随包第三方程序的许可证。
