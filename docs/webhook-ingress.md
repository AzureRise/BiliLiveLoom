# WebHook 入站适配

BiliLiveLoom 的 WebHook 接收器只监听回环地址 `127.0.0.1`（默认端口 `23572`，可在「自动化 → WebHook 事件」修改），用于把外部录播工具的事件接入内存与持久化的直播事件账本（`live.events`）、场次聚合和自动化规则。本文档说明各入站路由接受的负载、DDTV / oneLiveRec 的合成事件语义、时间与路径近似，以及它们分别进入哪些存储。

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
- 请求体上限 2 MiB；每个事件的 `raw` 字段保留原始 JSON（同一请求合成两个事件时两者都保存同一份原始负载，因此不会超过该上限）。DDTV 的弹幕文件路径（`DanmuFile`）不单独提取，仍可从 `raw` 读取。
- 成功返回 200 与 `{"ok":true,"message":"…"}`。原有的单事件提供方仍返回 `事件已接收` / `重复事件，已幂等忽略` / `命中 WebHook 黑名单，已忽略`；DDTV / oneLiveRec 的两事件请求返回汇总，例如 `已接收 2 个事件（FileOpening、FileClosed）`，重投时返回 `重复事件，已幂等忽略（2 个：FileOpening、FileClosed）`。
- 单个请求的事件按 `FileOpening` → `FileClosed` 顺序依次走既有逐事件管线；每个事件各自做黑名单与幂等检查、写入账本并发布到 EventHub。校验在任何入库之前完成；如果进程在写入第一个事件之后、第二个事件之前中断，重投时第一个事件会被判重、第二个事件继续入库（返回 `已接收 1 个事件（FileClosed）；1 个重复事件已幂等忽略（FileOpening）`）。`persist_live` 的磁盘写入失败沿用现有契约，记录为后台警告，不回滚内存账本。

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

`data.channel` 不是数字（例如 oneLiveRec 上报了非 B 站平台）或缺失时，事件仍会进入账本与 EventHub，但 `room_id` 为空：按直播间号限定的自动化规则和黑名单不会命中（黑名单 `*` 除外），也不能形成正常的按直播间聚合的场次文件行。BiliLiveLoom 只跟踪 B 站直播间；若需要完整接入，请在 oneLiveRec 侧使用数字频道号。

## 合成事件、时间与路径

DDTV 与 oneLiveRec 都只上报“完成”。适配器按 BiliLive-Tools 的做法合成两个事件并**同步**发出，不等待、不延迟：

| 事件 | `event_type` | DDTV 的 `occurred_at` | oneLiveRec 的 `occurred_at` |
| --- | --- | --- | --- |
| 开始 | `FileOpening` | `DownInfo.StartTime` 可解析时用它；否则若视频文件存在，用文件的**创建时间**；否则用接收时间 | 若 `data.output` 文件存在，用文件的**创建时间**；否则用接收时间 |
| 结束 | `FileClosed` | 接收时间 | `ts` 可解析时用它；否则用接收时间 |

- `raw_type` 保留提供方事件名（DDTV 的 `cmd`、oneLiveRec 的 `video_transmux_finish`）。因此针对原始类型的规则（只能通过保存的规则/API 出现，界面只提供 `FileClosed`、`StreamEnded` 与“任意事件”）会同时匹配同一请求合成出的开始与结束事件；按 `FileClosed` 或任意事件写的规则只会对相应事件各触发一次。
- **时间都是近似值**：`DownInfo.StartTime` 与 `ts` 之外的“文件创建时间”来自本机文件系统（best-effort），不是录制引擎报告的精确开始时间；无时区的 `YYYY-MM-DD HH:MM:SS` 按 UTC 解释（不会随主机时区变化）。接收时间才是 BiliLiveLoom 获知事件的时间。参考实现会先睡 1 秒再读元数据、再延迟 5 秒发结束事件；这里不复制这些延迟，两个事件共享同一个 `received_at`。
- 文件创建时间只对本机常规文件做一次 `metadata` 查询：路径以 `\\` 或 `//` 开头（UNC / 扩展前缀）时不做探测，直接退回接收时间，避免在单一 WebHook 线程上访问网络共享；文件不存在、不是文件或文件系统不提供创建时间时同样退回接收时间。
- 为了不让同一请求的开始/结束事件（以及同日同一房间的分片）因为跨越日期边界而被拆进不同场次，适配器会写入自己的 `session_id`：DDTV 为 `ddtv-<room>-<YYYYMMDD>`，oneLiveRec 为 `oneliverec-<channel 或 unknown>-<YYYYMMDD>`，日期取开始事件时间（UTC）。这是账本聚合键，不是提供方提供的会话 id。
- 路径会用现有的 `classify_webhook_path` 处理：文件位于 `records_dir` 下时 `relative_path` 为工作区相对路径；否则 `relative_path` 保留负载中的原始路径，同时 `absolute_path` 保存解析后的绝对路径候选。路径中的 `..` 与越界绝对路径仍受现有自动化文件策略约束。

## 事件 ID 与幂等

去重依据是 `live.events` 中是否已存在相同 `id`（内存账本 + 持久化的旧版 live 存储）。各提供方的 id 规则：

- BililiveRecorder：负载自带的 `id` / `EventId`。
- custom / blrec：负载自带的 `id` / `eventId`，否则用事件类型、房间、文件与时间计算的稳定哈希（`custom-…` / `blrec-…`）。
- DDTV：`ddtv-<12 字节 SHA-256 前缀>`，输入为合成种类（`FileOpening`/`FileClosed`）、`cmd`、`room_id`、选中的视频路径、原始 `StartTime` 文本。相同负载重投得到相同的一对 id；开始与结束 id 不同；同一文件的 `StartRecording` 与 `RecordingEnd` 因 `cmd` 不同也不会冲突；不同文件、房间或 `StartTime` 不会冲突。
- oneLiveRec：`oneliverec-<12 字节 SHA-256 前缀>`，输入为合成种类、负载 `id`（若有）、原始 `ts`、`platform`、`channel`、`input`、`output`。相同负载重投得到相同的一对 id；开始/结束、不同输出文件、不同 `ts` 或不同提供方事件 id 互不冲突。

因此：

- 相同请求重投时两个事件都会命中已有 id，返回重复提示，不新增账本行、不再次触发 EventHub/自动化。
- 两个合成事件 id 不同，所以第一次投递时都会入库；同一请求不会自我去重。
- 幂等只按 id 判断，不比较负载内容：如果提供方用相同语义字段重发但格式不同（例如路径大小写/分隔符变化），DDTV 的 id 可能不同而被当作新事件；固定间隔重发同一 JSON 则稳定去重。

## 进入哪些存储

| 存储 | DDTV / oneLiveRec | 说明 |
| --- | --- | --- |
| `live.events` 事件账本（WebHook 事件页、规则运行来源） | 两个合成事件都进入 | 受 `webhook_blacklist` 约束；命中黑名单时不入账、不发布。 |
| `live.sessions` / 文件行（直播记录里的旧版场次聚合） | 进入；同请求的开始/结束合并为一条 `closed` 文件 | 依赖上面的 `session_id` 与相对路径匹配；仅用于账本展示。 |
| EventHub 发布（`RecordingEvent.source` 为 `ddtv` / `oneliverec`） | 两个事件按顺序各发布一次 | 订阅者收到的是正常化的 `FileOpening` / `FileClosed`。 |
| 自动化规则 `run_rules_for_event` | 与其它 WebHook 事件相同，走同一个 EventHub 订阅 | **`execution.automation_paused` 默认且当前为真，所有规则动作与规则通知继续被该开关拦截；本适配器没有放宽任何门禁。** 上传暂停、订阅自动暂停等其它门禁也不受影响。 |
| 录制开始/完成通知（`recorder_notify_start` / `recorder_notify_end`） | 不触发 | 这两个开关仍只适用于 `bililive_recorder` 与 `ffmpeg_internal` 事件（与 blrec/custom 一致）；需要通知时使用（解除暂停后的）自动化规则。 |
| 统一录制存储（直播录制页的场次 / 尝试 / 媒体文件，`recording_store`） | **不进入** | 该领域存储只接受 BililiveRecorder WebHook 与进程内录制引擎事件，并只接受工作区相对路径。即使文件位于 `records_dir` 内，DDTV / oneLiveRec / blrec / custom 事件也**不会**被映射成领域场次、尝试或媒体文件；这是有意的保守边界，避免把外部提供方的路径与生命周期语义混入本地录制领域。需要对这类文件做后续处理时，使用自动化规则。 |

自动化规则对文件的访问沿用现有策略：文件位于 `records_dir` 内时可直接使用；位于目录外时需要显式开启「允许 custom / blrec / ddtv / oneliverec WebHook 引用录制目录之外的绝对文件路径（高风险）」，否则依赖文件的任务动作会以“录制文件不在录制目录内”之类的错误失败（纯通知动作不受影响）。DDTV / oneLiveRec 的文件通常位于 BiliLiveLoom 工作区之外，所以实际使用自动化前通常需要开启该开关。不要通过放宽工作区路径校验来绕过它。

## 已知限制

- 只处理上述两个提供方事件；DDTV 的其它 `cmd`（开播、下播、保存弹幕等）会被 400 拒绝，oneLiveRec 的其它事件类型同理。需要忽略的负载请只把对应事件配置为 WebHook 事件，或把它们转发到 `/webhook/custom`。
- 每个 DDTV 请求只产生一对事件（最后一个匹配的视频条目）；oneLiveRec 每个请求一个输出文件。没有真实“开始写入”信号，`FileOpening` 只是合成事件。
- 不做元数据补全：oneLiveRec 的标题/主播名通常为空；DDTV 的弹幕路径不落库为独立字段；不做 ffprobe、不读标签、不下载封面。
- 不做跨请求合并：同一场直播的多个分片会分别产生自己的开始/结束对（可在之后解除暂停的自动化里按需处理）。
- 开始时间中的文件创建时间是近似值；无时区时间按 UTC；UNC 路径不做探测。
- 非数字 `channel` 的 oneLiveRec 事件无法关联直播间（见上）。
- 接收器本身不重试、不鉴权（仅回环地址）；提供方是否重发决定了幂等是否有用。DDTV 默认只推送一次，oneLiveRec 的重试由提供方决定。
