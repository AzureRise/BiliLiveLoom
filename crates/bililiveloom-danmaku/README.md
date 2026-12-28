# `bililiveloom-danmaku`

Independent, blocking Bilibili live danmaku engine for BiliLiveLoom. It has four
layers:

1. The **standalone `Recorder`** (existing API, kept compatible): connects to a
   public room's danmaku WebSocket, records text chat as a single
   DanmakuFactory-compatible XML document per session, reconnects with bounded
   backoff and stops cleanly. It still records only `<d>` rows.
2. The **full-content protocol/data layer** (additive): decodes chat, gifts,
   guards, SuperChat, room changes and supporting room/interaction signals;
   exposes `DanmakuCaptureOptions`, deterministic XML rows, the phase-0
   header/root flags, bounded raw JSON and bounded UID/kind stats; and supports
   opt-in authenticated token acquisition. It is **not yet wired** into the
   standalone recorder; the live transport consumes it.
3. The **deterministic segment coordinator/writer** (additive):
   `DanmakuSegmentCoordinator` owns the per-session segment state — temp XML
   writers, the bounded pre-open FIFO, dedup (business ids + reconnect replay
   guard), sequence/accounting/stats and exactly-once terminal sealed/failed
   records; `DanmakuSegmentActor` adds one ordered single-ingress thread; and
   binding/policy-aware `recover_temp_xml`/`salvage_temp_xml_bytes` handle
   crash leftovers. The crate itself stays network/store-free; the core
   crate's `danmaku_binding` module now wires it for session-bound capture
   (see "Backend wiring status" below).
4. The **live full-content transport** (additive):
   `DanmakuLiveSession` owns one worker thread and at most one WebSocket for a
   room, obtains a token and advertised hosts, parses every notification with
   the full parser and delivers all normalized events to a sink or channel. It
   reconnects with bounded backoff, refreshes the token/host list per attempt,
   and exposes lifecycle/auth/error/counter status. The core starts one
   transport per recording `LiveSession`, feeds its sink into the bounded
   ingress ring of a single ordered dispatcher, and persists bindings/recovery
   state in the recording store (see "Backend wiring status" below).

It has **no dependency on FFmpeg or the video recording pipeline**.

This crate is self-contained. Nothing outside `crates/bililiveloom-danmaku/`
(except the workspace member list and `Cargo.lock`) is needed to build or use
it.

## Features

- Anonymous `wss://` connection using `rustls` (ring provider, webpki roots),
  implemented with a small blocking RFC 6455 client over `std::net::TcpStream`.
- Bilibili auth with `protover: 2` (zlib-compressed JSON notifications), so no
  Brotli dependency is required.
- Anonymous token acquisition when no token is supplied: WBI-signed requests
  to the public `nav` and `getDanmuInfo` HTTPS endpoints, with no cookies or
  user credentials. A caller-supplied token skips these HTTP calls.
- Opt-in authenticated token acquisition: a validated in-memory
  `DanmakuCredentials` cookie is sent only on the `getDanmuInfo` request;
  `buvid`/`buvid3` is sent in the auth body and cookie as the reference clients
  do. Token/cookie values are redacted from `Debug` and never logged.
- One capture file per recording session, reserved with create-new semantics.
  Existing files are **never** truncated or overwritten (`_2`, `_3`, ...).
- Bilibili XML rows compatible with the existing DanmakuFactory path, with a
  persisted wall-clock origin and monotonic elapsed times.
- Heartbeats, idle detection, bounded exponential backoff, optional retry
  budget, and immediate wake-up on stop (socket shutdown + condition variable).
- Progress callback and final outcome: connecting, connected, disconnected,
  stopped, final XML path, message count and clock origin.
- Standalone recorder: single background thread, no async runtime, no unbounded
  event/message queue, and bounded framing/decompression limits.
- Full-content parser/data layer: `DANMU_MSG`, `SEND_GIFT`, `GUARD_BUY`,
  `SUPER_CHAT_MESSAGE`, `ROOM_CHANGE`, plus non-XML `INTERACT_WORD`, room
  lifecycle and room-stats events. Known duplicate/aggregate commands
  (`SUPER_CHAT_MESSAGE_JPN`, `COMBO_SEND`) are ignored rather than duplicated.
- `XmlRow`/`XmlHeader`/`render_document` emit BililiveRecorder-style
  `d`/`gift`/`guard`/`sc` rows and the phase-0 `roomchange` extension with
  `server_ts`, `ts_src`, `raw` and root flags. XML escaping and XML 1.0
  character filtering follow the existing writer.
- Never reads cookies, keychains, browser data or environment credentials; an
  account cookie is only used when a caller explicitly supplies one.
- Live full-content transport: `DanmakuLiveSession` owns one dedicated worker
  thread and at most one WebSocket per room, fetches a fresh room token and
  advertised host list per attempt (the WBI `nav` key is cached), parses every
  notification with the full parser and delivers all normalized events —
  including kinds with no XML row — to a sink or channel. Raw retention follows
  the same `SessionCaptureOptions`; event ticks use the process-wide
  `host_tick_ms()` time base.
- Live reconnect/auth/status: bounded exponential backoff with reset on success,
  advertised-host rotation with configured-endpoint fallback, prompt stop during
  connect/backoff/read (an in-flight token HTTP request and OS DNS lookup are
  not cancelled), retry exhaustion as an explicit
  `LiveStopReason::RetriesExhausted` plus `LiveDisconnectReason`, a
  session-stable `buvid`, and a one-time anonymous fallback on failed
  authenticated token acquisition or WebSocket `AuthRejected` of a
  credentials-fetched token (`LiveAuthMode::Degraded`). `status()` exposes
  connecting/connected/reconnecting/stopped, auth mode, endpoint, last error
  and counters; `join()` returns the final outcome.
- Deterministic, mutex-serialized `DanmakuSegmentCoordinator` (no background
  thread, no system-clock reads): call-order segment assignment with
  `max(0, recv_tick - open_tick)` positions, overlapping open/draining
  segments, pre-open/post-close buffering, session-end discard, and an explicit
  `succeeded` helper flag that requires at least one sealed segment. The mutex
  is not an ordered ingress; `DanmakuSegmentActor` owns one coordinator on a
  dedicated thread and applies events/commands from one ordered queue
  (fire-and-forget `enqueue_event`, `barrier`, snapshots served as commands).
- Mandatory media probe at accept: `SegmentMediaProbe::MediaPresent` or
  `NoMedia` must be passed. Sealing requires the open's `has_media` **and** an
  explicit `MediaPresent`, so an empty/metadata-only part can never seal as
  success; there is no implicit default accept. `succeeded` is a
  necessary-condition flag, not an attempt-level verdict — the supervisor still
  owns video-attempt success/failure.
- Streaming segment XML writer: temp files only under
  `<final-dir>/.loom-danmaku/<binding>.xml.tmp`; header flushed at open; flush
  every 1 s/64 rows, `sync_data` roughly every 10 s and `sync_all` at seal using
  caller ticks; no-clobber hard-link promotion to the same-base final XML; no
  final `.xml` for rejected/empty/session-end segments. Default caps: 64
  open/draining writers and 1,024 undrained terminal records; opening fails
  closed at either cap and resumes once records are drained.
- Ingestion and dedup: raw JSON is pruned at ingestion — raw option off counts
  the retained raw as stripped, and raw option on with raw larger than
  `raw_max_bytes` drops it whole (never truncates it) and counts
  `raw_events_oversized`; discarded raw is neither buffered nor included in the
  buffer byte weight. Within an epoch only stable business ids suppress
  duplicates; identical chat repeats are kept. Reconnect replay covers business
  ids and fingerprints (bounded 120 s/16,384 entries, per-occurrence
  multiplicity), but fingerprint suppression is **skipped when the event has no
  server timestamp**. Disabled/non-recordable kinds are filtered before dedup
  and excluded from sequence/UID stats.
- Uniqueness/caps: binding id, seq, ordinal and lexically normalized final XML
  path are unique per session (`sub/..` aliases and, on Windows, case aliases
  are detected; symlinks are not resolved). Duplicate ordinal, open cap and
  pending-record cap are distinct `CoordinatorError`s.
- Structured terminal `SegmentXmlRecord`s (`Sealed` or `Failed` with reason,
  rows, bytes, paths, ticks/seqs, temp-retention/cleanup info) are delivered
  **exactly once** by `drain_records`; accept/reject return only
  `Result<(), CoordinatorError>` and `record_for` is an inspection snapshot.
  Writer failures found asynchronously by `on_event`/`tick` are queued the same
  way and never duplicated. This is distinct from video `FileClosed`.
- Binding/policy-aware crash recovery: `recover_temp_xml` requires the expected
  session/segment binding and an explicit policy; only
  `InterruptedAcceptedVideo` may publish a normal final and
  `FailedOrRejectedDiagnostic` writes a `.failed[.N]` sibling. It rejects
  temp/final aliases and symlinks/non-regular paths, streams bounded lines to a
  fresh sibling, fsyncs, no-clobber promotes, and quarantines with no-replace
  naming. `salvage_temp_xml_bytes` remains the pure in-memory salvage helper.

## Usage

```rust
use bililiveloom_danmaku::{Recorder, RecorderConfig, RecorderEvent, RetryPolicy};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let retry = RetryPolicy {
        initial_backoff: std::time::Duration::from_secs(1),
        max_backoff: std::time::Duration::from_secs(30),
        multiplier: 2.0,
        jitter: 0.2,
        max_retries: None, // retry until stopped; set Some(n) to bound retries
    };
    let config = RecorderConfig::new(6, "直播间显示名", "recordings")
        .with_retry(retry)
        .with_output_file("recordings/custom.xml"); // optional explicit target

    // The capture file and its XML header exist when this returns.
    let recorder = Recorder::start_with_callback(config, |event| match event {
        RecorderEvent::Connecting { attempt, endpoint, .. } => {
            eprintln!("connecting (attempt {attempt}) to {endpoint}");
        }
        RecorderEvent::Connected { file_path, .. } => {
            eprintln!("connected, recording to {}", file_path.display());
        }
        RecorderEvent::Disconnected { reason, retry_in, .. } => {
            eprintln!("disconnected: {reason} (retry in {retry_in:?})");
        }
        RecorderEvent::Stopped { file_path, messages, .. } => {
            eprintln!("stopped: {messages} danmaku in {}", file_path.display());
        }
    })?;

    // ... later, when the video recorder stops ...
    recorder.stop();                 // non-blocking request
    let outcome = recorder.join();   // wait for Stopped and the final XML path
    println!("{} rows in {}", outcome.messages_recorded, outcome.file_path.display());
    Ok(())
}
```

`Recorder::start(config)` is the same without a callback. Dropping an unjoined
`Recorder` stops and joins the worker, so the XML document is finalized even if
`join` is never called. `join` always requests a stop first; to observe a
natural `RetriesExhausted`/`Fatal` ending, wait for
`RecorderEvent::Stopped` (or poll `is_running`) before joining.

### API summary

| Item | Purpose |
| --- | --- |
| `RecorderConfig` | Room id/display name, `OutputTarget::{Directory, File}`, `RetryPolicy`, `Timeouts`, ordered `wss://` endpoints, `DanmakuIdentity`, optional `credentials` and `anonymous_fallback`. `new(...)` plus `with_*` builders. |
| `Recorder` | `start`, `start_with_callback`, `stop`, `join`, `output_path`, `origin_unix_ms`, `is_running`, `is_connected`, `messages_recorded`, `attempts`, `room_id`, `room_name`, `auth_degraded`. |
| `RecorderEvent` | `Connecting`, `Connected`, `Disconnected { reason, retry_in }`, `Stopped { file_path, messages, reason, last_error, .. }`. |
| `DisconnectReason` | `Connection`, `AuthRejected { code }`, `Protocol`, `UpstreamClosed`, `IdleTimeout`, `Writer` (fatal). |
| `StopReason` | `Requested`, `RetriesExhausted`, `Fatal`. |
| `RecorderOutcome` | Final path, origin, row count, attempts, stop reason, last error, `auth_degraded`. |
| `DanmakuMessage` | Normalized text chat: `text`, `uid`, `username`, `color`, `mode`, `font_size`, `sent_at_ms`, `received_at_ms`; `from_notification`, `from_json_str`, `from_json_slice`. |
| `DanmakuEvent`, `DanmakuEventKind`, `parse_notification`, `parse_notification_value` | Full normalized events and their classification as event / ignored duplicate / unsupported / malformed. Includes host receive stamps, validated `server_ts_ms`, and optional bounded raw JSON. |
| `DanmakuCaptureOptions`, `XmlFlags`, `RowSkip` | Gift/SuperChat/guard/room-change/server-timestamp/raw switches (with the phase-0 defaults) and root flags; conversion reports disabled kinds vs kinds with no XML row. |
| `XmlRow`, `XmlRowKind`, `XmlHeader`, `render_document` | Deterministic rows (`d`, `gift`, `guard`, `sc`, `roomchange`), dedup key, element-specific fields, and root header/flags for the future segment writer. |
| `SessionCaptureOptions` | The one immutable per-session options value (room/session ids, frozen `DanmakuCaptureOptions`, raw/buffer/dedup/timing/UID limits, `max_open_segments`/`max_pending_records`). Derives root/row flags, filtering and `RawRetention`; `with_record_limits` replaces the caps. |
| `DanmakuSegmentCoordinator` | `new`, `on_event`, `tick`, `open_segment`, `accept_segment(seq, closed_tick_ms, SegmentMediaProbe)`, `reject_segment`, `reject_segment_at`, `session_end`, `drain_records`, `pending_record_count`, `record_for`, `stats`, `summary`, `options`. Accept/reject return `Result<(), CoordinatorError>`; terminals come only from `drain_records`. |
| `DanmakuSegmentActor` | `spawn`, `enqueue_event`/`on_event`, `barrier`, `open_segment`, `accept_segment`, `reject_segment*`, `tick`, `session_end`, `drain_records`, `pending_record_count`, `record_for`, `stats`, `summary`, `options`. Owns one coordinator on one thread; every call is a command on one ordered queue. |
| `LiveSessionConfig` | `new(SessionCaptureOptions)` plus `with_retry`, `with_timeouts`, `with_endpoints`, `with_identity`, `with_credentials`, `with_anonymous_fallback`, `validate`. Frozen capture/room options, auth, retry, timeouts and fallback endpoints. |
| `DanmakuLiveSession` | `start(config, sink)`, `start_with_channel(config)`, `stop`, `join`, `status`, `stats`, `auth_mode`, `is_running`, `is_connected`, `is_stop_requested`, `room_id`. Owns one transport worker thread and at most one WebSocket. |
| `LiveSessionStatus`, `LiveSessionOutcome`, `LiveSessionStats` | Snapshot (state, auth mode, endpoint, last error, counters) and final outcome (stop reason, auth mode, counters, explicit error). |
| `LiveSessionState`, `LiveAuthMode`, `LiveDisconnectReason`, `LiveStopReason`, `LiveSessionError` | `Connecting`/`Connected`/`Reconnecting`/`Stopped`; `Anonymous`/`Authenticated`/`Degraded`; connection/token/auth/protocol/idle/internal errors; `Requested`/`RetriesExhausted`/`Fatal`; start errors. |
| `host_tick_ms` | Process-wide monotonic host tick used for `DanmakuEvent::recv_tick_ms`; use the same function for `SegmentOpen::opened_tick_ms` and close/tick commands. |
| `SegmentOpen`, `SegmentOpened`, `SegmentMediaProbe` | Open request (binding id, seq, ordinal, final video path, anchor tick/unix, `has_media`), acknowledgement (final XML/temp paths, buffered rows routed, `temp_created`), and the mandatory accept-time probe result (`MediaPresent`/`NoMedia`). |
| `SegmentXmlRecord`, `SegmentXmlState`, `SegmentXmlFailure` | Terminal sealed/failed record: session/binding/seq/ordinal, paths, rows/bytes, by-kind, event-seq range, ticks, `temp_retained`/`cleanup_error`, and failure reason (`Rejected`/`EmptyMedia`/`FinalXmlExists`/`Writer`/`Seal`/`SessionEnded`). |
| `SessionStats`, `SessionSummary`, `EventDisposition`, `EventReport` | Session counters (classification, by-kind, raw incl. `raw_events_oversized`, buffer/overflow, drops, UID snapshot, flush/sync/temp-cleanup) and the per-event disposition/failure report; `succeeded` requires ≥1 sealed segment with explicit `MediaPresent` (necessary condition, not attempt success). |
| `CoordinatorError` | `Result` error for invalid options/binding/video path, duplicate seq/binding/ordinal/final path, existing final/temp, open/pending caps, unknown/already-terminal segment, ended session, stopped actor and I/O. |
| `xml_path_for_video`, `temp_xml_path_for`, `TEMP_XML_DIR_NAME` | Same-base final XML path and `.loom-danmaku/<binding>.xml.tmp` temp path helpers. |
| `RecoveryBinding`, `RecoveryPolicy`, `RecoveryRequest`, `XmlRootIdentity` | Binding/policy-aware recovery request: expected session/segment ids plus either `InterruptedAcceptedVideo` (caller verified non-terminal binding + accepted non-empty video) or `FailedOrRejectedDiagnostic`. |
| `salvage_temp_xml_bytes`, `recover_temp_xml`, `SalvagedXml`, `TempRecoveryOutcome`, `RecoveryError`, `MAX_RECOVERY_*` | Pure in-memory salvage (returns root identity) and the streaming, no-clobber, binding-checked file recovery helper. |
| `DanmakuCredentials`, `TokenSource`, `DanmuToken` | Opt-in authenticated `getDanmuInfo` request builder/fetch (WBI plus Cookie header), redacted debug output, server `host_list` parsing. |
| `UniqueUidTracker`, `KindCounts`, `UniqueUidCounts` | Bounded per-kind distinct non-zero uid sets and per-kind accepted counters. |
| `protocol` module | `Packet`, `DecodeLimits`, `ProtocolError`, `decode_message`, `encode_packet`, `auth_packet`, `heartbeat_packet` and operation/version constants. |

Callbacks run synchronously on the recorder thread; keep them short. A panicking
callback is caught and does not stop the recording.

## Capture format

```xml
<?xml version="1.0" encoding="UTF-8"?>
<i recording_start_time_ms="1700000000000">
  <d p="0.123,1,25,16777215,1700000000123,0,12345,0" user="name">hello</d>
</i>
```

- `recording_start_time_ms` is the session clock origin in Unix milliseconds.
  It is generated once, flushed with the header, returned by
  `Recorder::origin_unix_ms()` and repeated in `Connected`/`Stopped` events and
  `RecorderOutcome`.
- `p[0]` is elapsed seconds since that origin, measured with a monotonic
  `Instant` (so system clock changes do not affect it). `p[1]` mode, `p[2]`
  font size, `p[3]` color, `p[4]` server send time in Unix milliseconds (or the
  local receive time when absent/implausible), `p[5]` pool `0`, `p[6]` uid,
  `p[7]` row id `0`.
- `user` is the escaped sender name. Text is XML-escaped; characters illegal in
  XML 1.0 are dropped, and tab/LF/CR are written as `&#9;`/`&#10;`/`&#13;` so
  every row stays on one physical line.
- While connected, buffered rows are flushed within about one second even when
  no further rows arrive (the worker checks a timer on every read poll,
  including idle read timeouts), or after 64 rows, and always when the document
  is finalized. Finalization is idempotent; `Drop` performs it if the worker
  did not.
- Directory target: `<sanitized room name>_<YYYYMMDD-HHMMSS>.xml` using local
  time. Explicit file target: the given path if free. On collision both append
  `_2`, `_3`, ... to the stem and reserve the name with `create_new`, so a
  concurrent writer can never be overwritten.
- Empty room names (or names consisting only of dots/spaces/illegal
  characters) fall back to `room-<id>`; reserved Windows device names are
  prefixed with `_`; stems are capped at 80 characters.

The standalone `Recorder` described above still records only text `DANMU_MSG`
notifications; it ignores gifts, SuperChats, guards, enter messages and room
status and does not use the full-content options. That is intentional
compatibility for the current backend capture path. The additive data layer
below provides the full parser/XML support that the live transport and segment
coordinator use.

## Full-content data layer (additive, not wired to `Recorder` yet)

`parse_notification(bytes, &ReceiveStamp, RawRetention)` returns a
`ParsedNotification` whose `outcome` is one of:

- `Event(DanmakuEvent)` — a recognized, valid notification;
- `Ignored(reason)` — `SUPER_CHAT_MESSAGE_JPN`/`_JP` (translation duplicate) or
  `COMBO_SEND` (gift aggregate); never produces a row;
- `Unsupported` — e.g. protobuf `SEND_GIFT_V2` or a future command;
- `Malformed { reason }` — a recognized command with missing/invalid fields, or
  input that is not UTF-8 JSON / not an object with a string `cmd`.

Supported commands and exact XML mapping (verified against
BililiveRecorder's `BasicDanmakuWriter.cs` and the bundled DanmakuFactory
2.1.2):

| Command | XML row |
| --- | --- |
| `DANMU_MSG` (any `:suffix`) | `<d p="elapsed,type,size,color,ts,0,uid,0" user="..." ts_src="server\|host">text</d>` |
| `SEND_GIFT` | `<gift ts="..." uid="..." user="..." giftname="..." giftcount="..." [price cointype server_ts] ts_src="server\|host" />` |
| `GUARD_BUY` | `<guard ts="..." uid="..." user="..." level="1..3" count="..." [server_ts] ts_src="server\|host" />` |
| `SUPER_CHAT_MESSAGE` | `<sc ts="..." uid="..." user="..." price="..." time="..." [server_ts] ts_src="server\|host">text</sc>` |
| `ROOM_CHANGE` | `<roomchange ts="..." title="..." area="..." parent_area="..." ts_src="server\|host" />` |

`ts_src` is emitted on every row; it is `server` only when
`DanmakuCaptureOptions.server_timestamp` is on and a plausible platform
timestamp exists. For `<d>`, `p[4]` is the server time when
`ts_src="server"`, else the host receive Unix time. Extended rows always place
by `ts` (host-relative) and only include `server_ts` under the same condition.
Host-relative placement is integer milliseconds formatted as `seconds.mmm`
(the caller supplies `elapsed_ms`; no clock is read by the row layer).

`ROOM_CHANGE`'s `<roomchange>` element is a phase-0 extension beyond
BililiveRecorder. DanmakuFactory 2.1.2 accepted a sample containing it without
error (it renders `d`/`gift`/`guard`/`sc` and silently ignores `roomchange`);
the XML declaration/root remains a normal `<i>` document. Consumers that
strictly reject unknown elements would need the phase-0 R9 fallback (separate
sidecar); that is not implemented.

`INTERACT_WORD` (`data.msg_type` 1 enter / 2 follow / 3 share / 4 special
follow / 5 mutual follow / other preserved), `PREPARING`, `LIVE`, `WARNING`,
`CUT_OFF` and `ROOM_REAL_TIME_MESSAGE_UPDATE` are parsed into normalized
`DanmakuEventKind` variants for future session signals. They have
`xml_element() == None`, are always rejected as `RowSkip::NotRecordable`, and
are not part of the documented XML row counters. `GUARD_MSG`, `GIFT` and other
unrecognized/WIP commands are `Unsupported`, not invented mappings.

Root header and rows:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<i recording_start_time_ms="1767000004321" room_id="5440" session_id="session-id" segment_id="segment-id" loom_version="1" gift="1" super_chat="1" guard="1" room_change="1" server_timestamp="1" raw="0">
  <d p="0.000,1,25,16777215,1767000001200,0,12345,0" user="alice" ts_src="host">hello</d>
  <gift ts="1.234" uid="12345" user="alice" giftname="辣条" giftcount="1" server_ts="1767000005000" ts_src="server" />
  <guard ts="2.000" uid="12345" user="alice" level="3" count="1" server_ts="1767000006000" ts_src="server" />
  <sc ts="3.500" uid="12345" user="alice" price="30" time="60" server_ts="1767000007000" ts_src="server">super chat text</sc>
  <roomchange ts="4.000" title="new title" area="虚拟主播" parent_area="娱乐" ts_src="host" />
</i>
```

`DanmakuCaptureOptions` defaults: gift off, SuperChat on, guard on,
room-change on, server timestamp on, raw off. Mapping of the existing settings
is documented on the type. `RawRetention`/`options.raw` controls raw JSON:
the XML `raw` attribute mirrors BililiveRecorder (`info` for chat, `data` for
the other rows), and the full compact notification JSON is available alongside
the event when retained. Each retained raw string is capped at
`DEFAULT_RAW_MAX_BYTES` (8 KiB) per parse; oversized raw is omitted
(`ParsedNotification::raw_omitted`), never truncated into invalid JSON.

`DanmakuEvent::business_id()` (gift `tid`, guard `data.id`, SuperChat
`data.id`), `fingerprint()` and `dedup_key()` provide bounded dedup inputs.
Chat fingerprints follow `(uid, sent_at_ms, text, color, mode)`; other kinds
hash their validated server timestamp and business fields with field-length
prefixing. Business ids longer than 64 chars are hashed. The coordinator-side dedup,
sequence and accounting state machine built on these keys is
`DanmakuSegmentCoordinator` (see the next section); it also uses
`UniqueUidTracker`/`KindCounts` for bounded UID and per-kind stats.

## Segment coordinator and writer (deterministic core, no backend wiring)

`DanmakuSegmentCoordinator::new(SessionCaptureOptions)` freezes the options for
the session (R11) and performs no I/O until `open_segment`. Every method takes
`&self` and serializes through an internal `Mutex`; there is **no background
thread** and **no system-clock read**. That mutex is **not an ordered
ingress**: concurrent calls are ordered by lock acquisition, not engine order,
and the calling thread holds the lock across that call's temp-file I/O
(including `sync_all` at seal). For wiring, use `DanmakuSegmentActor` (below),
which owns the coordinator on its own thread and applies events/commands from
one queue. The transport/actor must supply:

- `DanmakuEvent::recv_tick_ms` (host monotonic stamp from the transport) and
  `transport_epoch` (increments on reconnect);
- `SegmentOpen::opened_tick_ms` (anchor) and `opened_unix_ms` (root
  `recording_start_time_ms`), plus the final video path and binding id;
- closing ticks to accept/reject/`session_end`, and periodic `tick(now)` calls
  to drive idle flush/sync timers.

Typical actor flow:

```rust
use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuSegmentActor, SegmentMediaProbe, SegmentOpen,
    SessionCaptureOptions,
};
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = SessionCaptureOptions::new(
        5440,
        "live-session-id",
        DanmakuCaptureOptions { gift: true, raw: true, ..DanmakuCaptureOptions::default() },
    );
    let actor = DanmakuSegmentActor::spawn(options)?;
    // Transport callback: non-blocking enqueue. The backend dispatcher must send
    // transport events and supervisor commands from one ordered source.
    // actor.enqueue_event(event)?;
    // On supervisor SegmentOpened:
    let opened = actor.open_segment(SegmentOpen::new(
        "binding-id", 1, 0, PathBuf::from("recordings/part001.mp4"), 1_000, 1_767_000_000_000,
    ))?; // final XML recordings/part001.xml; temp recordings/.loom-danmaku/binding-id.xml.tmp
    // On SegmentClosed: the media probe is mandatory; accept returns only an ack.
    actor.accept_segment(opened.seq, 12_000, SegmentMediaProbe::MediaPresent)?;
    for record in actor.drain_records()? {
        // Emit the future internal DanmakuFileClosed event from this record.
        let _ = record;
    }
    // ... on session stop:
    let _summary = actor.session_end(13_000)?;
    Ok(())
}
```

### Ordered single-ingress actor

`DanmakuSegmentActor::spawn(options)` builds one `DanmakuSegmentCoordinator` and
owns it on a dedicated thread. Every operation is a command on one
`std::sync::mpsc` queue, applied one at a time in queue order:

- `enqueue_event(event)` only enqueues, so a transport callback never waits for
  disk I/O; `barrier()` or any synchronous call waits until everything enqueued
  before it has been applied.
- `on_event`, `open_segment`, `accept_segment`, `reject_segment*`, `tick` and
  `session_end` wait for their result. `accept_segment` returns
  `Result<(), CoordinatorError>`; terminal records come only from
  `drain_records`.
- Read-only snapshots (`stats`, `summary`, `pending_record_count`,
  `record_for`, `options`) are commands too: they observe every command
  enqueued before them and never take the core lock on the caller thread.
- **Ordering responsibility:** queue order is send order. If a transport thread
  and a supervisor thread call the actor independently, the relative order of
  their commands is whichever send enters the queue first. The backend must
  enqueue both transport events and supervisor Open/Close commands from one
  ordered dispatcher. The actor removes lock/mutex interleaving inside the
  session; it cannot infer engine order between independent senders.
- Dropping the actor handle enqueues shutdown after already-queued commands and
  joins the actor thread. XML writers are closed without publishing final files
  on shutdown; call `session_end` first if deterministic discard
  counters/records are wanted. A stopped actor maps to
  `CoordinatorError::ActorStopped`.

### Assignment, buffering and lifecycle

- **Assignment is call order** (phase-0 §3.2/§3.3), not a clock comparison. The
  position is `max(0, recv_tick_ms - opened_tick_ms)` in integer ms, formatted
  as `seconds.mmm`. Pre-open/post-close events buffer FIFO and are drained into
  the next opened segment; an event processed before `open` but stamped after
  the anchor keeps its positive offset, one stamped before the anchor clamps to
  `0.000`. Rows are never sorted by tick and never moved after assignment.
- **Open/overlap:** opening a new segment makes the previous target draining
  (its writer remains open and can still be sealed/rejected). Closing a
  non-target seals/fails only that segment; only closing the current target
  clears the target. New events then buffer until the next open.
- **Buffer (R5):** `SessionCaptureOptions::buffer_max_rows` (default 8,192) and
  `buffer_max_bytes` (default 8 MiB) bound the pre-open FIFO. Oldest rows are
  dropped first and counted (`dropped_buffer_overflow_rows/bytes`, buffer
  `peak`). A single row larger than the byte bound is dropped with the same
  counters; overflow only applies while no target is current. Byte accounting
  uses the rendered row at the maximum `u64` elapsed offset, a deliberate upper
  bound for actual row lengths.
- **R4 empty/metadata-only:** pass `SegmentOpen::with_has_media(false)` when the
  part is known empty; such a segment is still the event target but creates no
  temp/final XML. Otherwise supply the **mandatory** probe at accept:
  `accept_segment(seq, tick, SegmentMediaProbe::NoMedia)` for empty or
  `SegmentMediaProbe::MediaPresent` for non-empty. Effective media is
  `open.has_media && media == MediaPresent`; there is no implicit default
  accept and a segment suppressed at open can never be resurrected. Empty
  segments end as `Failed(EmptyMedia)` and their rows count in
  `dropped_empty_segment_rows` (including pre-open buffer rows routed into
  it).
- **Reject (R3):** `reject_segment*` removes the temp, counts all assigned rows
  in `dropped_rejected_segment_rows`, clears the target if it was current and
  never re-homes rows. Events arriving after the reject buffer for the next
  segment. `reject_segment(seq, reason)` uses the last tick observed by the
  coordinator; `reject_segment_at` takes an explicit closing tick.
- **Success:** `SessionSummary::succeeded` / `SessionStats::succeeded()` is true
  only when at least one segment opened with media and accepted with an
  explicit `MediaPresent` probe sealed a final XML. A session with only
  empty/rejected/failed segments returns `false` and creates no final XML. A
  sealed segment with zero rows is valid and counts toward `succeeded` (the
  probe confirmed non-empty video). This is a coordinator-side necessary
  condition, **not** an attempt-level success verdict; the supervisor still
  decides whether the recorded video attempt succeeded.
- **Session end:** `session_end(end_tick)` is idempotent. It fails every
  still-open/draining segment with `SessionEnded` (temp removed, rows counted in
  `dropped_session_end_rows`), drops the post-roll buffer into
  `dropped_unassigned_at_end_rows/bytes`, and returns the final summary. Later
  `on_event` calls return `EventDisposition::SessionEnded` and increment
  `events_after_end`; later open/accept/reject calls return
  `CoordinatorError::SessionEnded`. The `Failed(SessionEnded)` records for the
  still-open segments are queued for `drain_records` like any other terminal
  record.
- **Terminal records are delivered exactly once via `drain_records`.** Every
  terminal segment (sealed, rejected, empty, writer/seal/collision failure,
  session end) enqueues exactly one `SegmentXmlRecord`; `accept_segment`,
  `reject_segment*` and `session_end` return only their `Result`/summary and
  never return or emit a record. `drain_records` hands each queued record to
  exactly one caller (a second drain is empty); `record_for(seq)` is an
  inspection-only snapshot and must not be used to emit the future
  `DanmakuFileClosed` event. Writer failures detected by `on_event`/`tick` are
  terminal immediately: they queue one `Failed` record, clear the target and
  later accept/reject calls return `CoordinatorError::SegmentAlreadyClosed`.
  This record is the crate-side analogue of the future internal
  `DanmakuFileClosed`; video `FileClosed` remains separate. If the application
  never drains, new opens are refused once `max_pending_records` (default
  1,024) is reached, so undelivered records cannot silently grow unbounded.

### Temp/final file lifecycle and writer timing

- Final XML path is `final_video_path.with_extension("xml")`; the video path
  must have a file name, must not already end in `.xml`, and its parent
  directory must exist. Binding ids must be 1..=128 ASCII `[A-Za-z0-9_-]`
  characters (they become the temp file stem). Binding ids, supervisor seqs,
  ordinals and final XML paths are unique for the whole session. Path
  uniqueness is lexical: relative paths are anchored at the current directory,
  `.`/`..` are normalized, and Windows paths are case-folded; symlinks and hard
  links are **not** resolved. Duplicate ordinals return `DuplicateOrdinal`;
  duplicate final paths (including `sub/..` or case aliases) return
  `DuplicateFinalXmlPath`. Opening is also refused at `max_open_segments`
  (default 64) open/draining writers with `TooManyOpenSegments`, or while
  `max_pending_records` (default 1,024) terminal records are undrained with
  `PendingRecordsNotDrained`. Both caps are configurable through
  `SessionCaptureOptions::with_record_limits`. A failed `open_segment` call
  consumes no id/seq/ordinal/path; a segment that did open keeps them reserved
  after it terminates.
- Temp: `<final-dir>/.loom-danmaku/<binding_id>.xml.tmp`, created with
  create-new and never truncating an existing temp. An existing final XML at
  open (`FinalXmlExists`), an existing temp (`TempXmlExists`), duplicate
  binding/seq/final path, invalid path/id and I/O errors are `Err`; no state is
  opened. The final directory is never auto-created.
- Header (session/room/segment ids, anchor wall time, frozen root flags) is
  written and flushed at open. Rows are written in receive order. The coordinator
  flushes every 1 s of caller ticks or 64 rows, calls `sync_data` roughly every
  10 s while rows are pending, and writes `</i>\n` + flush + `sync_all` before
  promotion. `stats.flush_calls/sync_data_calls/sync_all_calls` make the policy
  testable with explicit ticks and no sleeps. `tick` and every `on_event` also
  service timers for all open segments; a timer/writer error fails the segment.
- Promotion uses a no-clobber hard link from the complete synced temp to the
  final name, then removes the temp best-effort and syncs the parent directory
  on Unix. On Windows the parent-directory fsync is a no-op; only the temp's
  `sync_all` before the link is guaranteed. A final path that exists at accept
  (including a race after open)
  fails closed with `Failed(FinalXmlExists)`: the existing file is untouched and
  the temp is retained for diagnosis. Filesystems without hard-link support
  fail closed rather than risking an overwrite. If removing the temp name fails
  after a successful link, the final stays `Sealed` with `temp_retained = true`
  and `cleanup_error` set (counted in `temp_cleanup_failures`).
- **Temp retention policy:** reject/empty/session-end remove the temp and
  report `cleanup_error` on failure. Writer/flush/sync failure, seal failure
  and final-collision failure keep the temp under `.loom-danmaku` for diagnosis
  (`temp_retained = true`), per phase-0 §4.1/§4.3. Such a failed binding is
  never published by recovery; a leftover temp is not a final `.xml`.

### Dedup and statistics details

- Ingestion order: non-recordable kinds are ignored; XML kinds disabled by the
  frozen options count as `filtered_disabled_kind`; only then does dedup run for
  enabled recordable events. Disabled/non-recordable events get **no**
  `event_seq`, are not buffered/deduped, and their senders are **not** counted
  in UID stats. Filtering before dedup means a disabled-kind duplicate counts
  only as filtered.
- `events_received = accepted + duplicates_suppressed + filtered_disabled_kind
  + ignored_non_recordable`. At session end, with `buffered_rows == 0` and
  `pending_rows == 0`, `accepted = written_total + dropped_buffer_overflow_rows
  + dropped_unassigned_at_end_rows + dropped_rejected_segment_rows +
  dropped_empty_segment_rows + dropped_writer_failed_rows +
  dropped_session_end_rows`. `written_total`/`bytes_written` count only sealed
  XMLs.
- Internal `event_seq` starts at 1 and increments once per accepted,
  non-duplicate event, before routing. It is not written to the DanmakuFactory
  XML; binding `first_event_seq`/`last_event_seq` and per-kind counts audit it.
- Within one epoch only a stable business id already seen in that epoch is
  suppressed (`duplicates_within_epoch`). Chat has no business id, so identical
  chats are always kept. Across an epoch/transport-epoch change (detected by
  the first event with a different `transport_epoch`), the old epoch's accepted
  business ids and fingerprints seed bounded replay maps
  (`duplicates_replay_business_id` / `duplicates_replay_fingerprint`). A replay
  entry is consumed per occurrence up to its multiplicity; entries older than
  `replay_window_ms` (default 120 s) are ignored; each map is capped at
  `dedup_max_entries` (default 16,384), evicting oldest entries. A fingerprint
  only suppresses when the event's server timestamp does not advance beyond
  the stored record's; chat fingerprints include the server send timestamp, so
  a different timestamp is never suppressed. If the new event has **no** server
  timestamp (`server_ts_ms == None`, e.g. chat with a missing/invalid send time
  or a room change), fingerprint replay suppression is skipped entirely, so
  legitimate identical events after a reconnect are kept; stable business ids
  are still idempotent. Epoch numbers must be monotonic per the transport
  contract; any change is treated as a reconnect.
- Raw retention is enforced at ingestion, before routing/buffering: with the
  raw option off, retained raw JSON is dropped and counted
  `raw_events_stripped`; with it on, missing raw is `raw_events_unavailable`
  and raw larger than `raw_max_bytes` is dropped **whole** (never truncated
  into invalid JSON) and counted `raw_events_oversized`. With raw on, those
  three counters sum to accepted events. Discarded raw is excluded from the
  buffer byte weight, so a small buffer bound is not consumed by raw JSON that
  will never be written.
- `SessionStats` also exposes by-kind accepted/duplicate counts, bounded
  `unique_uids` (`max_unique_uids_per_kind`, default 100,000, with
  `truncated`), raw counters (`raw_events_with_raw`/`_stripped`/`_unavailable`/
  `_oversized`) and temp-cleanup/flush/sync counts. UID sets are runtime only
  and never persisted.

### Crash recovery

Recovery is binding- and policy-aware. `RecoveryRequest` carries the leftover
`temp_path`, the expected normal `final_path`, the expected `RecoveryBinding {
session_id, segment_id }`, and an explicit `RecoveryPolicy`:

- `InterruptedAcceptedVideo` (`RecoveryRequest::interrupted_accepted_video`) —
  the caller has verified that the core binding is still
  `Open`/`Draining`/`Sealing` **and** that the supervisor accepted the
  corresponding video part as existing and non-empty. Only this policy may
  publish a normal final `.xml`.
- `FailedOrRejectedDiagnostic` (`RecoveryRequest::failed_diagnostic`) — the
  binding was already `Failed(Writer)`/`Failed(Seal)`/`Failed(FinalXmlExists)`/
  `Rejected`/empty. Salvage is explicit and diagnostic only: it writes
  `<final>.failed[.N]` and never creates, adopts or modifies the normal final.

The helper cannot read the core binding store or probe video media, so the
policy is a **caller attestation**. A temp retained from a failed/rejected
binding must never be submitted with `InterruptedAcceptedVideo`.

What `recover_temp_xml(&request)` does:

1. **Validation.** Expected session/segment ids must be non-empty.
   `temp_path` and `final_path` must not alias each other (lexical `.`/`..`
   normalization, case-folded on Windows; symlinks are not resolved). Both
   paths must be regular files or absent: symlinks, directories and other
   non-regular entries return `RecoveryError::UnsafePath`, and only `NotFound`
   counts as absent (other metadata errors are surfaced). Nothing is modified
   on any error.
2. **Interrupted policy, existing final.** The final is stream-inspected and
   adopted only if it is a complete closed document whose root
   `session_id`/`segment_id` matches the expected binding
   (`AdoptedExisting`); the final is left byte-for-byte unchanged and any temp
   is left untouched. An incomplete/unreadable final is `FinalConflict`; a
   complete final for another binding is `FinalBindingMismatch`. It is never
   overwritten.
3. **Interrupted policy, temp only.** The temp is stream-salvaged into a new
   sibling `<temp>.salvaged[.N]` created with create-new (skipping names that
   alias the temp/final), flushed and `sync_all`ed, and its root identity is
   checked. A matching sibling is no-clobber hard-linked to the final
   (`Salvaged`), then the sibling and source temp are removed best-effort. A
   binding mismatch deletes the sibling and returns `TempBindingMismatch` with
   the temp untouched. If the final appeared meanwhile, the outcome is
   `FinalConflict` and the source temp stays. A temp with no complete
   declaration/root is quarantined with no-replace naming (`Quarantined`) and
   no final is created. If neither file exists the outcome is `Nothing`.
4. **Diagnostic policy.** The normal final is never touched or created. With
   no temp the outcome is `Nothing`; otherwise the temp is stream-salvaged to a
   create-new `<final>.failed[.N]` sibling, flushed and `sync_all`ed
   (`DiagnosticSalvaged`), leaving the source temp untouched. A binding
   mismatch deletes the new diagnostic and returns `TempBindingMismatch`; an
   unusable temp deletes the new diagnostic and quarantines the temp.
5. **Salvage rules and bounds.** The declaration/root and complete top-level
   row lines are kept; the first torn/invalid line and everything after it are
   dropped, and `</i>\n` is appended when needed. `rows` and
   `dropped_torn_bytes`/`dropped_bytes` report the result. Reads are streamed
   through bounded line buffers: 64 KiB for the header and 8 MiB for a row
   (`MAX_RECOVERY_HEADER_LINE_BYTES`/`MAX_RECOVERY_ROW_LINE_BYTES`); an
   overlong line is drained and treated as torn, so memory stays bounded. The
   source temp is never rewritten in place.
6. **No-replace names.** Salvage siblings, `.failed[.N]` diagnostics and
   `.quarantine[.N]` files are created with create-new/hard-link semantics;
   only `AlreadyExists` tries the next suffix, and existing names are never
   overwritten. `salvage_temp_xml_bytes` remains the pure in-memory helper and
   also returns the parsed root identity (`SalvagedXml::root`).

No-clobber promotion (salvage sibling → final) and quarantine links rely on
hard links within one directory; filesystems without hard-link support fail
closed with an I/O error and no clobber. Parent-directory fsync after promotion
is Unix-only (a no-op on Windows).

## Live full-content session (transport only, no backend wiring)

`DanmakuLiveSession` is the live transport/parser layer. It owns one room's
WebSocket, token acquisition and event parsing; it never opens files, writers or
segments. Give it the same frozen `SessionCaptureOptions` value used for the
`DanmakuSegmentActor` so room id, raw retention and all coordinator options
agree.

```rust
use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuLiveSession, DanmakuSegmentActor, LiveSessionConfig,
    SessionCaptureOptions,
};
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = SessionCaptureOptions::new(
        5440,
        "live-session-id",
        DanmakuCaptureOptions::default(),
    );
    let _actor = Arc::new(DanmakuSegmentActor::spawn(options.clone())?);
    let actor_for_events = Arc::clone(&actor);
    let session = DanmakuLiveSession::start(
        LiveSessionConfig::new(options),
        move |event| {
            // Non-blocking: the actor queue is the event ingress.
            let _ = actor_for_events.enqueue_event(event);
        },
    )?;

    // Supervisor side (later): use the same host_tick_ms() time base.
    // let opened = _actor.open_segment(SegmentOpen::new(..., host_tick_ms(), unix_ms))?;
    // ... the transport never receives segment commands ...

    session.stop();
    let outcome = session.join();
    eprintln!(
        "live session stopped: {:?} (auth {:?})",
        outcome.stop_reason, outcome.auth_mode
    );
    Ok(())
}
```

### Threading, lifecycle and status

- `start(config, sink)` validates the config, spawns one worker and returns.
  The sink runs on that worker for every normalized event; a panicking sink is
  contained. Keep the sink quick: call `enqueue_event` (or send on your own
  queue) rather than doing blocking work on the transport thread.
- `start_with_channel(config)` returns a `std::sync::mpsc::Receiver<DanmakuEvent>`
  instead. That channel is unbounded; the sink API lets the backend choose its
  own handoff/backpressure. Dropping the receiver does not stop the session.
- `LiveSessionState`: `Connecting` for the initial attempt before any failure;
  `Connected` after a WebSocket authenticated; `Reconnecting` after any failed
  attempt or dropped connection (including backoff and retry attempts);
  `Stopped` after the worker ends. `status()` is a lock-only snapshot and never
  waits for network or disk I/O.
- `stop()` is non-blocking: it sets the flag, wakes backoff and shuts the current
  socket. It ends promptly while connecting, reading or reconnecting. An
  in-flight token HTTP request and OS DNS lookup are not cancelled; `join()` and
  `Drop` may wait for them (the HTTP calls are bounded by `timeouts.connect` and
  `timeouts.handshake`). `join()` returns the final `LiveSessionOutcome`.
- `LiveSessionStats` exposes attempts (attempt cycles, including token
  acquisition), successful connections, successful reconnects after the first,
  the current transport epoch, notification counters (delivered/ignored/
  unsupported/malformed), raw-omitted notifications and heartbeats sent.
  `notifications == events_delivered + events_ignored + events_unsupported +
  events_malformed`.
- `LiveAuthMode` is `Anonymous`, `Authenticated` (account credentials or a
  non-zero-uid caller token) or `Degraded` (credentials configured but now
  using anonymous). `status().last_error` carries the latest failure and is
  cleared by a successful connection; `LiveSessionOutcome` reports the final
  stop reason and the error that ended the session (none for a requested stop).

### Reconnect, token and host refresh

- One worker owns at most one live WebSocket. After a failure it waits with the
  configured exponential backoff (jittered, capped) and tries again. A
  successful authentication resets the failure count and starts a new
  `transport_epoch` (1, 2, ...) in the same session; counters are cumulative and
  no new session or queue is created. The retry budget counts consecutive failed
  attempts; exhaustion stops with `LiveStopReason::RetriesExhausted` and the last
  `LiveDisconnectReason`. A requested stop is `Requested` with no error.
- Unless the caller supplied a token, every attempt fetches a **fresh token**
  from `getDanmuInfo` (the WBI mixin key from `nav` is cached for two hours).
  The response's `host_list` is preferred and rotated across attempts; the
  configured `endpoints` are used only when `host_list` is empty. A changed host
  list therefore takes effect on the next attempt without a new session.
  `host_list` entries are validated/bounded by the existing token parser.
- A caller-supplied `DanmakuIdentity` with a non-empty token skips both HTTP
  calls and is used unchanged for every attempt; the caller owns its refresh.
  The configured `endpoints` are used in that mode. A token identity with
  `uid != 0` selects `Authenticated`; `uid == 0` is an anonymous pre-fetched
  token. A caller token takes precedence over `credentials` (the credentials
  are then never sent).
- With `credentials` and no caller token, each attempt calls `getDanmuInfo` with
  the account `Cookie` (OAuth refresh tokens stripped, `buvid3` present) and
  uses the returned non-zero account uid, token and the session buvid in the
  WebSocket auth body. The `Cookie` is placed only on that HTTP request; the
  WebSocket upgrade never carries cookies. Tokens/cookies are never written to
  status/outcomes/errors and are redacted from `Debug`.
- The `buvid` is chosen once per session: with credentials and no caller token,
  the credentials' buvid3 (or its generated fallback, matching the
  `getDanmuInfo` Cookie); otherwise a caller-supplied value; otherwise a
  locally generated value. It is reused on every reconnect and auth body, never
  regenerated per attempt.
- If authenticated token acquisition fails and `anonymous_fallback` is enabled
  (default), the same attempt falls back to the anonymous token flow and
  `auth_mode` becomes `Degraded` for the rest of the session. With fallback
  disabled the attempt fails under the normal retry policy.
- If a WebSocket attempt authenticated with an account token fetched from
  `credentials` is answered with a non-zero `AUTH_REPLY` code (auth rejection)
  and `anonymous_fallback` is enabled, the session switches to `Degraded` and
  makes one immediate anonymous retry (fresh anonymous token, no backoff, not
  consuming the retry budget). Once degraded it never retries the account
  credentials. A rejection of a caller-supplied token, or with fallback
  disabled, is an ordinary failure under the retry policy. The legacy
  `Recorder` is unchanged: it still caches its first token and uses configured
  endpoints.

### Events, ticks and raw content

- Every `OP_NOTIFICATION` body is parsed with the existing
  `parse_notification`, using `RawRetention` derived from
  `SessionCaptureOptions::raw_retention()` (the same `content.raw`/
  `raw_max_bytes` as the coordinator). All `Event(...)` outcomes are delivered,
  including `Interact`, `RoomStatus` and `RoomStats`; the transport does not
  filter by content options or XML recordability. Disabled/ignored/
  non-recordable handling belongs to the coordinator. `Ignored`, `Unsupported`
  and `Malformed` notifications are counted and not delivered; they do not end
  the connection.
- `recv_tick_ms` is `host_tick_ms()` sampled when the WebSocket binary message
  is read; every notification in that message shares the tick. `recv_unix_ms`
  is sampled with it. `transport_epoch` increments per successful connection;
  `transport_seq` starts at 1 per epoch and counts every `OP_NOTIFICATION` body
  processed (including ignored/unsupported/malformed ones).
- **Supervisor contract:** use `host_tick_ms()` for
  `SegmentOpen::opened_tick_ms`, `accept_segment`/`reject_segment*` closing
  ticks and `DanmakuSegmentActor::tick`. Do not derive segment anchors from a
  separate `Instant` origin; only matching host ticks make `p[0]`/`ts` offsets
  correct. The process-wide tick origin is the first call in the process (it
  may start at 0) and is unaffected by wall-clock changes.
- Heartbeats: one is sent immediately after auth, then every
  `timeouts.heartbeat`; any inbound message resets the idle deadline. No
  message for `timeouts.idle` (and no successful auth reply within
  `timeouts.handshake`) fails the attempt and triggers the normal reconnect.
  WebSocket ping frames are answered with pong; protocol/framing errors close
  the socket (best-effort 1002/1007/1009) and reconnect.
- Bounded handling is unchanged: `DecodeLimits`/`WsLimits` apply to every
  message and notification parse; a malformed Bilibili frame ends that
  connection. The parser's per-notification raw strings are bounded by
  `raw_max_bytes`, and an over-limit raw is omitted (`raw_omitted`), never
  truncated.

### Actor bridge

The bridge is the sink closure shown above: transport events are enqueued with
`DanmakuSegmentActor::enqueue_event`, which waits only for queue insertion and
does not touch the coordinator lock. The backend still has to keep transport
events and supervisor Open/Close commands in the intended order (one
dispatcher); the actor queue's order is enqueue order. Segment Open/Close
commands never go to the live session and never open a new socket. A unit test
covers the full mock live server → sink → actor → sealed XML path.

The live session does not tick the coordinator. The backend should call
`DanmakuSegmentActor::tick(host_tick_ms())` periodically (and/or rely on event
ticks) so writers flush and `sync_data` during quiet periods.

## Protocol choices

- Endpoint: `wss://broadcastlv.chat.bilibili.com/sub` by default; the caller
  may supply additional `wss://` endpoints and retries rotate through them. An
  omitted endpoint path defaults to `/sub`.
- Anonymous token: current Bilibili servers close a WebSocket whose auth
  `key` is empty, so with an empty token the first attempt performs two public
  HTTPS calls (later attempts reuse the cached WBI key and fetch only a fresh
  token). `GET https://api.bilibili.com/x/web-interface/nav` yields the WBI key
  URLs (accepted even though the anonymous response says "not logged in");
  their stems are mixed with the standard permutation table and cached for two
  hours in the session. Then `getDanmuInfo` is called with
  `id`, `type=0`, `web_location=444.8`, `wts` and `w_rid = md5(sorted,`
  `percent-encoded query + mixin_key)`. The returned token goes into the auth
  packet `key`. Anonymous token requests carry only
  User-Agent/Referer/Origin/Accept headers and never a `Cookie` header. An
  authenticated token request (only when a caller supplies
  `DanmakuCredentials`) adds `Cookie: buvid3=...; <account cookies>` (OAuth
  `refresh_token` entries are stripped); anonymous-mode requests never send
  cookies. The WebSocket upgrade/authenticated socket handshake never carries
  cookies. `DanmuToken::hosts` exposes the returned `host_list`. The legacy
  `Recorder` continues to select its configured endpoint list; the new
  `DanmakuLiveSession` prefers and rotates the advertised hosts and uses its
  configured endpoints only when `host_list` is empty. A caller-supplied token
  skips both HTTP calls (the configured endpoints are then used).
- Packet: 16-byte big-endian header (`packet_len`, `header_len`, `version`,
  `operation`, `sequence`). Auth (`op=7`) and heartbeat (`op=2`) use version 1
  and sequence 1. Notifications are `op=5`; auth replies are `op=8`; heartbeat
  replies are `op=3`.
- Auth body: `{"uid":0,"roomid":<id>,"protover":2,"platform":"web","type":2,"key":"<token>"}`
  plus `"buvid":"<buvid3>"` when available/generated (the recorder always adds
  one when the caller did not supply it; BililiveRecorder and rust-srec send a
  `buvid` too; both the legacy recorder and the live session use a
  session-stable value). `protover: 2` keeps compressed notifications on zlib.
  The auth
  reply must be JSON with a numeric `code`; `0` succeeds, any other value is
  `AuthRejected { code }`.
- Heartbeat body: `[object Object]` (15 bytes, 31-byte packet). One heartbeat
  is sent immediately after authentication (live checks showed some edges only
  delivered notifications after the first heartbeat), then every
  `timeouts.heartbeat` (default 30 s). Any inbound message counts as liveness;
  no message for `timeouts.idle` (default 90 s) reconnects.
- Version 3 (Brotli) packets and unknown versions are skipped rather than
  failing the message; they are never requested. Malformed zlib, truncated
  framing, oversized packets and oversized messages drop the connection and
  trigger a normal reconnect.
- Invalid or non-text notification JSON is ignored (one odd message does not
  end the connection; the live session counts it as malformed).

### Bounds (defaults)

| Bound | Value |
| --- | --- |
| WebSocket frame payload | 4 MiB |
| WebSocket message (reassembled, including fragments) | 8 MiB |
| Bilibili packet (compressed or decompressed leaf) | 4 MiB |
| Total decompressed bytes per message | 8 MiB |
| zlib nesting depth | 4 |
| Packets visited per message (containers and leaves) | 16,384 |
| Heap event queues | none; one message at a time |

`protocol::DecodeLimits` exposes these for direct protocol use; the recorder
uses the defaults. They are intentionally fixed in this round so a recording
cannot grow memory without bound.

Segment-coordinator defaults (`SessionCaptureOptions`): 8,192 buffered rows /
8 MiB, 8 MiB raw max, 16,384 dedup entries, 120 s replay window, 100,000 UIDs
per kind, 64 open/draining writers and 1,024 undrained terminal records.
Recovery bounds the header line to 64 KiB and a row line to 8 MiB.
The live transport uses the same `DecodeLimits`/`WsLimits` and raw bound, one
worker thread and at most one active socket; its `start_with_channel`
convenience is an unbounded `mpsc` queue.

## Standalone recorder lifecycle and threading

1. `start` validates the configuration, reserves the capture file, writes and
   flushes the XML header and clock origin, then spawns one worker thread.
2. The worker cycles through: `Connecting` → anonymous token fetch when the
   identity has no token → TCP connect (per-address `timeouts.connect`) → TLS
   handshake → WebSocket upgrade → auth → `Connected`. DNS/connect/TLS/
   handshake/token failures become `Disconnected` and a retry after the
   computed backoff.
3. After authentication, each failed connection uses the backoff sequence
   `min(max_backoff, initial_backoff * multiplier^(failures-1))`, plus up to
   `jitter * base` random extra, always capped at `max_backoff`. `max_retries`
   bounds consecutive retries (`Some(0)` means no retry); a successful auth
   resets the failure count. Exhaustion emits `Disconnected { retry_in: None }`
   followed by `Stopped { reason: RetriesExhausted }`.
4. `stop()` raises a flag, wakes a backoff wait and shuts down the current
   socket. A connected session sends a WebSocket close frame, the XML is
   finalized and flushed, and one `Stopped` event is emitted. No `Disconnected`
   is emitted for a requested stop.
5. A writer or finalization failure is fatal (`StopReason::Fatal`); the session
   is not retried because a new connection would write to the same broken file.

One session = one worker + one XML writer + one clock origin, across any
number of reconnects. `stop()` is safe to call repeatedly and from any thread.
The stop-path socket clone stays registered for the entire authenticated
attempt, and WebSocket reads check the stop flag and their deadline before
every read. A peer that trickles a partial frame therefore cannot delay
`stop`/`join`/`Drop` or extend the auth/idle deadlines beyond their configured
values.

**DNS caveat:** the operating system's DNS lookup (`ToSocketAddrs`, used for
WebSocket hosts and inside the token HTTP client) cannot be cancelled or given
a deadline through the standard library. This crate does not bound that lookup:
`stop()` still returns immediately, but `join()`/`Drop` may wait for DNS
resolution to return. `timeouts.connect` bounds each TCP connect after
resolution, not the lookup itself. An in-flight anonymous-token HTTP request is
also not interrupted by `stop()`; it uses the `ureq` request timeout derived
from `timeouts.connect`/`timeouts.handshake`, but any DNS lookup inside it has
the same limitation. A custom bounded resolver is not implemented in this
round.

## Anonymous mode and authentication

These helpers and rules are shared by the standalone `Recorder` and
`DanmakuLiveSession`; the live session's per-attempt token/host refresh and its
WebSocket-`AuthRejected` degradation are described in its section.

`DanmakuIdentity::default()` is `uid = 0` with an empty token. That triggers
the anonymous token fetch described under Protocol choices. The crate never
reads cookies, keychains, browser data or environment credentials, and the
WebSocket handshake never sends cookies. Two opt-in paths exist:

1. **Caller-supplied token.** Pass `DanmakuIdentity::authenticated(uid, token)`
   via `RecorderConfig::with_identity`; the recorder uses that token as-is and
   does not call `nav`/`getDanmuInfo`. A non-zero uid must match the token's
   account (config validation rejects a non-zero uid with an empty token). An
   optional `buvid` can be attached with `DanmakuIdentity::with_buvid`; the
   recorder otherwise generates a local `buvid3` for the auth body. Tokens
   appear only in the auth packet `key` and are redacted from `Debug`.
2. **Account cookie.** Build `DanmakuCredentials::from_cookie(cookie)` and pass
   it with `RecorderConfig::with_credentials`. The cookie must contain a
   non-empty `SESSDATA` and a positive numeric `DedeUserID` (conflicting or
   invalid values are rejected without echoing the cookie). The first attempt
   (and, in `DanmakuLiveSession`, every attempt) then calls
   `TokenSource::authenticated_danmu_token(room_id, &credentials)`: the
   WBI-signed `getDanmuInfo` query is unchanged, and the
   request adds the account cookies plus a `buvid3` as a `Cookie` header. The
   returned token is paired with `uid = DedeUserID` and the account/request
   `buvid3` in the auth body. The cookie is held only in memory, is not
   serializable, and is redacted from `Debug`.

   If authenticated token acquisition fails and `anonymous_fallback` is true
   (the default), the attempt retries token acquisition anonymously and
   `RecorderOutcome::auth_degraded` becomes `true` (also readable via
   `Recorder::auth_degraded()`). With fallback disabled the attempt fails with
   a normal connection/retry error. Error strings never contain the cookie or
   token.

`TokenSource::anonymous_danmu_token` and `TokenSource::authenticated_danmu_token`
are public blocking helpers returning `DanmuToken` (redacted `Debug`; token
accessor is a credential). They are the crate-side request builder for a
future host account/lease provider: the host still owns choosing the account,
refreshing/revoking it, and releasing it at session end. The `getDanmuInfo`
`Cookie`/WBI shape follows current reference clients; if Bilibili changes the
endpoint, `TokenSource` and `DanmakuCredentials::request_cookie` are the single
adaptation points. Live end-to-end verification of an authenticated account
was not performed in this round (no account was available); the request
construction, cookie validation, redaction, query signing and auth-body shape
are covered with fake fixture values.

## Testing

```sh
# All offline tests (unit + in-crate mock HTTP/TLS/WebSocket servers + doctest)
cargo test --locked -p bililiveloom-danmaku
```

Coverage highlights:

- packet framing/encoding, header validation, multiple/extended headers;
- zlib JSON decoding, nested layers, corrupt/truncated/trailing data, bombs,
  shared decompression budget, depth/packet/size limits;
- RFC 6455 accept-key vector, handshake parser (status, case-insensitive
  headers, masking direction, extensions/subprotocols, oversized/incomplete/
  folded/duplicate headers), frame lengths, fragmentation, control frames,
  UTF-8 validation, close codes and limits;
- XML escaping, illegal XML 1.0 characters, attribute/text round-trip through
  quick-xml, origin persistence, idempotent finalization and `Drop`;
- unique file naming for directory/file targets and no-overwrite behavior;
- retry/backoff sequence, reset, retry budget, jitter bounds and overflow;
- MD5 RFC 1321 vectors, WBI key extraction/mixing/signing against independently
  computed values, `nav`/`getDanmuInfo` JSON parsing, error handling and token
  redaction;
- full-content parser: every supported command and payload field, guard-level
  and timestamp validation, count clamping, `_JPN`/`COMBO_SEND` ignore
  classification, unknown commands, invalid UTF-8/JSON and malformed
  envelopes, bounded raw retention, and dedup key/fingerprint stability and
  length bounds;
- XML rows/header: reference `d`/`gift`/`guard`/`sc` attribute layout,
  `roomchange` extension, `ts_src`/`server_ts`/`p[4]` under the server-flag
  combinations, optional gift/guard fields, integer-ms offset formatting,
  strict XML round-trip of hostile user/attribute text and illegal XML 1.0
  characters, raw-attribute gating, root flags and closed empty documents;
- authentication helpers: cookie validation/redaction, `refresh_token`
  stripping, local `buvid3` shape, signed `getDanmuInfo` query, `host_list`
  validation/bounding and `buvid` in the auth body;
- bounded UID stats: per-kind uid sets, uid 0/non-uid exclusion and per-kind
  cap/truncation behavior, plus per-kind counters;
- segment coordinator (integration, `tests/segment_coordinator.rs`): pre-open
  FIFO order/clamped and positive offsets, call-order assignment across
  overlapping open/draining segments, post-close buffering, same-base MP4/FLV
  naming and temp lifecycle, sealed-record fields, mandatory explicit
  `MediaPresent`/`NoMedia` probes and empty/metadata suppression at open and
  accept, failed/empty parts never counting toward `succeeded`, reject without
  re-homing, session-end discard of open segments and post-roll,
  exactly-once terminal delivery through `drain_records` (second drain empty;
  `record_for` inspection only) for seal/reject/session-end, row and byte FIFO
  overflow (oldest drop + oversized single row), within-epoch business-id
  dedup with identical-chat repeats kept, reconnect replay
  multiplicity/timestamp/window rules plus no-timestamp events kept after
  reconnect, bounded UID stats, raw/root-flag consistency, oversized-raw
  pruning and raw-less buffer weight, 1 s and 64-row flush plus 10 s
  `sync_data` driven by explicit ticks, uniqueness/collision cases plus
  duplicate ordinals/open caps/pending-record gate and normalized `..`/case
  path aliases, final-XML race collision (fail closed, temp retained), actor
  queue ordering (`enqueue_event` before an open is buffered then drained with
  its positive offset; snapshots/barrier/drain through the actor), and strict
  XML parsing of every produced final document;
- crash recovery: torn/complete temp salvage, exact dropped-byte accounting,
  binding/policy checks (diagnostic salvage never publishes a final and leaves
  the source temp; a wrong temp binding removes the sibling and keeps the
  temp; an existing final for another binding is `FinalBindingMismatch`),
  alias/symlink/directory rejection, no-replace quarantine and diagnostic
  naming, bounded overlong-row truncation with exact dropped bytes, quarantine
  of an incomplete header, existing-final adoption only when complete,
  invalid-final conflict without overwrite, nothing-to-do, and pure salvage
  rejection of unusable buffers;
- internal unit tests for bounded dedup maps (cap eviction, window expiry,
  multiplicity merge/consume), injected row-write/flush/`sync_data` failures
  (segment fails, target clears, temp retained for diagnosis, later events
  buffer, accounting balances, second drain empty and `record_for` still
  inspectable), a retained `Failed(Writer)` temp being diagnostic-only through
  recovery (no final XML, source temp unchanged), temp-creation failure leaving
  no open state, and option validation;
- live session transport (unit tests in `src/live_session.rs` against local mock
  HTTP and TLS/WebSocket servers): all eight `DanmakuEvent` kinds delivered from
  one compressed batch with host ticks/epoch/seq and raw retention while
  ignored/unsupported/malformed notifications are only counted; anonymous token
  and advertised-host refresh across a socket drop and host change with a
  session-stable buvid; account Cookie only on `getDanmuInfo` (absent from the
  WebSocket upgrade and from `Debug`/status/outcome); WebSocket `AuthRejected`
  one-time degradation to anonymous (and no credential retry afterwards),
  fallback-disabled explicit failure, configured-endpoint fallback when no host
  is advertised; prompt stop during TLS connect, connected reads and reconnect
  backoff; idle-timeout failure under a zero retry budget; unreachable-endpoint
  and token-fetch retry exhaustion with explicit errors; no additional socket
  attempt while connected; and the mock live
  server → sink → `DanmakuSegmentActor` → sealed XML bridge (including
  non-recordable events being counted by the actor);
- end-to-end against a local TLS/WebSocket mock (using a caller-supplied
  fixture token so it stays offline): anonymous auth body, compressed
  notifications, event order, reconnect into the same XML, prompt stop, `Drop`
  finalization, auth rejection/connection-refused retry exhaustion,
  protocol-error recovery and panic-safe callbacks;
- reliability regressions: a peer that authenticates and then trickles a
  never-completing partial frame (or stops reading) cannot make `stop`/`join`
  or `Drop` wait (asserted under 1 s); trickled partial frames during auth and
  after auth cannot extend the handshake or idle deadlines; a single row
  written before a quiet period is visible on disk within the timer-flush
  window while the session is still connected and not finalized;
- malformed Bilibili frames are answered with a best-effort WebSocket close
  1002; the production `webpki-roots` store rejects the self-signed mock
  certificate; tens of thousands of tiny frames decode in order while the
  frame-buffer cursor preserves partial frames across compaction.

Manual compatibility check: a generated document containing all five row kinds
was converted with the bundled DanmakuFactory 2.1.2
(`-i sample.xml -o sample.ass --ignore-warnings --force`) both with and without
`raw="1"`/raw attributes. Both conversions exited 0; `d`, `gift`, `guard` and
`sc` were rendered (including the Chinese gift/guard names and SuperChat
text), while `roomchange` and the extra attributes were silently ignored.

The real-network smoke test is ignored by default and additionally gated by an
environment variable:

```sh
BILILIVELOOM_DANMAKU_LIVE_ROOM=<real room id> \
  cargo test -p bililiveloom-danmaku --test live_public_room -- --ignored --nocapture
# optional: BILILIVELOOM_DANMAKU_LIVE_SECONDS=15   (clamped to 3..=60)
# optional diagnostic: BILILIVELOOM_DANMAKU_LIVE_TOKEN=<pre-fetched token>
#   skips the automatic anonymous-token fetch and exercises the supplied-token path
```

It needs network access to a currently live public room, records for a short
window, then checks connection success, clean finalization, origin persistence
and row count. It is not part of the required offline suite and its success
depends on Bilibili being reachable and the room being live.

Local verification on 2026-12-28 (Windows, rustc 1.101.0, public Bilibili
endpoints reachable):

- `cargo test --locked -p bililiveloom-danmaku`: 167 unit tests, 2
  full-content API integration tests, 33 segment-coordinator integration tests,
  3 compiled doctests and 2 compile-fail doctests passed; the network live test
  is ignored by default. The compile-fail doctests pin that the removed
  two-argument/boolean implicit-media `accept_segment` forms do not compile.
- Earlier standalone-recorder verification (before the full-content API
  addition): the ignored live test against public room 22490788 connected on
  attempt 1 using the automatic anonymous-token flow, reported
  `StopReason::Requested` and left a finalized XML file. The 10 s window
  contained 0 text rows; an earlier 12 s run with a caller-supplied token
  recorded 1 real `DANMU_MSG` (masked user name, uid 0). These are smoke
  results only: sustained anonymous message throughput was not established,
  and an empty-token auth (without the token fetch) was closed by the server
  before any auth reply. No live authenticated-account run was performed for
  the new cookie path.

The mock tests use a test-only self-signed loopback certificate under
`tests/fixtures/` (see its README). Production code trusts only the bundled
`webpki-roots` store; there is no API to inject test roots.

## Out of scope for this round

- Wiring the live transport and actor into the backend live session:
  `DanmakuLiveSession` now provides the transport/parser worker (token/host
  acquisition, one socket, reconnect, full events) and `DanmakuSegmentActor`
  the ordered coordinator queue, but there is still no backend dispatcher,
  supervisor adapter, `DanmakuBinding`/XML media id allocation, store
  transaction, persistence, startup recovery pass, or `DanmakuFileClosed`
  event emission in this crate. The backend remains responsible for feeding
  transport events and supervisor commands into the actor in one intended
  order, for choosing/bounding the sink queue and draining terminal records.
  The standalone `Recorder` also does not use the live session,
  coordinator or full-content options; it deliberately remains chat-only.
- The bare `DanmakuSegmentCoordinator` is still synchronous and holds its mutex
  across temp-file I/O (including `sync_all` at seal); calling it directly from
  the WebSocket/transport callback can block. Use `DanmakuSegmentActor` so disk
  I/O runs on its thread and snapshots never take the core lock on the caller
  thread. The actor gives ordering, not channel backpressure: if the caller
  outpaces the actor, `enqueue_event` grows its unbounded queue.
- Live transport limits: `start_with_channel` uses an unbounded channel and the
  actor queue is also unbounded, so there is no backpressure from a slow
  consumer back to the transport. The sink runs synchronously on the transport
  worker; a long-blocking sink can delay reads/heartbeats and cause an idle
  timeout/reconnect. `stop()` is prompt for sockets/backoff, but an in-flight
  token HTTP request and OS DNS lookup are not cancellable and can delay
  `join()`/`Drop`. The session is not connected to the backend store, does not
  persist events or cursors, and has no live "resume from last event/epoch"
  semantics beyond the coordinator's replay dedup.
- No-clobber promotion and quarantine rely on hard links within one directory;
  filesystems without hard-link support fail closed (the normal-temp writer
  keeps the temp; recovery returns an I/O error). Directory fsync is
  best-effort and Unix-only; Windows relies on file `sync_all` before the link
  (parent-directory fsync is a no-op). Video+XML path reservation, engine
  adapters that can provide a final path at open, and the supervisor's "no
  accepted segment → no success" attempt policy are host responsibilities.
- Video-file/media probing (size/duration/FFmpeg metadata) is host-side; the
  coordinator consumes only `SegmentOpen::has_media` and the explicit
  `SegmentMediaProbe` at accept. `recover_temp_xml` verifies the expected
  binding against root ids, but the choice of `RecoveryPolicy` is a caller
  attestation: the helper cannot read the core binding store or prove the
  binding is non-terminal/accepted, so the core recovery pass must select the
  policy after its own checks.
- Protobuf `SEND_GIFT_V2`, `GUARD_MSG`/other commands not listed above,
  aggregate/combo rows.
- Brotli (`protover: 3`) decoding.
- A host account lease (choosing/refreshing/revoking an account), HTTP proxies,
  and caching anonymous tokens across sessions. `DanmakuLiveSession` uses
  `getDanmuInfo`'s `host_list`; the legacy `Recorder` still uses its configured
  endpoints. Cookie-based room-token acquisition and `buvid` handling are
  implemented and unit-tested with fixture values, and the live transport is
  covered by local mock HTTP/TLS-WebSocket servers, but **no real-network run
  of `DanmakuLiveSession` and no live authenticated-account capture were
  performed** in this round.
- A fallback for strict DanmakuFactory consumers that reject `<roomchange>`
  (phase-0 R9): the extension is accepted/ignored by the bundled version but
  not yet separated into a sidecar.
- A bounded/injectable DNS resolver: OS DNS lookup is not cancelled or bounded
  by `stop()`/`timeouts.connect` (see the caveats under "Standalone recorder
  lifecycle and threading" and the live session section).
- Resuming/appending to an earlier capture, multiple files per session, or
  deleting empty captures after a total connection failure (an empty but
  well-formed XML document is left behind).
- Recorder live progress events for individual messages (use
  `messages_recorded()`), and a full WebSocket server/general-purpose HTTP
  client.

## Attribution and license

Protocol, message-parsing and XML concepts are derived from
[biliup](https://github.com/biliup/biliup) (`crates/danmaku/src/protocols/bilibili.rs`,
`crates/danmaku/src/output/xml.rs`), which is dual-licensed MIT OR Apache-2.0.
The WBI signing and anonymous `getDanmuInfo` token flow follow biliup's WBI
signer and BililiveRecorder's public auth flow. The XML row conventions also
follow Bilibili live XML as produced by BililiveRecorder. No reference source
code is copied verbatim; attribution headers are present in the source files.
This crate is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

## Backend wiring status (core session-bound capture)

The core crate (`crates/bililiveloom-core/src/danmaku_binding.rs`) now owns the
session-bound capture end to end. The crate's library APIs are unchanged by
that wiring; the legacy standalone `Recorder` API still exists here only until
the follow-up removal commit.

### Implemented in core

- One `DanmakuLiveSession` transport and one `DanmakuSegmentActor` per
  recording `LiveSession` while the effective `danmaku_enabled` flag is on.
  Transport connects are anonymous only (R8); no credentials/token bridge is
  wired. The transport is started at LiveSession creation and only reconnects
  on transport failure (R1) — never on segment switch, attempt retry or engine
  fallback.
- One ordered dispatcher thread per runtime owns every actor mutation:
  supervisor `open`/`accept`/`session_end` commands are prioritized in send
  order, transport rows arrive through a **bounded drop-oldest ingress ring**
  (8,192 rows), and the dispatcher ticks the actor with `host_tick_ms()` every
  250 ms so quiet rooms flush/`sync_data`. Rows dropped by ring overflow are
  counted in `DanmakuSessionCounters::dropped_transport_overflow_events`
  (persisted with the other session counters and shown in the session stats).
  Control priority means an `Open`/`Accept` queued while rows wait in the ring
  is applied before those not-yet-forwarded rows; the rows then land in the
  new target/buffer with offsets clamped to zero. Memory is bounded by the
  ring plus one 256-row batch waiting in the actor's own queue.
- Per-video-segment bindings: binding + same-base XML `MediaFile` are
  persisted before the temp XML is created; the temp is
  `<final-dir>/.loom-danmaku/<binding-id>.xml.tmp`; sealing uses the mandatory
  `SegmentMediaProbe` (`MediaPresent` only for an accepted non-empty video,
  `NoMedia` for empty/rejected parts). Each terminal record is drained exactly
  once and persisted as `DanmakuBinding` state plus the internal
  `LoomEvent::Danmaku(DanmakuFileClosed)` event, distinct from the video-only
  `FileClosed` WebHook event. No XML is published for an empty/metadata-only
  part; buffered rows are counted in the empty-segment drop bucket.
- Completion barrier: a failed XML seal/failure is visible (binding error,
  `state_error`, internal event) and never blocks the video `FileClosed` or
  attempt completion; a completed attempt always has every binding terminal
  (`Sealed`/`Failed`), enforced by store validation.
- Recovery: `RecordingStore::recover_danmaku_bindings` runs at startup after
  the media-state pass. Non-terminal bindings whose video is a verified
  accepted non-empty file go through `recover_temp_xml`
  (`InterruptedAcceptedVideo` — salvage or adopt an existing complete final);
  missing/empty/unaccepted videos fail the binding, delete the temp and never
  publish XML. Retained failed temps get one diagnostic `.failed` sibling;
  unreferenced `.loom-danmaku/*.xml.tmp` orphans are removed. The pass is
  idempotent.
- All video sources go through the same hooks: embedded parts
  (including metadata-only suppression and manual cuts), FFmpeg/mesio time
  segments, and single-file FFmpeg/mesio (Off). Size mode gets XML like any
  other accepted segment. Engine fallback keeps the same LiveSession/
  `DanmakuSession` and ordinals are session-wide.
- Embedded part discovery/naming (`embedded_engine::part_paths`,
  `unique_output_path`, `recover_leftover_parts`) is case-insensitive for the
  `_PART` marker and `.flv`/`.FLV`; the supervisor keys part tracking and
  media-row dedupe by a case-folded path key (on Windows) while storing the
  on-disk spelling. Duplicate `PartClosed`/case-variant reports are counted
  once.

### Remaining / not done here

- **Legacy removal pending.** `Recorder`, `RecorderConfig`, `OutputTarget`,
  `RecorderEvent`, `DanmakuCapture` (core domain/store/UI) and the legacy
  backend functions still exist so the desktop UI/API keeps compiling. Manual
  `Backend::start_danmaku_capture` returns an explicit "unavailable" error,
  `sync_danmaku_captures` no longer auto-starts anything and opens no
  socket/XML; a follow-up removes the dead code/UI. Old standalone XML files
  on disk are untouched; the store `schema_version` stays 1 (additive
  `danmaku_sessions`/`danmaku_bindings` arrays with serde defaults) until that
  removal.
- **Auth bridge pending (R8).** Logged-in token/cookie lease acquisition is
  not wired; the reviewer's H1 (WS auth rejection via close-before-auth-reply
  not triggering the one-time anonymous degradation) concerns that future
  authenticated path only. Anonymous default works.
- **Transport limitations (crate-level, unchanged here):** `stop`/`join`/`Drop`
  are prompt during backoff/socket read but **not** during an in-progress TCP
  connect or token HTTP request (bounded by the connect/timeout values, not
  cancellable); OS DNS lookup is likewise not interruptible. The backend's
  session stop therefore can wait up to those bounds.
- **Raw counters semantics:** with `raw` off the coordinator's
  `raw_events_stripped` stays 0 and oversized parsed raw is reported as
  `raw_events_unavailable` because parsed raw is pruned before reaching the
  actor. These raw counters are not surfaced in the persisted session
  summary; do not document them as working end-to-end.
- Automation/upload/subscription execution stay paused; the new
  `DanmakuFileClosed` event is delivered to in-process subscribers but runs no
  rules. UI binding views and the removal of the standalone danmaku controls
  are follow-ups.
