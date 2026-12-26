# Changelog

所有重要更改都记录在此文件。版本号遵循工作区 `Cargo.toml` 的 `0.x` 序列。

## [0.1.0-alpha-1226] - 2026-12-26

### Changed
- **项目更名为 BiliLiveLoom**：仓库目录、README/文档标题、窗口标题与侧栏品牌、关于页、托盘提示/窗口类、错误对话框、日志、User-Agent、通知来源/分组全部更新。
- 可执行文件改为 `BiliLiveLoom.exe`；Cargo 包/库名改为 `bililiveloom-desktop` / `bililiveloom-core` / `bililiveloom_core`，CI、脚本与文档命令同步。
- 版本号由 `0.59.0` 切换为 **`0.1.0-alpha-1226`**（新的公开 Alpha 版本线）。
- 默认数据目录改为 `%APPDATA%\BiliLiveLoom`；首次启动若仅存在旧 `%APPDATA%\BiliLive-Tools-CPUI` 会自动原地改名迁移，失败则回退使用旧目录避免空配置。
- 开机自启动注册表值改为 `BiliLiveLoom`；写入/清除时顺带删除旧 `BiliLiveToolsCPUI` 值；旧值存在时仍视为已启用。
- 应用 ID 改为 `io.github.bililiveloom.desktop`；设置导出 schema 改为 `bililiveloom/settings`（仍能导入旧 `bili-live-tools-cpui/settings` 备份）；任务诊断 schema 同步。

### Tests
- 重新运行核心单测、desktop 单测、可选 E2E / 录制探针；重新生成 31 张截图并检查品牌一致；重新打包 `BiliLiveLoom-0.1.0-alpha-1226-win-x64.zip`。

## [0.59.0] - 2026-12-26

### Added
- 开机自启动支持“静默自启”（`--silent`）：登录后隐藏主窗口，录制引擎、WebHook 和系统托盘仍在后台运行。
- 常规设置新增“窗口与后台运行”：关闭/最小化按钮可分别选择直接退出、最小化到任务栏、隐藏到系统托盘并后台运行。
- Windows 系统托盘图标：左键/双击显示主窗口，右键菜单支持“显示主窗口”和“退出 BiliLiveLoom”。

### Fixed
- 修复启动时工具探测闪出控制台窗口的问题：版本/编码器探测统一使用 `CREATE_NO_WINDOW`；启动失败错误对话框也隐藏控制台。
- 改进退出清理：Windows Job Object（`KILL_ON_JOB_CLOSE`）兜底清理全部子进程；取消任务、优雅停止多个 FFmpeg 录制并共享截止时间、停止录播姬 v2 进程树与 WebHook；自动启动中的竞态会检查退出标记并回收子进程。

### Tests
- 核心单元 142 passed；desktop 4 passed；真实 E2E 5 passed；真实 release 冒烟验证主窗口关闭与强杀后录播姬 v2 子进程均被清理。

## [0.58.0] - 2026-12-26

### Added
- 录制开始/文件完成通知：可写入收件箱并异步发送到已配置的通知渠道；失败记录“录制通知未送达”警告。
- FFmpeg `recorder_record_retry_immediately`：录制自然结束后直播仍在线时立即重试一次，15 秒退避避免忙循环。

## [0.57.0] - 2026-12-26

### Changed
- 直播录制引擎改为 **FFmpeg 内置录制器** 与 **录播姬 v2 CLI**（GraphQL/HTTP）；移除录播姬 v3 / `brec.exe`。
- 设置→直播录制改为两引擎共享的统一录制参数：保存目录、命名规则、检查间隔、画质/格式/编码、分段/标题分段、保存封面、自动转 MP4、重试、标题关键词、监控时段、仅音频、自定义 Host、弹幕开关等。
- 录播姬 v2 全局参数通过 `setConfig` 同步，WebHook 地址写入 `webHookUrls`；应用侧 `v2-rooms.json` 镜像在重启后恢复房间。
- FFmpeg 引擎补充并发限制、重试、分段、封面、自动 MP4 转封装、仅音频、自定义 Host、监控时段等功能；真实直播录制/转封装探针通过。

## [0.56.0] - 2026-12-26

### Added
- 直播录制设置页：引擎选择、录播姬端口、FFmpeg 保存目录/命名规则/检查间隔/画质/流格式/流编码。
- WebHook 规范端点修正为 `/webhook/bililiverecorder`（兼容旧别名），新增按直播间黑名单与端点复制。
- 选择录制器后自动运行，移除直播页/概览的全局启动/停止按钮。

## 更早版本

0.55.0 及之前的开发记录保留在本地维护归档中。以上旧版本号属于更名前（BiliLive-Tools-CPUI）阶段的 Beta 开发历史；公开版本从 **BiliLiveLoom 0.1.0-alpha-1226** 重新起算。
