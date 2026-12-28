# BiliLiveLoom

B 站直播录制与媒体处理后处理工作台，Windows x64 原生桌面应用（Rust + CPUI，Signal Deck 界面）。当前版本：**0.1.0-alpha-1229**。

本应用把直播录制、录制弹幕、FLV 修复、切片/转码/合并/音频提取、XML 弹幕转 ASS、视频下载与订阅、B 站上传、文件同步、WebHook 与自动化集中到一个本地优先的单机应用里。直播录制只支持 B 站；同一数据目录只允许一个实例运行。

## 直播录制

- **三种录制引擎**：FFmpeg（默认，随便携包附带外部二进制）、mesio（实验性，外部 CLI，当前仅 FLV 直播流、不支持仅音频）与内嵌录播姬 FLV 引擎（进程内加载 `BililiveFlvEngine.dll`，发布首选 NativeAOT 布局，开发/回退用 hostfxr 布局；没有录播姬子进程 CLI/daemon）。
- **逐房间引擎**：每个房间可继承全局默认或覆盖为 FFmpeg / mesio / 内嵌录播姬；一个常驻 supervisor 可同时运行不同引擎的房间，修改全局默认不打断已有覆盖或正在录制的房间。
- **一次性 FFmpeg 回退**：非 FFmpeg 房间在引擎资产缺失、加载/启动失败、能力不支持（容器/仅音频/直播源）或直播中失败时，自动回退一次到 FFmpeg，并保留请求/实际引擎与原因证据；显式 FFmpeg 房间、用户停止、下播、正常结束与修复任务不回退。AV1→TS 等无法处理的请求在消耗回退前被拒绝。
- **输出容器**：Auto（跟随源容器）/ FLV / TS / MKV / MP4（MP4 使用 faststart，直播安全参数）。
- **按时间分段**：FFmpeg/mesio 写 `<base>_partNNN.<ext>`；内嵌录播姬始终写 `<base>_PARTnnn.flv`（即使关闭分段，单文件也是 `_PART000.flv`，不改名）。
- **按大小分段**：由宿主 FLV 管道拆分器实现。FFmpeg 以 `pipe:1`、mesio 以 `-O stdout` 输出 FLV，宿主在视频关键帧处轮转；FLV 直接写最终文件，TS/MKV/MP4 先写隐藏的中间 FLV 再逐段复制封装。阈值按中间 FLV 字节计算、关键帧粒度，不是硬上限；回退到 FFmpeg 时保留按大小分段。
- **手动切割**：仅内嵌录播姬支持录制中手动切割；FFmpeg/mesio 不支持。
- **分段记录**：每个有效分段在打开时即确定最终路径，并作为同一会话/尝试下的独立媒体行登记，分别发送打开/关闭事件；空分段、零字节或无媒体尾部会被清理且不产生记录或事件。
- **崩溃恢复**：FLV 目标直接写最终文件，崩溃后打开中的分段可作为有效部分 FLV 恢复；非 FLV 目标在崩溃时无最终文件的打开/排队分段恢复为 Missing。启动时会清理遗留的 `.loom-split` 中间目录（仅进程首次 supervisor 启动且无活动运行时；识别 UUID 会话目录）。

## 监控、调度与配置

- **每房间监控方式**：自动监控（开播自动录制）、手动监控（检查开播并通知，不自动录制）、监控已停（不检查开播）。房间配置面板里有独立的“监控方式”三选一，保存即生效，不写入逐字段覆盖。没有全局默认监控方式（保持显式逐房间意图）。
- **本场跳过**：按 B 站直播场次开始时间持久化；手动开始、重新开播或重新开启自动监控后恢复。
- **停止监控（不中断录像）**：只停止后续自动启动，当前录像及同会话的一次性回退继续到结束。
- **调度设置**：监控时段、检查间隔、并发/等待、标题关键词；标题关键词只阻止新的自动录制，不中断已开始的会话。
- **配置继承与快照**：全局设置可被房间逐字段继承或覆盖（引擎、输出目录、画质、流格式/编码、容器、分段、命名、封面、重试、仅音频、自定义 CDN、弹幕开关/账户、监控时段/间隔等）。每个新录制会话开始时冻结一份尝试配置快照，同一会话的回退尝试沿用父快照；工具路径、调度、并发、标题关键词等仍实时生效。
- **无人值守友好**：启动时无活动运行时/启动预订才扫描遗留分段；设置页可配置工具路径、引擎目录、备份恢复等。

## 弹幕

- 弹幕随录制会话采集：一个直播会话一条 WebSocket，分段、重试与引擎回退不重新连接；不录制就不采集，不能独立手动启停。
- 采集内容：聊天、礼物、SuperChat、舰长/提督/总督、房间标题/分区变化、服务器时间戳；raw 原始消息可选（默认关）。内容开关全局设置、直播会话开始时冻结，下一次会话生效。房间可覆盖弹幕启用/停用。
- **逐视频分段同名 XML**：每个被接受的有效视频分段旁生成 `<视频同名>.xml`；空分段、无媒体尾部不生成。XML 以流式写入并在分段结束时封口（flush + sync）；旧版独立弹幕采集与其连续单文件 XML 已移除，旧历史中的独立弹幕/XML 记录不迁移（磁盘文件保留）。
- **弹幕账户**（默认匿名）：可在“设置 → 直播录制 → 弹幕采集账户”显式选择 biliup 托管账户，或在房间配置中以“继承全局 / 匿名 / 指定账户”覆盖。核心只读 `accounts/<name>.json` 中的 `SESSDATA`、`DedeUserID`（可选 `buvid3`）到本机内存，用于 `getDanmuInfo` 令牌请求；Cookie 不写入设置、录制数据、日志、快照或事件，也不用于上传；与 biliup 的 active 账户无关。每个连接尝试都会按当前账户元数据重新解析凭证（同 UID 才接受）；账户缺失、不可用、UID 不符或刷新失败时，该次会话降级为匿名并记录固定原因（`credential_unavailable` / `auth_failed`），绝不回退到其它账户。
- 媒体处理里的“弹幕转换”可用 DanmakuFactory 将 XML 转为 ASS 并调整样式/分辨率/滚动时间/过滤规则等。

## 统一录制存储与历史

- 录制数据采用统一领域存储：场次（LiveSession）、尝试（RecordingAttempt）、媒体文件（视频/弹幕 XML/封面）、弹幕会话与逐分段绑定；带严格状态机与校验。
- 旧版 `live.json` 在升级时一次性导入为已结束的领域历史并归档为 `live.legacy-*.json`；旧录制历史中的独立弹幕/XML 记录不迁移。
- 直播记录页展示统一存储中的场次/尝试/视频行；尝试页展示引擎与回退证据、配置快照摘要、分段与弹幕 XML 行；监控室显示各房间模式与本场跳过状态；概览页只读展示任务队列与直播间摘要。

## 自动化、WebHook 与通知

- **WebHook 入站来源**：外部录播姬（BililiveRecorder 风格事件）、FFmpeg 内部事件、blrec、DDTV、oneLiveRec 与 custom 路由（`/webhook/blrec`、`/webhook/ddtv`、`/webhook/oneliverec`、`/webhook/custom`，路由表公开）。默认端口 `23572`；黑名单可屏蔽房间；`webhook_allow_external_files` 默认关闭。
- DDTV / oneLiveRec 只上报完成，适配器据此同步合成 `FileOpening` → `FileClosed`（时间近似、不阻塞入站线程、不进入统一录制存储）；外部录播姬与 FFmpeg 事件进入统一录制存储。
- 幂等账本 `webhook-ledger.json` 仅保存元数据（上限 2000 条、保留 30 天）；黑名单、来源路由与重复投递处理有测试覆盖。
- **规则与任务**：按事件类型/房间等匹配规则并触发后续任务（上传/下载/媒体处理等）。
- **出站通知**：应用内收件箱、旧版通用出站 WebHook、Telegram、Server 酱、ntfy、企业微信群机器人、钉钉机器人（支持加签密钥）、Bark、邮件 SMTP、通用 WebHook；任务结束通知可按成功/失败/取消与任务类型筛选；可在观察到开播时提醒（默认关，首次只建基线）、订阅检查真正入队新稿后提醒（默认关）。
- **暂停门控（当前状态）**：上传执行、自动化规则动作与规则通知、订阅自动处理默认暂停，并在设置中保持默认开启；UI 显示暂停提示。手动录制、手动任务与媒体处理不受影响；WebHook 入站、幂等与事件记录继续工作。上传/自动化执行保持暂停属于当前产品决策，不是缺陷。

## 媒体处理与工具

- 工作台：压制、转码、音频提取、XML 弹幕转 ASS（DanmakuFactory 样式/分辨率/时间/过滤参数）、单帧画面预览、高能进度、视频合并、切片。
- **FLV 修复**：仅支持 FLV，输入/输出都必须是 `.flv`，不做转码；修复引擎可选内嵌录播姬库或 mesio CLI `--fix`（FFmpeg 不参与修复）。旧版 `.mp4` 修复任务会明确失败，不会自动转换或回退。
- 结构校验：完整校验 FLV 头、PreviousTagSize、逐标签遍历与载荷长度，要求至少一个合理音/视频标签；截断、尾随垃圾或大小不一致会被拒绝。每次修复使用独立随机 UUID 临时工作区；默认不覆盖已有输出（`overwrite` 只作用于主输出，次级分段先尝试不覆盖的 `(2)`、`(3)`… 名称）。内嵌录播姬修复当前为同步执行，无取消/进度回调；mesio 修复支持取消。
- 视频下载、视频订阅（定期检查新稿并加入下载队列）与文件同步/WebDAV 同步；订阅自动处理受暂停门控约束。

## 账户与上传

- B 站登录/上传由 biliup 管理；本应用不保存 biliup Cookie，只通过其配置文件只读获取弹幕令牌（见“弹幕账户”）。
- 账号页支持登录终端、刷新登录态、只读预检与删除；删除正在被弹幕采集选用的账户会给出警告（选择保留，下一次直播会话降级为匿名）。
- 上传任务受暂停门控约束；支持上传模板、预检、编码预设等。

## 界面

- Signal Deck 浅色/深色主题，侧栏导航：概览、直播录制、工作台、媒体处理（切片/转码/视频合并/FLV 修复/弹幕转换/音频提取/高能进度）、工具（B 站上传/视频下载/视频订阅/文件同步/WebDAV 同步）、自动化、任务队列、账户、设置、关于。
- 直播录制卡片墙：筛选、封面/状态/上次录制/主播/分区、自动录制开关、开始/停止、更多菜单（手动切割（仅内嵌引擎）、房间配置、本场跳过/恢复、停止/恢复监控、移除）。
- 34 张离屏渲染截图位于 `docs/screenshots/`，界面结构、文案与特殊态见 `docs/DESIGN.md`。

## 便携版与快速开始

- 从 `dist/` 获取 `BiliLiveLoom-0.1.0-alpha-1229-win-x64.zip`（或 GitHub Releases），解压后运行 `BiliLiveLoom.exe`；保持 `tools/` 与 exe 同目录。
- 便携版默认数据目录为应用文件夹（`settings.json`、`downloads/`、`output/`、`recordings/`、`logs/` 等都在 exe 所在目录）；可用环境变量 `BLT_DATA_DIR` 覆盖。非便携布局使用 `%APPDATA%\BiliLiveLoom`。
- `tools/` 中的 FFmpeg、FFprobe、DanmakuFactory、mesio 与 `tools/bililive-engine` 内嵌录播姬引擎会自动发现；程序运行时不要移动或删除 `tools/`。内嵌引擎目录也可在“设置 → 工具与引擎”中显式指定。
- `QUICKSTART.txt` 随包附带；SHA-256 清单为包内 `SHA256SUMS.txt`，压缩包旁提供 `.zip.sha256`。

## 构建、测试与发布

```powershell
cargo test --workspace --locked --offline          # 全量测试（可选集成测试见下）
cargo build --release -p bililiveloom-desktop --bin BiliLiveLoom
pwsh -File native\scripts\build-engine.ps1 -Mode Auto   # 构建内嵌录播姬引擎（需 .NET 10 SDK；AOT 另需 MSVC 工具链）
pwsh -File scripts\package.ps1 -Version 0.1.0-alpha-1229 -ToolsDir tools -EngineDir <engine-dir>
```

- 可选集成测试需显式开启并自备工具：`BLT_E2E=1`（真实 FFmpeg/FFprobe/mesio 的按大小分段与修复测试）、`BLT_E2E_NETWORK=1`（真实网络/直播间后端 E2E，需 `BLT_FFMPEG`、`BLT_FFPROBE`、`BLT_MESIO`、`BLT_DANMAKU_FACTORY`，可用 `BLT_REAL_BACKEND_ENGINE=ffmpeg|mesio|embedded` 与 `BLT_REAL_BACKEND_STREAM_FORMAT=auto|flv|hls|fmp4|...` 选择引擎与流格式，`BILILIVELOOM_REAL_BACKEND_ROOM=<真实房间号>` 指定房间，`BLT_REAL_BACKEND_RECORD_SECS` 控制录制时长）。
- 已实际验证：全量 workspace 测试与桌面检查；真实工具按大小分段 E2E（FLV/TS/MKV/MP4、仅音频、增强 FLV）；真实网络后端 E2E（FFmpeg、mesio、内嵌录播姬 hostfxr 与 NativeAOT 布局；HLS 自然长跑 180 秒）；NativeAOT 与 hostfxr 原生 CI、上游补丁集检查、Upstream watch 与 mesio 预编译下载校验。随机/耗时敏感测试已作等待条件加固。
- 历史 CI 运行：Native FLV engine `52334148342`、CI `52348777360`、Upstream watch `52341819731`（详见 GitHub Actions）。

## 尚未实现 / 待完善

- **真实登录 B 站账户 E2E 未验证**：匿名真实房间录制与弹幕已验证；登录账户的凭证桥接仅通过夹具与模拟传输测试（令牌拒绝、连接前断开、刷新/吊销降级），尚未用真实账户做端到端采集验证。
- **keyring / export / app-owned login 未实现**：当前复用 biliup 托管账户文件；应用自有登录存储与系统密钥链不在本期范围。
- **强制 HLS 断线/中断重连未验证**：已验证 180 秒真实 HLS 自然播放列表/分片刷新长跑；未注入强制断网或服务中断。
- **录制能力限制**：FFmpeg/mesio 不支持录制中手动切割（仅内嵌录播姬支持）；不支持“时间 + 大小”组合分段；非 FLV 中间文件崩溃后的救援未实现；AV1→TS 被拒绝；仅单视频 + 单 AAC 音频（不支持多音频、字幕、DRM 或录制转码）；mesio 仅 FLV 直播流、不支持仅音频；Enhanced-FLV 互操作仅以 FFmpeg/ffprobe 为准。
- **内嵌录播姬修复**当前为同步执行，没有取消/进度回调；mesio 仍为实验性（本便携包随附 0.9.3，仓库不随附）。
- **WebHook/通知**：出站为通知型负载，不支持自定义模板/@成员等渠道专属高级选项；没有在真实 DDTV/oneLiveRec 实例上验证；旧版通用出站 WebHook 保留兼容。
- **平台与功能范围**：仅 Windows x64；其它平台录制器、录制账号/批量查询、部分高级后处理与通知模板未覆盖；不同时支持全部历史旧版格式（旧独立弹幕/XML 不迁移）。
- **引擎产物**：NativeAOT 引擎由 CI/打包脚本构建并随本便携包分发，仓库源码不提交已构建产物；普通 `cargo test` 缺少引擎产物时相关 host 测试会跳过。
- **测试边界**：暂停门控的唯一绕过方式是手工编辑/导入把三个暂停标志设为 false（旧版本设置默认即暂停）；`check_subscription` 的直接暂停返回分支由调度/到期检查覆盖但未单独单测。

## 数据、安全与许可

- 录制文件默认保存到应用数据目录的 `recordings/`（便携版为 exe 目录）；录制数据存储、日志、WebHook 账本与设置均位于数据目录。账号凭据只以只读方式从 biliup 配置复制到内存，不落盘；日志与错误信息对令牌/Cookie 脱敏。
- 项目许可：GPL-3.0-or-later。随包第三方程序与各自许可/来源见 `docs/THIRD_PARTY.md` 以及 `tools/` 内的许可文件。

更多设计与边界文档：`docs/PRODUCT.md`、`docs/DESIGN.md`、`docs/engine-runtime.md`、`docs/phase0-danmaku-binding.md`、`docs/webhook-ingress.md`、`docs/plans/`。
