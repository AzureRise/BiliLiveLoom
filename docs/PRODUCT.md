# Product

<!-- impeccable:product-schema 1 -->

## Platform
adaptive

Windows 10/11 x64 原生桌面应用优先（CPUI 0.4.3，CPU 软件渲染、原生 winit 窗口，无 WebView、无浏览器运行时）。其他平台未验证。

## Stack
用户明确指定 Rust + CPUI。业务核心位于 `crates/bililiveloom-core`，界面位于 `apps/desktop`。FFmpeg、DanmakuFactory、biliup（以及用户自行运行的外部录播姬）作为可替换的本机外部程序/引擎，由 Rust 负责参数构建、进程生命周期、进度、原子发布、失败恢复与持久化。

## Users
主要用户是录播man、切片man 和需要把 B 站直播/录播整理为投稿视频的个人创作者。他们在 Windows 桌面上长时间运行：先添加 B 站直播间并录制，随后把录播、XML 弹幕、字幕、封面、标题和分区整理成可投稿文件，再上传或同步到本地/其他位置。用户不是开发者时，也应能看清下一步、当前状态和出错后的恢复路径。

> 本节为显式简报下的产品推断：原始需求没有单独给出用户画像；以上由原版 BiliLive-Tools 的定位、功能与工具链用途推导。

## Product Purpose
把分散的录制、弹幕转换、转码/压制、切片、合并、修复、下载、上传与文件同步收拢成一个可日常使用的原生工作台。非 AI 功能以新版 BiliLive-Tools（`BiliLive-Tools/biliLive-tools-repo`，提交 `c5a996e6`）为行为参照；直播录制只做 B 站，并接外部录播姬、blrec、DDTV、oneLiveRec 与 custom WebHook（详见 `docs/webhook-ingress.md`）。成功意味着关键流程不是界面摆设，而是产生真实输出并经自动化/人工验证；未完成或未实测的部分明确标注，不写成已完成。

## Positioning
不是把 Electron 页面换成另一个 WebView，也不是把旧 Tauri 项目换个外壳：用 Rust 重写核心并直接以 CPUI 绘制界面，让录制/处理/发布成为同一条可观测流水线。在原版语义之上，突出本地优先、任务可恢复、WebHook 到处理动作的连贯性，以及对外部录播姬/DDTV/oneLiveRec/blrec WebHook 的明确兼容。上游功能覆盖是方向，但交付列表只承认有实现与证据的功能。

## Operating Context
- 工作目录与工具：用户机器上已有或可放置 FFmpeg/FFprobe、DanmakuFactory、biliup CLI；可选 mesio CLI；内嵌录播姬 FLV 引擎随发布包放在 `tools/bililive-engine`（NativeAOT 优先，hostfxr 开发/回退布局自带运行时）。外部运行的录播姬由用户自行启动，本应用只接收其 WebHook。
- 典型时长：数小时录播、小时级转码/压制；界面需要在任务运行、窗口缩放和长时间停留时保持可用。
- 文件：`.flv/.mp4/.mkv/.ts` 视频，B 站 XML 弹幕、`.ass` 字幕、`.srt` 字幕，以及录制输出目录中的文件。中文与空格路径常见。
- 网络：B 站公开接口用于直播间状态/标题校验，以及合集/系列订阅的元数据与投稿列表；上传、登录、视频下载依赖 biliup 与 B 站网络；WebDAV 上传只连接用户填写的集合地址。应用不自动导入原版或旧项目的账号凭据。

## Capabilities and Constraints
- 范围：非 AI 的 BiliLive-Tools 工作流。明确不做 AI 配音、ASR、LLM 总结、歌曲识别、翻译、模型管理。
- 录制：只做 B 站直播；当前可选 FFmpeg 内置录制器（默认）、mesio CLI（实验性）与录播姬 FLV 内嵌引擎（进程内加载 `BililiveFlvEngine.dll`，无子进程 CLI/daemon），选择即自动运行，共用一个常驻 supervisor、逐房间运行时槽与配置。输出容器（Auto/FLV/TS/MKV/MP4）与分段（关闭/按时间/按大小）可按全局与房间继承配置；FFmpeg/mesio 关闭分段写单个文件、按时间写 `<base>_partNNN.<ext>`；内嵌录播姬始终保留 `<base>_PARTnnn.flv` 最终文件名（单文件也是 `_PART000.flv`，不改名），每个有效分段登记为同一会话/尝试下的媒体文件并分别发送打开/关闭事件，空分段被清理且不产生记录/事件；内嵌录播姬支持录制中手动切割，FFmpeg/mesio 不支持；按大小分段由宿主 FLV 管道拆分器实现（FFmpeg `pipe:1` 与 mesio `-O stdout`，在视频关键帧处轮转；FLV 直写，TS/MKV/MP4 逐段复制封装；阈值按中间 FLV 字节计算、关键帧粒度、不是硬上限；回退到 FFmpeg 时保留 Size）。引擎可按房间覆盖或继承全局默认；一个 supervisor 可同时运行使用不同引擎的房间，修改全局默认不打断已覆盖引擎的活动房间。非 FFmpeg 房间在引擎资产缺失、加载/启动失败、能力不支持（输出格式/仅音频/直播源）或引擎在直播中失败时，自动回退一次到 FFmpeg，并保留原尝试、有效输出与请求/实际引擎证据；显式 FFmpeg、用户停止、下播和修复任务不回退。启动/回退准备占用房间槽，停止/移除/退出会取消准备并在提交前复查，避免迟到启动；AV1→TS 等 FFmpeg 无法处理的请求在消耗一次性回退前被拒绝，显式 FFmpeg 的参数失败会留下失败尝试。B 站录制可独立覆盖检查间隔/并发数/等待时间。外部录播姬仍可通过本机 WebHook 上报录制事件并进入统一录制存储、自动化与通知。内置的录播姬 v2 CLI/daemon 后端已移除，录播姬 FLV 引擎已改为进程内承载。**弹幕随录制会话采集**：全局开关 + 房间 `danmaku_enabled` 覆盖（继承/启用/停用），内容类型（聊天、礼物、SuperChat、舰长、房间变化、服务器时间戳、raw）为全局开关并在直播会话开始时冻结、下一次会话生效；每个录制会话一条弹幕 WebSocket，分段/重试/引擎回退不重连；每个被接受的有效视频分段生成同名 `.xml`，空分段/无媒体尾部不生成；没有录制会话就不采集，不能独立手动启停。默认匿名，可在设置中显式选择 biliup 托管账户为弹幕令牌请求提供 Cookie（只读、仅本机内存、与上传账户/active 账户无关；不可用或认证失败时本会话自动降级为匿名并显示原因）；Cookie 不落盘/不入事件，真实登录账户的端到端采集尚未验证。旧版独立弹幕采集与其连续单文件 XML 写入已移除，旧录制历史中的独立弹幕/XML 记录不迁移（原 XML 文件保留磁盘）。真实网络下 core 后端端到端录制/弹幕配对尚未验证。
- 媒体处理：工作台压制、转码、音频提取、XML 弹幕转 ASS、DanmakuFactory 样式与黑名单、单帧画面预览、高能进度、视频合并、切片、FLV 修复（对齐 BiliLive-Tools 且仅支持 FLV：可选内嵌录播姬库或 mesio CLI `--fix`，输入/输出都必须是 `.flv`，FFmpeg 不参与修复；旧版 `.mp4` 修复任务会明确失败，不会自动转换为 FLV 或回退到 FFmpeg；发布前做完整结构校验：FLV 头与标志位、数据偏移、`PreviousTagSize0`、逐标签遍历与 `PreviousTagSize`，并至少有一个带合理载荷的音频/视频标签；`overwrite` 只作用于主输出，次级分段先以不覆盖的 `(2)`、`(3)` 等名称发布、主输出最后发布，失败只回滚本次新建的次级文件；每次运行在目标目录下新建随机 UUID 工作区并只清理自己的工作区；内嵌修复把库返回的修复统计/记录摘要写入任务日志）、本地媒体库、任务队列。
- 发布：B 站上传（含可复用的投稿模板、空间动态、自制禁止转载、仅自己可见、本地时间定时发布且至少提前 4 小时、向已有 BV/av 稿件追加分 P）、B 站视频/封面/字幕/分 P 下载、B 站合集与系列订阅（基线后只下载新稿）、本地文件夹同步、标准 WebDAV 上传同步；通过 biliup CLI、Rust 文件复制与内置 WebDAV 客户端实现。不搬运斗鱼/虎牙/抖音/小红书/TikTok 录制；不含专有云盘 SDK。
- 自动化：录播姬、FFmpeg 内部、blrec、DDTV、oneLiveRec 与 custom WebHook 接收、事件记录、规则匹配与后续任务触发；DDTV / oneLiveRec 只上报完成，来源事件据此同步合成 `FileOpening` → `FileClosed`（时间近似、不阻塞入站线程、不进统一录制存储）；执行暂停门控继续拦截所有规则动作与规则通知。通知含应用内收件箱、旧版通用出站 WebHook，以及 Telegram、Server 酱、ntfy、企业微信群机器人、钉钉机器人、Bark、邮件 SMTP、通用 WebHook 多渠道路由；任务结束通知可按成功/失败/取消及任务类型筛选，可在观察到直播间开播时（默认关、首次只建基线）提醒，可在订阅检查真正把新稿加入下载队列后通知（默认关）；钉钉加签等渠道专属高级选项仍有限。
- 外部依赖：FFmpeg/DanmakuFactory/biliup 以及用户自行运行的外部录播姬均为独立程序，按各自许可证分发；不修改它们，不把未验证的联网结果写成成功。
- 数据：JSON 文件保存在应用数据目录（便携版默认应用文件夹，非便携为 `%APPDATA%\BiliLiveLoom`，均可由 `BLT_DATA_DIR` 覆盖），原子写入；不覆盖已存在的输出，除非用户显式选择覆盖。直播历史的唯一来源是录制领域存储（`recording/store.json`，schema 2；schema 1 在加载时规范化并丢弃旧独立弹幕记录，保留视频记录）；WebHook 幂等使用 `webhook-ledger.json`（键为来源 + 事件 id，仅保存元数据，最多 2000 条 / 30 天，原始负载只在内存中用于 EventHub/自动化）；旧 `live.json` 在升级时一次性导入为已结束的历史记录并归档为 `live.legacy-*.json`，此后不再读写 `live.json`。归档文件仍保留旧事件原始负载、标题与路径且不会自动清理，属于隐私数据；WebHook 幂等账本本身只含元数据。弹幕账户 Cookie 只从 biliup 托管账户文件读入内存用于令牌请求，不写入上述任何数据文件。WebDAV 密码可留空以从 `BLT_WEBDAV_PASSWORD` 读取，否则会随任务存到本机 `tasks.json`（界面明示）。通知渠道地址/Token 存在本机 `settings.json`，设置备份包含它们用于恢复；诊断导出会脱敏（单元测试覆盖）。
- 排除/未决：百度/夸克/123/阿里等专有云盘与 OAuth 暂不做，只提供本地同步与通用 WebDAV 上传；监控室不内嵌实时视频播放器，工作台提供单帧预览；原版复杂时间线编辑器与自定义 JS 弹幕脚本不承诺等价。

## Brand Commitments
项目名称为 “BiliLiveLoom”。不复制原版 UI 或素材；不伪造原版背书。界面语言为简体中文。所有界面图标使用 CPUI 内置几何图标或自绘标记，不使用 emoji 充当图标。

## Evidence on Hand
- 行为参照：上游 BiliLive-Tools 的公开功能范围与界面约定，FFmpeg、DanmakuFactory、biliup 等独立工具的公开 CLI/API，以及外部 BililiveRecorder 的 WebHook 事件格式。
- 界面基础：CPUI 0.4.3（固定版本）的公开 API 与离屏渲染。
- 验证范围：使用公开 B 站直播间/视频元数据、合集/系列列表、FFmpeg/DanmakuFactory/biliup 与本地 WebDAV mock 验证主流程；需要真实账号态上传或外部云盘的结果不应在项目文档中写成已通过。

## Product Principles
1. 先完成任务，再展示技术：每条主流程从输入到输出都能走通；没有假按钮和装饰性数据。
2. 状态是产品的一部分：运行、排队、失败、取消、输出在哪、为什么失败，都要在界面中可见且可恢复。
3. 安全发布：成功退出后验成片/非空，再原子发布；失败不损坏旧文件，取消清理临时文件。
4. 每个范围声明有证据：验证过的写“已验证”，仅编译/单测的写清边界，未实现的明确列为缺口。
5. 原生克制的工位感：信息密度服务长时操作，正文和关键状态可读，深浅色都成立，不照搬旧项目拥挤的卡片堆叠。

## Accessibility & Inclusion
CPUI 自带键盘焦点、AccessKit 可访问性树和 IME。界面不依赖悬停才能完成核心操作；正文目标 ≥13–14px，次要文字保持可辨对比，不把状态只靠颜色表达（同时用文案/图标）。窗口最小尺寸下导航与表单仍可用。
