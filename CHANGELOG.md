# Changelog

所有重要更改都记录在此文件。版本号遵循工作区 `Cargo.toml` 的 `0.x` 序列。

## [0.1.0-alpha-1229] - 2026-12-29

> 以下变更发生在 2026-12-27 的 alpha-1227 之后，自 0.1.0-alpha-1229 起包含。`0.1.0-alpha-1227` 及更早条目是历史记录，其中仍描述当时存在的内置录播姬 v2 CLI/daemon。

### Changed
- **内置录播姬 v2 CLI/daemon 与旧 fork CLI 已移除**：录制引擎现为 FFmpeg（默认）、mesio CLI（实验性）与进程内的 BililiveRecorder FLV 引擎库（NativeAOT 发布布局首选、hostfxr 开发/回退布局；无录播姬子进程 CLI/daemon）。外部运行的录播姬仍可通过 WebHook 上报录制事件。
- **逐房间引擎与一次性 FFmpeg 回退**：房间可继承或覆盖为 FFmpeg / mesio / 内嵌录播姬；输出容器支持 Auto / FLV / TS / MKV / MP4；非 FFmpeg 引擎在资产缺失、能力不支持或直播中失败时回退一次到 FFmpeg，并保留请求/实际引擎证据。AV1→TS 在消耗回退前被拒绝。
- **时间分段与大小分段**：FFmpeg/mesio 支持按时间分段；按大小分段由宿主 FLV 管道拆分器实现（FFmpeg `pipe:1`、mesio `-O stdout`，关键帧粒度，FLV 直写、TS/MKV/MP4 逐段复制封装）；内嵌录播姬支持录制中手动切割。
- **统一录制存储**：会话/尝试/媒体/弹幕会话/绑定；旧 `live.json` 一次性导入并归档，旧独立弹幕/XML 记录不迁移；FLV 修复对齐 BiliLive-Tools，仅支持 FLV（内嵌库或 mesio `--fix`，FFmpeg 不参与）。
- **监控模式与配置快照**：每房间自动监控/手动监控/监控已停、本场跳过、“停止监控（不中断录像）”、每个新会话冻结尝试配置快照，房间配置面板含独立监控方式块；没有全局默认监控方式（维持显式逐房间意图）。
- **弹幕随录制会话采集**：FFmpeg、mesio、内嵌录播姬均支持；每个被接受的有效视频分段生成同名 `.xml`；账户凭证桥接默认匿名，可显式选择 biliup 托管账户并按房间继承/匿名/指定账户，每个连接尝试重租，不可用或刷新失败时降级为匿名并记录原因。真实登录账户 E2E 与 keyring/export/app-owned login 仍未完成。
- **WebHook 与通知**：入站来源（外部录播姬、FFmpeg 内部、blrec、DDTV、oneLiveRec、custom）与出站通知渠道（Telegram、Server 酱、ntfy、企业微信群机器人、钉钉机器人（含加签）、Bark、SMTP、通用 WebHook，另有旧版通用出站 WebHook）。上传、自动化规则动作/通知、订阅自动处理的暂停门控默认开启且保持暂停。
- **工具与上游**：`tools.lock.json` 固定 mesio 0.9.3 与 SHA256，`scripts/fetch-tools.ps1` 按锁下载校验；`Upstream watch` 工作流周检/手动检查 BililiveRecorder `mod` 与 mesio 的新版本（只维护跟踪 issue，不改 pin）；NativeAOT/hostfxr 原生工作流及核心后端真实网络 E2E（FFmpeg/mesio/内嵌引擎、NativeAOT 布局、HLS 长跑）。

### Verified
- 全量 workspace 测试、真实工具 size E2E、真实网络后端 E2E（三种引擎、NativeAOT 布局、180 秒 HLS 长跑）、NativeAOT CI（run 52334148342）与 Upstream watch（run 52341819731）。细节与已知限制见 `README.md` 与 `docs/engine-runtime.md`；真实登录账户 E2E、强制 HLS 断线重连、keyring/export、组合分段/进程引擎手动切割/非 FLV 崩溃救援等仍是明确记录的限制或非目标。

## [0.1.0-alpha-1227] - 2026-12-27

> 历史条目：本版本仍包含内置录播姬 v2 CLI。后续变更见上方 `[0.1.0-alpha-1229]`。

### Added
- **B 站录制独立参数**：`bili_monitor_interval_secs`、`bili_recorder_max_concurrent`、`bili_recorder_wait_ms` 可单独覆盖录制检查间隔、并发数与等待时间（0 为继承全局），实际生效于 FFmpeg 录制循环与录播姬 v2 `optionalTimingCheckInterval`；「设置 → 直播录制 → B站」按参考图补齐画质、流格式、流编码、避免 hs 自动分段、自定义 Host 与「默认从全局继承」步进器。
- **Signal Deck 全新界面**：冷瓷白 + 钴蓝（浅色）/ 深海军蓝 + 电光蓝（深色），珊瑚色专用于直播信号；继续使用 CPUI 0.4.3 原生渲染。
- **概览**：只保留只读的「任务队列概览」与「直播间概览」，不显示执行中任务、任务记录栏或任何操作按钮。
- **直播录制页**：筛选条 + 直播间卡片墙（封面、状态、上次录制、主播与分区、自动录制/启停）；仅保留一个「添加直播间」按钮（展开填写），移除引擎状态卡、页签栏与常驻添加栏；直播记录与监控室由筛选条进入。
- **工作台**（原创作台）：多选文件拖放区、`基础设置 / 上传设置 / 弹幕设置 / ffmpeg设置` 页签、右侧提交摘要与画面预览；「启动！」位于提交摘要卡、「清空素材」位于提交文件卡。
- **统一文件添加模式** `widgets::file_drop_zone`：工作台、媒体处理/工具、投稿视频共用虚线拖放区 + 已选文件徽标，移除各页独立导入栏。
- 侧栏「媒体处理」「工具」改为可展开下拉菜单（切片/转码/视频合并/FLV修复/弹幕转换/音频提取/高能进度；B站上传/视频下载/视频订阅/文件同步/WebDAV 同步）；「录播订阅」改名「视频订阅」、「录播下载」改名「视频下载」；移除侧栏「发布中心」「素材库」入口。
- 设置页改为左侧 148px 导航 + 浅色 Argus 风格整行卡片；页签为 常规 / 性能 / 直播录制 / 二进制文件 / 通知渠道 / 备份与恢复；性能独立，移除「自动化与投稿」；WebHook 设置归入「自动化 → WebHook 事件」，订阅检查间隔移入「视频订阅」。
- **便携版默认数据目录改为应用文件夹**：`BiliLiveLoom.exe` 同目录存在 `tools/` 时，`settings.json`、`downloads/`、`output/`、`recordings/`、`logs/` 均位于应用文件夹内（`BLT_DATA_DIR` 仍可覆盖）；非便携布局继续使用 `%APPDATA%\BiliLiveLoom`。

### Changed
- 精简界面文案：删除静态功能说明与卡片副标题，仅保留标题、字段名、状态/计数、校验与错误提示；修复右侧摘要/预览框长文本溢出与文件命名规则占位符裁切。
- 修复 WebHook custom/blrec 端点复制路径拼写、FLV 修复输出放行 MP4、开机自启动提示展示、订阅间隔保存不连带提交设置草稿。
- 主侧栏收窄为 196 / 172px，所有导航行共用 3px 指示列与 16px 图标槽；顶栏精简为后台处理指示与通知铃，移除页码/面包屑/引擎状态灯与底部分隔线。
- 文档与截图整理：`docs/screenshots-v2/` 合并为唯一的 `docs/screenshots/`（32 张），移除 `.miora` 缓存文件。

### Removed
- 录制配置移除分段/标题变更分段与「转封装为 MP4」自动开关（转封装交由自动化）；移除从未生效的服务端时间戳、弹幕统计入库占位字段。
- 移除无常驻入口的录制器启停/停止确认 UI 死代码；Core 清理无调用方辅助函数与未使用字段/分段逻辑。

### Tests
- `cargo check --workspace --all-targets` 通过；核心单元测试 143 passed、桌面单测 4 passed；离屏截图 32 张（`docs/screenshots/`）；重新打包 `BiliLiveLoom-0.1.0-alpha-1227-win-x64.zip`。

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
