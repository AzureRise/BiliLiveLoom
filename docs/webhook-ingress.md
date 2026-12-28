# WebHook 入站适配

BiliLiveLoom 的 WebHook 接收器只监听回环地址 `127.0.0.1`（默认端口 `23572`，可在「自动化 → WebHook 事件」修改），用于把外部录播工具的事件接入幂等账本（`webhook-ledger.json`，仅元数据）、EventHub 与自动化规则。旧版 `live.json` 的事件账本与场次聚合已移除；BililiveRecorder 事件仍会映射到统一录制存储（直播录制页的历史与统计来源），升级前的旧 `live.json` 场次会被一次性导入该存储。本文档说明各入站路由接受的负载、DDTV / oneLiveRec 的合成事件语义、时间与路径近似，以及它们分别进入哪些存储。

## 路由一览

所有路由都要求 `POST` + JSON 请求体。下表是 `WEBHOOK_ROUTES` 的公开部分：

| 路由 | 来源（`EventSource::as_str()`） | 接受的负载 | 产生的事件 |
| --- | --- | --- | --- |
| `POST /webhook/bililiverecorder`（以及兼容别名 `/webhook`、`/webhooks/bililiverecorder`、旧拼写 `/webhook/biloliverecorder`、`/webhooks/biloliverecorder`） | `bililive_recorder` | BililiveRecorder v3（`version`/`type`/`id`/`room`/`data`）或 v2（`EventType`/`EventId`/`EventData`） | 每个请求 1 个事件（`FileOpening`、`FileClosed`、`SessionStarted`、`SessionEnded` 等） |
| `POST /webhook/custom` | `custom` | `event`、`filePath`、`roomId`；`FileOpening`/`FileClosed` 还需要 `time`、`title`、`username` | 1 个事件 |
| `POST /webhook/blrec` | `blrec` | `type` = `VideoFileCreatedEvent` / `VideoFileCompletedEvent`，以及 `data.room_id`、`data.path` | 1 个事件 |
| `POST /webhook/ddtv` | `ddtv` | `cmd` = `RecordingEnd` / `StartRecording`，见下文 | 可解析出视频文件时：`FileOpening` + `FileClosed` |
| `POST /webhook/oneliverec` | `oneliverec` | `type` = `video_transmux_finish`，见下文 | `FileOpening` + `FileClosed` |
| `POST /webhook/internal-ffmpeg` | `ffmpeg_internal` | 进程内 FFmpeg 事件（不属于公开路由，HTTP 请求返回 404） | 1 个事件 |

其它行为沿用原有接收器：

- 非 `POST` 请求返回 405；未知路径返回 404；非法 JSON 或规范化校验失败返回 400，响应体为 `{"ok":false,"error":"…"}`。
- 请求体上限 2 MiB；每个事件的 `raw` 字段在内存中保留原始 JSON，供 EventHub 订阅者与（解除暂停后的）自动化使用；同一请求合成两个事件时两者都持有同一份原始负载。`raw`、标题、房间名与文件路径都不会写入 `webhook-ledger.json`。DDTV 的弹幕文件路径（`DanmuFile`）不单独提取，仍可从内存事件的 `raw` 读取。
- 成功返回 200 与 `{"ok":true,"message":"…"}`。原有的单事件提供方仍返回 `事件已接收` / `重复事件，已幂等忽略` / `命中 WebHook 黑名单，已忽略`；DDTV / oneLiveRec 的两事件请求返回汇总，例如 `已接收 2 个事件（FileOpening、FileClosed）`，重投时返回 `重复事件，已幂等忽略（2 个：FileOpening、FileClosed）`。
- 单个请求的事件按 `FileOpening` → `FileClosed` 顺序依次走既有逐事件管线；每个事件各自做黑名单与幂等检查、在幂等账本记一行并发布到 EventHub。校验在任何入库之前完成；如果进程在第一个事件写入（并持久化）之后、第二个事件之前中断，重投时第一个事件会被判重、第二个事件继续入库（返回 `已接收 1 个事件（FileClosed）；1 个重复事件已幂等忽略（FileOpening）`）。`webhook-ledger.json` 的磁盘写入失败沿用现有契约：记录为后台警告，不回滚内存账本，事件仍会发布，下一次成功写入时再持久化。
- BililiveRecorder 的领域映射/保存失败**不是警告**：统一录制存储是该提供方唯一的历史存储，失败时接口返回错误（HTTP 500 的 `{"ok":false,"error":"…"}`），事件不会写入幂等账本、不会发布到 EventHub，提供方按自身策略重投时会被正常重新处理（映射本身幂等，恢复后重投不会重复建行）。领域存储恰好未加载（降级模式）时仍按现有行为接收事件，不因缺失领域存储而永久拒绝。DDTV / oneLiveRec / blrec / custom 不写领域存储，不受影响。

## DDTV：`POST /webhook/ddtv`

DDTV 的 WebHook 与其 WebSocket 推送使用同一条 JSON 消息（`cmd`、`code`、`message`、`data`）。适配器与 BiliLive-Tools 的 `/webhook/ddtv` 对齐，只处理 `RecordingEnd` 与 `StartRecording` 两个命令：

```json
{
  "cmd": "RecordingEnd",
  "code": 40105,
  "message": "录制结束",
  "data": {
    "RoomId": 5440,
    "Name": "主播昵称",
    "Title": { "Value": "直播标题" },
    "DownInfo": {
      "StartTime": "2026-12-26 12:00:00",
      "LiveChatListener": { "File": "D:\\DDTV\\录播\\5440\\2026-12-26_12-00-00_original_fix" },
      "DownloadFileList": {
        "VideoFile": [
          "D:\\DDTV\\录播\\5440\\2026-12-26_12-00-00_original_fix.flv",
          "D:\\DDTV\\录播\\5440\\2026-12-26_12-00-00_original_fix_2.mp4"
        ],
        "DanmuFile": []
      }
    }
  }
}
```

字段处理：

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `cmd` | 是 | 只接受 `RecordingEnd` / `StartRecording`；其它值返回 400。 |
| `data.RoomId` | 是 | 数字或数字字符串，需为非零的 `u32`；写入 `room_id`。 |
| `data.Name` | 否 | 字符串，写入 `room_name`；缺失为空。 |
| `data.Title.Value` | 否 | 字符串，写入 `title`；也接受 `data.Title` 直接为字符串。类型不对时返回 400。 |
| `data.DownInfo.StartTime` | 否 | 合成 `FileOpening` 的首选时间（见下文）。无法解析时退回文件创建时间 / 接收时间，不报错。 |
| `data.DownInfo.LiveChatListener.File` | `RecordingEnd` 必填 | 非空字符串。用于在 `VideoFile` 中定位真实视频文件。 |
| `data.DownInfo.DownloadFileList.VideoFile` | `RecordingEnd` 必填 | 字符串数组；逐项与 `LiveChatListener.File` 匹配。 |

文件选择复刻 BiliLive-Tools 的 `getDDTVTrueFile`：从 `VideoFile` 列表**末尾向前**找最后一个（规范化后）包含 `LiveChatListener.File` 的条目。匹配前会把 `\` 与 `/` 统一、去掉空路径段与 `.` 段并忽略大小写，因此 `D:\DDTV\...` 与 `d:/ddtv/...` 等价。与参考实现的纯 `includes` 相比多了一层保护：匹配必须从路径段边界开始，且匹配之后的第一个字符不能是字母或数字（允许结尾、`/`、`_`、`-`、`.` 等）。所以 `…/seg` 能匹配 `…/seg_fix.mp4`、`…/seg_original_fix.flv`，但 `…/a` **不会**匹配 `…/abc.mp4`，空或纯空白的 listener 也不会误匹配所有条目。匹配失败的 `RecordingEnd` 返回 400（错误信息包含 `LiveChatListener.File` 与 `VideoFile`），不会伪造文件。

`StartRecording` 与 `RecordingEnd` 的处理：

- 参考实现会为两者发出相同的事件。本适配器也接受两种命令：只要负载里能解析出真实视频文件，就为一个文件合成一对事件。
- `StartRecording` 通常早于文件出现。若 `DownInfo`、`LiveChatListener`、listener 文件或 `VideoFile` 缺失/尚无可匹配项，返回 200 并给出“尚无可用录制文件…已忽略”的提示，不产生事件、不伪造文件；结构或类型错误（例如 `VideoFile` 不是字符串数组、某项不是字符串）仍然返回 400。之后真正的 `RecordingEnd` 才是携带完成文件的信号。
- 一个请求最多解析一个视频文件、产生一对事件；`VideoFile` 中的多个分片或其它条目不单独处理。

## oneLiveRec：`POST /webhook/oneliverec`

只接受「视频转换完成」事件 `video_transmux_finish`（与 BiliLive-Tools 一致；oneLiveRec 侧需要开启格式转换并勾选该 WebHook 事件）：

```json
{
  "id": "事件 UUID",
  "ts": "2026-12-26T12:05:00Z",
  "type": "video_transmux_finish",
  "data": {
    "platform": "bilibili",
    "channel": "5440",
    "input": "录制输入路径或流地址",
    "output": "D:\\oneLiveRec\\out\\record.mp4"
  }
}
```

字段处理：

| 字段 | 必填 | 说明 |
| --- | --- | --- |
| `type` | 是 | 必须是 `video_transmux_finish`；其它值返回 400。 |
| `data.output` | 是 | 非空字符串，作为事件文件路径。缺失、空白或非字符串返回 400。 |
| `id` | 否 | 事件 id（字符串），参与幂等 ID 计算。 |
| `ts` | 否 | RFC 3339、`YYYY-MM-DD HH:MM:SS`（按 UTC 解释）、Unix 秒/毫秒；作为 `FileClosed` 的时间，无法解析时用接收时间。 |
| `data.platform` / `data.channel` / `data.input` | 否 | 字符串或数字，参与幂等 ID 计算。`channel` 可解析为非零 `u32` 时写入 `room_id`。 |
| `title` / `room_title` / `username` / `userName` / `uname` | 否 | 可放在顶层或 `data` 中，分别映射到 `title` 与 `room_name`；缺省为空字符串。 |

oneLiveRec 只在完成后上报，负载里没有标题、主播名或直播开始时间。BiliLive-Tools 会用 `ffprobe` 读取文件标签（`parseMeta`）补全这些信息，并等待 1 秒、5 秒后再模拟结束事件；本适配器**不会**在入站线程执行 ffprobe、标签解析、网络请求或长睡眠，而是直接同步合成开始/结束事件。因此 `title` / `room_name` 在未提供可选字段时为空，自动化规则模板里的 `{title}`、`{room_name}` 也会为空；需要打标签请在后续任务里处理。

`data.channel` 不是数字（例如 oneLiveRec 上报了非 B 站平台）或缺失时，事件仍会进入幂等账本与 EventHub，但 `room_id` 为空：按直播间号限定的自动化规则和黑名单不会命中（黑名单 `*` 除外），也不会进入统一录制存储。BiliLiveLoom 只跟踪 B 站直播间；若需要完整接入，请在 oneLiveRec 侧使用数字频道号。

## 合成事件、时间与路径

DDTV 与 oneLiveRec 都只上报“完成”。适配器按 BiliLive-Tools 的做法合成两个事件并**同步**发出，不等待、不延迟：

| 事件 | `event_type` | DDTV 的 `occurred_at` | oneLiveRec 的 `occurred_at` |
| --- | --- | --- | --- |
| 开始 | `FileOpening` | `DownInfo.StartTime` 可解析时用它；否则若视频文件存在，用文件的**创建时间**；否则用接收时间 | 若 `data.output` 文件存在，用文件的**创建时间**；否则用接收时间 |
| 结束 | `FileClosed` | 接收时间 | `ts` 可解析时用它；否则用接收时间 |

- `raw_type` 保留提供方事件名（DDTV 的 `cmd`、oneLiveRec 的 `video_transmux_finish`）。因此针对原始类型的规则（只能通过保存的规则/API 出现，界面只提供 `FileClosed`、`StreamEnded` 与“任意事件”）会同时匹配同一请求合成出的开始与结束事件；按 `FileClosed` 或任意事件写的规则只会对相应事件各触发一次。
- **时间都是近似值**：`DownInfo.StartTime` 与 `ts` 之外的“文件创建时间”来自本机文件系统（best-effort），不是录制引擎报告的精确开始时间；无时区的 `YYYY-MM-DD HH:MM:SS` 按 UTC 解释（不会随主机时区变化）。接收时间才是 BiliLiveLoom 获知事件的时间。参考实现会先睡 1 秒再读元数据、再延迟 5 秒发结束事件；这里不复制这些延迟，两个事件共享同一个 `received_at`。
- 文件创建时间只对本机常规文件做一次 `metadata` 查询，且**只探测本地盘符绝对路径**（形如 `C:\...` 或 `C:/...`）；UNC（`\\server`、`//server`）、根相对路径（`/server`、`\server`）、混合前缀（`/\server\share`、`\/server/...`）、盘符相对路径（`C:relative`）以及扩展/设备命名空间（`\\?\...`、`\\.\...`）一律不探测，直接退回接收时间，避免在单一 WebHook 线程上从不可信负载打开 SMB 共享（NTLM 泄露/阻塞）。映射的网络盘符（如 `Z:\...`）以及指向共享的目录联接（junction）仍会被当作本地盘符路径探测，这是本机配置带来的剩余风险，不由此处的路径前缀过滤覆盖。文件不存在、不是文件或文件系统不提供创建时间时同样退回接收时间。
- 为了不让同一请求的开始/结束事件（以及同日同一房间的分片）因为跨越日期边界而被拆进不同分组，适配器会写入自己的 `session_id`：DDTV 为 `ddtv-<room>-<YYYYMMDD>`，oneLiveRec 为 `oneliverec-<channel 或 unknown>-<YYYYMMDD>`，日期取开始事件时间（UTC）。这是事件上的分组提示，供订阅者把同一对事件配在一起；旧版用它聚合场次的 `live.sessions` 已移除，它不再产生历史记录行，也不是提供方提供的会话 id。
- 路径会用现有的 `classify_webhook_path` 处理：文件位于 `records_dir` 下时 `relative_path` 为工作区相对路径；否则 `relative_path` 保留负载中的原始路径，同时 `absolute_path` 保存解析后的绝对路径候选。路径中的 `..` 与越界绝对路径仍受现有自动化文件策略约束。

## 事件 ID 与幂等

去重依据是 `<data_dir>/webhook-ledger.json`：键为 `(source, id)`（`source` 是 `EventSource::as_str()`，例如 `ddtv`、`oneliverec`、`custom`、`bililive_recorder`）。同一个 `id` 经两个不同提供方上报会各自被接受；相同来源的同一 `id` 才是重复。升级前 `live.json` 里的旧事件以保留来源 `legacy` 写入，并按 `id` 单独匹配（复刻旧版按原始 id 去重的行为），因此任何提供方重投旧 id 都会被判重。各提供方的 id 规则：

- BililiveRecorder：负载自带的 `id` / `EventId`。
- custom / blrec：负载自带的 `id` / `eventId`，否则用事件类型、房间、文件与时间计算的稳定哈希（`custom-…` / `blrec-…`）。
- DDTV：`ddtv-<12 字节 SHA-256 前缀>`，输入为合成种类（`FileOpening`/`FileClosed`）、`cmd`、`room_id`、选中的视频路径、原始 `StartTime` 文本。相同负载重投得到相同的一对 id；开始与结束 id 不同；同一文件的 `StartRecording` 与 `RecordingEnd` 因 `cmd` 不同也不会冲突；不同文件、房间或 `StartTime` 不会冲突。
- oneLiveRec：`oneliverec-<12 字节 SHA-256 前缀>`，输入为合成种类、负载 `id`（若有）、原始 `ts`、`platform`、`channel`、`input`、`output`。相同负载重投得到相同的一对 id；开始/结束、不同输出文件、不同 `ts` 或不同提供方事件 id 互不冲突。

因此：

- 相同请求重投时两个事件都会命中已有 `(source, id)`，返回重复提示，不新增账本行、不再次触发 EventHub/自动化。
- 两个合成事件 id 不同，所以第一次投递时都会入库；同一请求不会自我去重。
- 幂等只按 id 判断，不比较负载内容：如果提供方用相同语义字段重发但格式不同（例如路径大小写/分隔符变化），DDTV 的 id 可能不同而被当作新事件；固定间隔重发同一 JSON 则稳定去重。
- 账本有界：默认最多保留 2000 条且只保留 30 天（按 `received_at`）。超出窗口的同一 id 重投会再次被当作新事件——旧版 `live.json` 固定最多保留 600 条事件且不按时间过期，同样不是永久幂等；提供方的稳定 id 只在保留窗口内保证幂等。
- 幂等账本只保存元数据；EventHub 订阅者收到的是完整的内存事件（含 `raw`）。重启后完整事件不会从账本恢复。

## 进入哪些存储

| 存储 | DDTV / oneLiveRec | 说明 |
| --- | --- | --- |
| `webhook-ledger.json` 幂等账本 | 两个合成事件都进入（各一行元数据） | 受 `webhook_blacklist` 约束；命中黑名单时不入账、不发布。只写 `source` / `id` / `received_at` / `event_type` / `room_id`；不写 `raw`、标题、房间名、文件路径。 |
| 旧版 `live.events` / `live.sessions`（`live.json`） | **已移除** | 不再写入 `live.json`；升级时读取一次旧文件（见下文），之后归档为 `live.legacy-*.json`。没有可展示的旧版事件列表。 |
| EventHub 发布（`RecordingEvent.source` 为 `ddtv` / `oneliverec`） | 两个事件按顺序各发布一次 | 订阅者收到的是正常化的 `FileOpening` / `FileClosed`，含完整 `raw`（仅内存）。 |
| 自动化规则 `run_rules_for_event` | 与其它 WebHook 事件相同，走同一个 EventHub 订阅 | **`execution.automation_paused` 默认且当前为真，所有规则动作与规则通知继续被该开关拦截；本适配器没有放宽任何门禁。** 上传暂停、订阅自动暂停等其它门禁也不受影响。 |
| 录制开始/完成通知（`recorder_notify_start` / `recorder_notify_end`） | 不触发 | 这两个开关仍只适用于 `bililive_recorder` 与 `ffmpeg_internal` 事件（与 blrec/custom 一致）；需要通知时使用（解除暂停后的）自动化规则。 |
| 统一录制存储（直播录制页的场次 / 尝试 / 媒体文件，`recording_store`；也是「直播记录」与概览录制统计的唯一来源） | **不进入** | 该领域存储只接受 BililiveRecorder WebHook 与进程内录制引擎事件，并只接受工作区相对路径。即使文件位于 `records_dir` 内，DDTV / oneLiveRec / blrec / custom 事件也**不会**被映射成领域场次、尝试或媒体文件；这是有意的保守边界，避免把外部提供方的路径与生命周期语义混入本地录制领域。需要后续处理时使用自动化规则。 |

自动化规则对文件的访问沿用现有策略：文件位于 `records_dir` 内时可直接使用；位于目录外时需要显式开启「允许 custom / blrec / ddtv / oneliverec WebHook 引用录制目录之外的绝对文件路径（高风险）」，否则依赖文件的任务动作会以“录制文件不在录制目录内”之类的错误失败（纯通知动作不受影响）。DDTV / oneLiveRec 的文件通常位于 BiliLiveLoom 工作区之外，所以实际使用自动化前通常需要开启该开关。不要通过放宽工作区路径校验来绕过它。

## 幂等账本与旧 `live.json` 升级

### 幂等账本 `webhook-ledger.json`

- 位置：`<data_dir>/webhook-ledger.json`（`LEDGER_FILE`，`schema_version = 1`）。每条记录只有 `source`、`id`、`received_at`、`event_type`、`room_id`；`raw`、标题、房间名、`session_id` 与任何文件路径从不落盘。完整事件只在内存中用于 EventHub 分发，重启后不会恢复。
- 键：`(source, id)`；`legacy` 来源的条目按 `id` 匹配所有提供方（见上）。
- 边界：最多 2000 条（`MAX_ENTRIES`），保留 30 天（`TTL_DAYS`，按 `received_at`）。超过任一边界时丢弃最旧的 `received_at` 条目；在加载与每次插入后都会裁剪。
- 写入时机：黑名单 → 账本早查（重复直接返回，不做领域映射、不通知、不发布）→ BililiveRecorder 领域映射/保存（失败即返回错误，不进入以下步骤）→ 锁内重查并插入 + 裁剪 + 原子持久化 → 通知 → revision bump → EventHub 发布。
- 失败：账本读取失败 / 无法解析 / 版本不受支持时，以空账本启动并给出后台警告；无法解析或版本不支持的文件会先复制为唯一命名的 `webhook-ledger.json.corrupt-<时间戳>[-序号]`（原文件保留，同一秒多次备份也不会互相覆盖）。**读不出来**（I/O 错误）的账本文件会先尝试复制；复制不了时把原文件移动到同规则的唯一备份名，保证下一次保存不会在没有留存的情况下覆盖它。账本写入失败只记录后台警告，事件仍在内存中接收（内存账本继续去重）并发布；下一次成功写入时持久化。账本 I/O 不会阻止事件接收、领域映射、通知或发布。
- 崩溃窗口：账本写入发生在发布之前。如果进程在账本写入后、EventHub 发布前崩溃，重投会被当作重复而不再发布该事件（自动化等订阅者收不到这一次）；如果账本写入失败后进程重启，重投可能被再次接收并发布。账本目标是避免重复处理，不提供跨重启的精确一次投递。

### 旧 `live.json` 一次性导入

- 数据目录中不再写入或更新 `live.json`。启动时若录制领域存储加载成功且其 `legacy_live_imported` 标记为 false：
  - 若 `live.json` 不存在：启动时立即把录制存储中的标记置为 true 并保存，不读取、不归档任何文件（若此时保存失败，下次启动重试）。
  - 若存在：用严格类型化结构解析（不使用 `read_json_or_default`，不会把损坏文件当空文件或静默备份）；与旧读取器一致，缺少 `sessions` 或 `events` 数组时按 `#[serde(default)]` 视为空数组，但数组/字段类型错误仍整体拒绝，并把旧事件 id 以 `legacy` 来源写入幂等账本（幂等、可重复执行）。旧事件同样受 2000 条 / 30 天边界约束：超出窗口的旧 id 不会被保留，对应重投不再去重。
  - 旧 `sessions` 一次性转换为已结束的领域历史：会话 id 为 `legacy-live:<旧 id>`（空/重复旧 id 用确定性的 `legacy-live:session-<序号>` / `legacy-live:<旧 id>-<序号>` 兜底），全部为 `Ended` + `LegacyImport`（旧 `active` 会话在升级时结束；旧 `ended_at` 缺失时用该会话的最后更新时间，而不是升级时间，避免在 300 场上限的保留排序中把旧记录排到真实近期记录之前）；每个会话生成一个尝试 `<sid>:attempt:1`（引擎记为 `Bililive`，并带“原始引擎未知”的尝试警告）和每个可用文件一条视频媒体 `<attempt-id>:media:<n>`。
  - 旧文件状态映射：`closed` 且报告体积 > 0 → `Closed`；`recording`（仍打开）、`failed`、零字节 `closed` 或未知状态 → `Failed`（领域存储的已关闭媒体必须非空，导入器不能证明旧打开文件已完成）。旧 `relative_path` 能规范化为可移植相对路径时改写为 `/` 分隔；外部绝对路径（DDTV / oneLiveRec / custom 等）原样保留在 `relative_path` 与 `path`。
  - 去重：按规范化（分隔符、大小写折叠）的视频路径与现有领域媒体及本次导入内已见路径比较；重复文件跳过，因此不会复制已有历史；一个文件都没新增的会话整体跳过。房间池不会被 upsert（导入只写历史）。
  - 只有候选存储通过 `validate()` 才保存；导入行与 `legacy_live_imported = true` 在同一次存储写入中落盘。读取 / 解析 / 校验 / 保存任一失败：标记保持 false，`live.json` 原样保留，给出后台警告，下次启动重试。
  - 成功后 best-effort 把 `live.json` 改名为 `live.legacy-<UTC 时间戳>.json`（目标已存在时追加序号避免覆盖）；归档失败只警告，标记已置位，不会再次导入。若录制领域存储加载失败（`recording_store = None`），整个导入与归档跳过（账本也不播种），下次启动重试。
  - 账本播种先于存储保存持久化：若账本写入后、存储写入前崩溃，下次启动会幂等地重新播种并重试导入，旧 `live.json` 仍在，不会丢失。若存储写入后、归档前崩溃，标记阻止再次导入，旧 `live.json` 留在原位（归档不自动重试）。
- 因此，「直播记录」与概览统计只来自统一录制存储：本机 FFmpeg、mesio、内嵌录播姬的录制，外部 BililiveRecorder 的 WebHook 映射，以及上述一次性导入的旧 `live.json` 行。**DDTV、oneLiveRec、blrec、custom 的新录制从来不在这个领域存储中，移除 `live.json` 后它们也不会出现在历史中；它们的 WebHook 事件仍进入幂等账本、EventHub 与（解除暂停后的）自动化。**

## 已知限制

- 只处理上述两个提供方事件；DDTV 的其它 `cmd`（开播、下播、保存弹幕等）会被 400 拒绝，oneLiveRec 的其它事件类型同理。需要忽略的负载请只把对应事件配置为 WebHook 事件，或把它们转发到 `/webhook/custom`。
- 每个 DDTV 请求只产生一对事件（最后一个匹配的视频条目）；oneLiveRec 每个请求一个输出文件。没有真实“开始写入”信号，`FileOpening` 只是合成事件。
- 不做元数据补全：oneLiveRec 的标题/主播名通常为空；DDTV 的弹幕路径不落库为独立字段；不做 ffprobe、不读标签、不下载封面。
- 不做跨请求合并：同一场直播的多个分片会分别产生自己的开始/结束对（可在之后解除暂停的自动化里按需处理）。
- 开始时间中的文件创建时间是近似值；无时区时间按 UTC；只有本地盘符绝对路径会做创建时间探测（UNC、根相对、混合/设备命名空间不探测；已映射网络盘与共享联接点仍是本机配置风险，见上文路径说明）。
- 非数字 `channel` 的 oneLiveRec 事件无法关联直播间（见上）。
- 接收器本身不重试、不鉴权（仅回环地址）；提供方是否重发决定了幂等是否有用。DDTV 默认只推送一次，oneLiveRec 的重试由提供方决定。
