# Phase 0 design — danmaku XML bound to video segments

Status: core session-bound capture implemented on branch `feat/danmaku-binding`
(see §11) and the legacy standalone capture/UI/crate removal completed on
branch `feat/remove-legacy-danmaku` (see §12; §10 decisions are unchanged). The
original design spike text below is kept as the binding contract.

Scope: make Bilibili live danmaku follow the actual video segments produced by
the refactored recording architecture. One danmaku network session follows one
`LiveSession`; every accepted video `MediaFile` gets a same-base XML. External
BililiveRecorder WebHook XML remains external and is never rewritten by Loom.
Upload and automation execution are paused; this design defines the event
boundary those features will consume later.

## 0. What the current code actually does (evidence)

These facts drive the design; they are not assumptions about a future tree.

* `crates/bililiveloom-core/src/recording/model.rs` has `LiveSession`,
  `RecordingAttempt`, `MediaFile` and a separate `DanmakuCapture`. The capture
  has its own state machine (`DanmakuCaptureState`) and can be created with
  `DanmakuCapture::independent`: `session_id` is empty and it is deliberately
  not tied to any `LiveSession`. `LiveSession.danmaku_captures` and
  `MediaFileOwner::DanmakuCapture` express that independence.
* `crates/bililiveloom-core/src/backend.rs` keeps a
  `Mutex<HashMap<u32, DanmakuHandle>>` keyed by room, a manual-stop set and a
  sync loop (`sync_danmaku_captures`). `start_danmaku_capture`/`stop_danmaku_capture`
  are public manual APIs and currently require the FFmpeg engine. Video attempt
  success/failure is explicitly irrelevant to capture lifetime. There is no
  segment-open/close notification going to the capture at all.
* The FFmpeg supervisor creates one output per process
  (`recording_begin_ffmpeg_attempt`), observes first bytes in `ffmpeg_tick`
  (`started_emitted`), and emits synthetic `recording.started` /
  `recording.output.closed` events through the internal WebHook ingress path
  (`ffmpeg_emit_event` uses `ingest_webhook("/webhook/internal-ffmpeg", ...)`).
  Split parts from the Bililive FLV CLI are registered only *after* the process
  ends (`recording_register_extra_parts`); mesio's writer is given one
  `--output-dir`/`--name`.
* `crates/bililiveloom-core/src/recording/bililive.rs` applies external
  BililiveRecorder events (`FileOpening`, `FileClosed`, ...) into the domain
  store. Those are external-engine events, not internal segment callbacks.
* `crates/bililiveloom-danmaku` is a blocking single-worker recorder:
  `Recorder::start*` reserves a create-new XML file and writes the header
  before spawning the worker; one `XmlWriter` lives for the whole configuration
  lifetime (across WebSocket reconnects). `p[0]` uses
  `XmlWriter.started.elapsed()` (writer creation), `p[4]` uses the platform send
  time when plausible, otherwise local receive time. It records only
  `DANMU_MSG`; gift, guard, SuperChat and room changes are explicitly out of
  scope. `RecorderEvent` is only Connecting/Connected/Disconnected/Stopped.
  The crate can accept an already-fetched `DanmakuIdentity::{anonymous,
  authenticated}` but implements no logged-in token acquisition.
* `native/PHASE0.md` proves the embedded Bililive FLV downloader primitive:
  `PartOpened` fires after the file stream is created, `PartClosed` carries the
  real path, size and duration, followed by `SessionEnded`; callbacks can be
  concurrent and `starting` is emitted synchronously before start returns.
  Part files are `<base>_PARTnnn.flv`, the host renames them later, and a
  metadata-only trailing part (~113 KB) can be produced. No production Rust
  integration exists yet.
* The store (`recording/store.rs`) is schema version 1 and its recovery pass
  only closes capture/media rows; it has no notion of an XML temp file or of
  an XML whose video is missing.
* The working tree also contains parallel in-progress segment settings
  (`RecorderSegmentMode::{Off, Time, Size}`, `recorder_segment_minutes`,
  `recorder_segment_size_mb`, `RecorderOutputFormat`). They are the natural
  policy inputs for the segment planner/reservation in this design; their exact
  names are not assumed below, and they do not change the event contract.

## 1. Decisions in brief

1. A `DanmakuSession` is a 1:1 child of a `LiveSession` and exists for the
   whole live session, including all attempts and retries. Its transport
   reconnects only on transport failure; no video segment switch, attempt
   retry or engine fallback restarts it.
2. A `DanmakuBinding` joins one video `MediaFile` (a segment) to one XML
   `MediaFile`. Binding ordinals are session-wide, not attempt-local.
3. A video segment gets its XML only through the binding: temp file while the
   segment is being written, final same-base file only after the video segment
   is accepted and the XML has a closing root, is flushed and fsynced. A
   session with no accepted video segment produces no XML file.
4. One `DanmakuActor` per `DanmakuSession` is the single serialization point
   for message batches and segment commands. Message-to-segment assignment is
   by actor processing order; row positions are computed from a host monotonic
   receive tick and the segment's open anchor. Platform send time is never used
   for row position, only as a flagged auxiliary timestamp.
5. Messages received while there is no current target (before the first
   segment, between segments, while a segment is being sealed) go into a
   bounded FIFO and are attached to the next segment that opens.
6. Internal segment events are a new typed supervisor→coordinator contract,
   not WebHooks. `FileClosed` remains a video-only event and does not wait for
   XML; a separate internal `DanmakuFileClosed` event is emitted after seal.
   External WebHook XML is out of scope.
7. The danmaku crate is split into transport/parser and a segment-aware XML
   writer. The old continuous-file `Recorder` contract and the standalone
   `DanmakuCapture` entity/UI/API are removed, not kept compatible.

## 2. Domain and session model

### 2.1 Entities

Proposed names (implementation may rename, but the relationships are required):

```rust
// recording/model.rs — replaces DanmakuCapture / DanmakuCaptureState
pub enum DanmakuSessionState { Connecting, Receiving, Reconnecting, Stopped }

pub enum DanmakuSessionStopReason {
    SessionEnded, Disabled, Interrupted,
    AuthFailed, TransportExhausted, WriterFailed,
}

pub struct DanmakuSession {
    pub id: String,
    pub session_id: String,                 // LiveSession.id, never empty
    pub room_id: u32,
    pub state: DanmakuSessionState,
    pub options: DanmakuCaptureOptions,     // frozen for this LiveSession
    pub auth: DanmakuAuthRef,               // non-secret descriptor, see §6.5
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub stop_reason: Option<DanmakuSessionStopReason>,
    pub last_error: Option<String>,
    pub connections: u32,                   // transport attempts that connected
    pub reconnect_count: u32,
    pub bindings: Vec<String>,              // DanmakuBinding ids, ordinal order
    pub stats: DanmakuSessionStats,
}

pub struct DanmakuCaptureOptions {
    pub gift: bool,
    pub super_chat: bool,
    pub guard: bool,
    pub room_changes: bool,
    pub server_timestamp: bool,
    pub raw: bool,
}
```

`DanmakuSession.state` tracks **transport health only**. Once the WebSocket has
fatally stopped (`Stopped` with a reason), the session stays in the store and
the actor still creates empty XML files for later accepted video segments
until the `LiveSession` ends. This is required by the rule "every accepted
video segment gets its XML"; the root flags and the session state tell a
consumer that the XML's emptiness may mean "danmaku was unavailable", not "no
one chatted".

```rust
pub struct DanmakuBinding {
    pub id: String,
    pub session_id: String,                 // LiveSession.id
    pub danmaku_session_id: String,
    pub attempt_id: String,
    pub engine: EngineKind,
    pub ordinal: u32,                       // 0-based, assigned at open, session-wide
    pub video_media_id: String,             // MediaFileKind::Video, owner Attempt
    pub xml_media_id: String,               // MediaFileKind::Danmaku, owner DanmakuSession
    pub state: DanmakuBindingState,
    pub anchor_quality: AnchorQuality,
    pub anchor_unix_ms: i64,                // root recording_start_time_ms
    pub opened_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    pub temp_path: Option<String>,          // present until sealed/failed
    pub first_event_seq: Option<u64>,
    pub last_event_seq: Option<u64>,
    pub stats: DanmakuBindingStats,
    pub error: Option<String>,
}

pub enum DanmakuBindingState { Open, Draining, Sealing, Sealed, Failed }
```

`MediaFile` keeps its existing identity and path/state semantics; only two
things change:

* `MediaFileOwner::DanmakuCapture(String)` is replaced by
  `MediaFileOwner::DanmakuSession(String)`. XML rows have
  `kind = MediaFileKind::Danmaku`, `owner = DanmakuSession(danmaku_session_id)`
  and `session_id = LiveSession.id`.
* XML `MediaFile.path` (when it will be published) is the final same-base path.
  The active temp path lives on the binding and is updated to `None` only after
  a successful rename. XML media goes `Opening → Writing → Finalizing → Closed`
  exactly like video (or `Failed`); sealing is what closes it.

`LiveSession` replaces `danmaku_captures: Vec<String>` with
`danmaku_session: Option<String>`. XML media ids, like video media ids, are
also listed in `session.media_files`; UI/history code must filter on
`MediaFileKind`. A session has at most one `DanmakuSession`, but that session
may have many bindings (one per attempt/segment).

### 2.2 XML media and binding relationship

For a final video path `P`, the expected XML path is:

```text
xml_path(P) = P.with_extension("xml")
foo_part001.mp4  -> foo_part001.xml
foo.tar.flv      -> foo.tar.xml
foo (no ext)     -> foo.xml
```

The same-base rule is an invariant, not a naming convention:
`binding.xml_media.path == xml_path(video_media.path)` and both media belong
to the binding's session. A binding is created only after the video MediaFile
row exists for that segment. The coordinator creates the XML MediaFile row in
`Opening` and persists the binding in the same store transaction **before**
the actor creates the temp file.

### 2.3 Store validation additions

`RecordingStore::validate` must additionally reject:

* a `LiveSession` with more than one `DanmakuSession`, or a
  `DanmakuSession.session_id` that does not resolve to that live session/room;
* duplicate binding ids, duplicate ordinals in a session, or two bindings for
  the same video media (the reverse is mandatory: every Danmaku-kind XML media
  must be referenced by exactly one binding);
* a binding whose video media is not `Video`/`Attempt`, whose XML media is not
  `Danmaku`/`DanmakuSession`, or whose owners/sessions/attempts disagree;
* a binding whose XML path is not the video's same-base `.xml` path;
* `Sealed` binding with a non-`Closed` video or XML media;
* `Failed` binding whose XML media is `Closed`;
* `Open`/`Draining` binding whose XML media is terminal;
* more than one `Open` binding in a `DanmakuSession` (the target is unique);
* a `DanmakuSession` whose room differs from its `LiveSession`, or any
  `danmaku_session` field pointing at a session other than the one that names
  it back.

These checks replace the `DanmakuCapture` validation in `store.rs`.

### 2.4 When the session starts and which engines participate

* **Start:** when the supervisor creates a `LiveSession` for an internal video
  engine (`Ffmpeg`, `Mesio`, `BililiveFlv`, or the future embedded Bililive
  engine/pipe segmenter). If the effective `danmaku_enabled` is true, the
  supervisor creates one `DanmakuSession` and starts the transport immediately,
  before any video segment opens. Messages that arrive before the first
  `SegmentOpened` are buffered.
* **Stop:** when the `LiveSession` ends (offline, user stop, replacement, crash
  recovery). All video `SegmentClosed` commands are ordered before the final
  actor stop. The transport is stopped; buffered rows are dropped with a
  counter; already sealed videos keep their XML.
* **Not participating:** BililiveRecorder v2 manages its own danmaku. It gets
  no `DanmakuSession` and its XML is never touched. External/custom/blrec
  WebHook XML is likewise outside this design.
* **Fallback:** an engine fallback is a new `RecordingAttempt` with its own
  segments. The `DanmakuSession` and WebSocket continue. If fallback changes to
  an engine that has no internal segment adapter, that is unsupported and must
  be rejected/disabled at session start rather than silently losing XML.
* **Options:** `DanmakuCaptureOptions` is resolved once from
  `Settings.recorder_danmaku*` (and the room's `danmaku_enabled`) and stored on
  the session. Changes made while a live session is running apply to the next
  live session; see risk R11.

### 2.5 Scenario matrix

| Event sequence | DanmakuSession/WebSocket | Binding/XML outcome |
|---|---|---|
| Session starts, first video not open for a while | transport connects normally | rows buffer; on first `Opened`, FIFO drains into the new XML at offset clamped to 0 |
| Attempt fails before any video segment opens | no transport action; buffer remains for the next attempt in the same LiveSession | no binding, no XML; messages stay buffered (until buffer limit/session end) |
| Attempt fails after a segment opened and the video is non-empty | transport continues | binding's close outcome wins: `Accepted` seals the XML and may mark it partial; if the supervisor rejects the video, temp is deleted and binding fails |
| Retry opens a segment | same transport | new binding with `ordinal + 1`; prior XMLs are independent |
| Engine falls back to another internal engine | same transport, new attempt id | new segment binds to the new attempt; old bindings unchanged |
| Split/segment switch during one attempt | same transport | old binding stops receiving at `Close`/next `Open`; new binding opens; messages after the switch go to the new one |
| New segment opens before old `SegmentClosed` arrives | same transport | old binding goes `Draining` and is sealed when its `Close` arrives; new binding is `Open`; no row can be targeted at two bindings |
| Final short segment | same transport until LiveSession ends | identical to any other segment; a non-empty final video gets a finalized XML even if it has zero rows |
| No video segment ever opens | transport may connect and stop | zero bindings, zero XML files; buffered rows counted as discarded at session end |
| Application crash | nothing survives in-process | temp XMLs are salvaged or deleted by startup recovery (§4.7); final XMLs are always well-formed |
| BililiveRecorder v2 or external engine | no internal DanmakuSession | its XML is external and untouched |

For a video failure after open, the supervisor's `SegmentClosed.outcome` is
authoritative. A non-empty truncated file that the supervisor decides to keep
is `Accepted { partial: true }` and gets its XML. A zero-byte/missing/rejected
video is `Rejected`; its temp XML is deleted and rows written to it are counted
as dropped. They are **not** re-homed to the next segment: their receive times
belong to a timeline that no longer exists. The alternative is listed in R3.

## 3. Concurrency, ordering and timestamps

### 3.1 Components and threading

```text
engine callback / supervisor adapter
        │  typed SegmentOpened / SegmentClosed (seq, ordinal, path, ticks)
        ▼
DanmakuCoordinator (supervisor thread, owns store transactions)
        │  control commands (Open/Close/Stop), after durable binding rows
        ▼
DanmakuActor  ──────  XML temp writers (one per open binding, owned by actor)
   ▲
   │  batched decoded DanmakuEvents (recv tick, transport epoch/seq)
transport thread (one WS at a time; reconnect/backoff only here)
```

* **Transport thread** owns the socket, auth/token fetch, heartbeats and
  reconnection. It must not write XML and must not decide segment placement.
  It emits a batch only after decoding a Bilibili notification packet. A
  connection epoch increments on every successful reconnect; a transport
  sequence increments for each notification in that epoch. Both are kept for
  diagnostics/dedup; neither is the XML's ordering source.
* **DanmakuActor** is one thread per `DanmakuSession`, alive from session start
  until LiveSession end (even if the transport has already stopped). It owns
  the current target binding, the pre-open buffer, dedup state, sequence
  assignment and the open XML writers. No other thread touches those writers.
  A transport `Stopped` event changes only `DanmakuSession.state`; it does not
  send the actor's LiveSession `Stop`, so later video segments still open and
  close their binding (and receive an empty XML if no messages are buffered).
* **DanmakuCoordinator** runs on the supervisor/event thread. It allocates
  binding/XML media ids and ordinals, performs store transactions, and sends
  control commands only after the rows are durable. It never performs disk I/O
  for XML and never holds a store lock across an XML fsync.
* **Channels:** `control` (bounded, prioritized) and `messages` (bounded,
  blocking-send backpressure). The actor drains all ready control commands
  before taking more message batches. Thus an `Open` that is already queued
  applies before messages the actor has not yet dequeued; messages already
  written to a binding are never moved. To keep backpressure from stopping
  heartbeats, the WebSocket keepalive/read path must not share a thread that
  blocks on the message channel (split keepalive ownership or use a socket
  writer that remains schedulable). This is an explicit transport change.
* **Crash/persistence order:** (1) supervisor creates/updates video media and
  commits the binding + XML media (`Opening`); (2) coordinator sends `Open`;
  (3) actor creates temp file and writes header; (4) rows; (5) close; actor
  seals; (6) coordinator closes XML media/binding and emits the internal
  event. A crash between any two steps is handled by §4.7.

### 3.2 State machine

The actor has exactly one current target or none. Binding states are separate
from "is the target": a `Draining` binding still exists but receives no new
rows; an `Open` binding is the target.

| Actor target | Input | Action | Result |
|---|---|---|---|
| none | message | dedup; assign `event_seq`; append to bounded buffer (drop oldest + count if over limit) | none |
| B | message | dedup; assign `event_seq`; append row to B at `p0 = max(0, recv_tick - B.anchor_tick)` | B |
| none | `Open C` | create C (`Open`, temp XML header); drain buffer FIFO into C; current target = C | C |
| B | `Open C` | B → `Draining` (if it was `Open`); create C; target = C; buffer should be empty | C |
| B (target) | `Close B {accepted}` | target = none; B → `Sealing`; seal or discard as described in §4 | none |
| C (target) | `Close B` (B ≠ C) | B → `Sealing`; seal/fail B; C unaffected | C |
| none | message after close | buffer for the next opening segment | none |
| B (target) | writer error on B | B → `Failed` (its temp is not published); target = none; later messages buffer for the next segment | none |
| C | `Open D` | C → `Draining` (only if `Open`); create D; target = D | D |
| none/C | `Stop` | target → fail/close defensively; all remaining buffer dropped + counted; transport stop | stopped |

Binding transitions:

```text
Open ──(new Open)──────────────────────────────► Draining
  │                                                 │
  ├──(Close, accepted/rejected)─────────────────────┤
  │                                                 ▼
  │                                              Sealing
  │                                             │       │
  │                                  (seal ok)   ▼       ▼  (rejected / writer fail)
  │                                          Sealed    Failed
  └──(writer fail / video rejected)────────────────► Failed
```

`Sealing` is where the closing root, fsync and no-clobber rename happen. The
actor never starts a second writer for a binding and never swaps a target
while a command is half-applied.

Pseudo-code for the core loop (tests use a synchronous driver around this):

```text
loop:
    while let Some(cmd) = control.try_pop(): apply_control(cmd)
    match messages.recv_timeout(tick_interval):
        Some(batch) => for e in batch:
            if !dedup.accept(e, epoch): stats.duplicates += 1; continue
            e.seq = next_seq()
            if let Some(b) = target:
                write_row(b, e, position(e.recv_tick, b.anchor_tick))
            else:
                buffer.push_bounded(e)
        Timeout => actor.tick()   // flush timers only
    actor.tick()
```

`apply_control(Open)` must flush the buffer before any later message batch, and
`apply_control(Close)` must clear/switch the target before the next batch.

### 3.3 Boundary assignment rule

**Assignment (which XML):** the actor's processing order is authoritative.
A message is assigned to the binding that is current when the actor dequeues
it. This is not negotiable by comparing clocks. Consequences:

* A message that arrives on the socket before a segment-open callback but is
  not yet dequeued after the `Open` command goes to the new binding; it lands
  at a positive or zero offset based on its receive tick.
* A message dequeued before an `Open` command goes to the previous binding (or
  the buffer if there was none), even if its receive time is after the new
  segment's real open. Its position relative to the old segment's anchor is
  still the true receive time, possibly beyond the old video's duration.
* Messages are never moved after they are written. If an engine callback is
  late, the error is bounded by supervisor/event latency and is visible as
  late rows, not as loss or duplication.
* Ordering between channels is deterministic per implementation: control has
  priority; transport batches preserve socket order. Tests feed both queues
  explicitly to cover both orders of every boundary race.

**Position (what p[0]/ts means):** use a host monotonic clock, never the
platform send timestamp:

```text
recv_tick  = host monotonic milliseconds stamped by the transport when the
             notification is read from the socket (not when the actor dequeues it)
anchor_tick = host monotonic milliseconds corresponding to the segment's actual
              open (see anchor quality below)
p0_ms      = max(0, recv_tick - anchor_tick)
p[0]       = format!("{}.{:03}", p0_ms / 1000, p0_ms % 1000)   // seconds
ts         = the same p0 formatting for <gift>/<guard>/<sc>/<roomchange>
```

Do **not** clamp the upper bound to the video duration. A row beyond the
duration is harmless (players ignore it) and is more honest than guessing the
close instant. Do not use `p[4]`/server time for placement. `p[4]` (and
`server_ts` on extended rows) is an auxiliary platform timestamp controlled by
the `server_timestamp` flag. Rows are appended in `event_seq` order; because
receive ticks and the FIFO buffer are monotonic, `p0` is non-decreasing within
each XML. This must be asserted in tests and can be checked by recovery.

**Anchors by engine/adapter:**

| Source | `anchor_tick` | Quality |
|---|---|---|
| Embedded Bililive FLV `PartOpened` callback | host tick when the callback observes the file open | `Callback` |
| Future FFmpeg pipe segmenter / native muxer callbacks | host tick at the actual file create/open callback | `Callback` |
| Current FFmpeg single output / mesio / Bililive FLV CLI | prefer the file creation/birth wall time converted through the host clock when it lies between attempt start and first observation; otherwise first non-empty observation tick | `FileCreation` or `Observed` |

The supervisor supplies both the tick and the wall-clock equivalent at open.
`opened_tick` is clamped to be no later than the observation/receipt tick so a
buggy adapter cannot make p0 negative in a way that reorders rows. The root
origin is derived from the open event's wall time
(`opened_unix_ms`); after a system clock jump, p0 keeps using ticks and remains
monotonic. Never compare an engine's wall timestamp directly with a message's
wall timestamp to decide placement; only the host tick pair does that.

**Eager binding row vs. deferred actor open (Off/single-file).** For the
current FFmpeg/mesio single-file output the durable `DanmakuBinding` row (plus
its XML `MediaFile`) is created when the attempt starts, because that is the
row H4 validation and crash recovery rely on. The row's anchor is only
**provisional** then: the actor `SegmentOpen` — and with it the anchor tick /
`recording_start_time_ms` — is deferred until the file is created or first
non-empty bytes are observed (`FileCreation`, else `Observed`). If the attempt
closes first (early stop/quick exit), `close_binding_for_video` opens the
still-unopened binding with the best available anchor before sending
`NoMedia`/`MediaPresent`. Attempt start is therefore **not** an anchor; a file
created T after attempt start yields an XML root at the file-creation instant,
not at `T0`. The §5.1 table's "first non-empty output observed" remains the
normative rule.

**Pre-open/empty cases:**

* Messages in the FIFO before the first open (and during gaps) have
  `recv_tick < anchor_tick` or are processed while no target exists. On the
  next open they are flushed in FIFO order with `p0 = max(0, ...)`; all
  pre-anchor rows become `0.000`. This is the requested "attach to next
  opened segment".
* A message received before open but dequeued after `Open` may have a positive
  p0 if its receive tick is after the anchor; that is still attached to the
  new segment at its true offset.
* After the last segment is closed, further messages remain in the FIFO until
  LiveSession end and are then dropped and counted (`unassigned_dropped`).
  They are outside every paired video timeline. There is no post-roll XML.
* If no video segment ever opens, the FIFO is dropped at session end; no
  temp/final XML is ever created.

### 3.4 Bounded pre-open buffer

* Bounds (configurable, defaults): 8,192 records **and** 8 MiB of encoded row
  payload (text + attribute bytes + fixed overhead).
* Policy on overflow: drop the oldest buffered records until the new record
  fits; increment `buffer_overflow_dropped` and `buffer_overflow_bytes`. The
  newest chat is kept. A single record that alone exceeds the byte bound is
  dropped with the same counter. This policy only applies while no target is
  current; active rows are never dropped by this buffer.
* No age expiry and no disk spill in phase 1. Messages received before first
  video stay until the first open or session end, subject to the bounds.
* The buffer is runtime state only. On restart it is lost (the old LiveSession
  is terminal anyway); counters lose at most the unpersisted checkpoint.
* Transport/message channel backpressure is lossless (blocking send); buffer
  overflow is the only intentional in-process drop path. If the channel is
  full the transport waits, not the actor; heartbeats must remain schedulable
  as described in §3.1.

### 3.5 Deduplication and sequence

There is no server-supplied message id for chat. Dedup therefore has two
layers and must not suppress legitimate repeats within one live connection.

* **Within one connection epoch:** every notification is accepted in socket
  order. Only stable business-id duplicates are suppressed (for example a
  SuperChat carrying the same `id`, a gift with the same transaction id); the
  parser never records both `SUPER_CHAT_MESSAGE` and
  `SUPER_CHAT_MESSAGE_JPN`, nor both a gift and its combo aggregate.
* **Across reconnect:** before the epoch changes, snapshot a bounded
  `replay_guard` of fingerprints from the old epoch (last 120 s, at most 16,384
  entries). After reconnect, suppress a new-epoch event only if
  (a) its stable id was seen before, or (b) its fingerprint matches a
  pre-disconnect record and its server timestamp does not advance beyond that
  record's server timestamp. Suppression is per matching occurrence, up to the
  multiplicity seen before the disconnect. Chat fingerprint =
  `(uid, sent_at_ms, text, color, mode)`; gift/guard/SC fall back to
  `(kind, uid, server_ts, business fields)` when no id exists. Never dedup a
  chat event across different server timestamps, and never dedup by uid alone.
* Detected duplicates are counted by kind (`duplicates_suppressed`) and never
  get an `event_seq` or a row.
* **Sequence:** every accepted event gets one session-wide `event_seq` before
  routing, surviving transport reconnects. Each row is written once, so
  binding `[first_event_seq, last_event_seq]` ranges are disjoint across
  bindings for non-buffered rows; buffered rows are still emitted in seq order.
  Sequence is internal (not added to the standard `<d p=...>` fields, to keep
  DanmakuFactory compatibility); it is sufficient to audit loss/dup counts.

### 3.6 Session statistics

`DanmakuSessionStats` (persisted, checkpointed at least every 10 s / 1,000
events and at every binding/session transition) includes at least:

```text
received, accepted, duplicates_suppressed, malformed, unsupported,
filtered_disabled_kind, by_kind { chat, gift, super_chat, guard, room_change },
written_total, bytes_written,
dropped_buffer_overflow, dropped_unassigned_at_end,
dropped_with_rejected_video, dropped_writer_failed,
buffer_peak, connections, reconnects,
unique_uids { chat, gift, super_chat, guard },  // distinct senders, uid != 0
uid_stats_truncated, stats_checkpoint_at
```

Unique-UID sets are bounded per session (e.g. 100,000 uids per kind); hitting
the cap sets `uid_stats_truncated` instead of growing without bound. UIDs are
counted only from accepted, non-duplicate events. Counters are checkpointed,
not per-row; after a crash they may be conservative, and recovery may recount
rows from a salvaged XML. `DanmakuBindingStats` holds per-kind row counts,
rows sourced from the pre-open buffer and rows discarded with a failed video.
Accounting invariant:

```text
received = malformed + unsupported + filtered_disabled_kind + duplicates
           + accepted
accepted = written + buffered + dropped_buffer_overflow
           + dropped_unassigned_at_end + dropped_with_rejected_video
           + dropped_writer_failed
```

`written`/`written_total` counts rows in **sealed** XMLs only (similarly
`bytes_written`). A row appended to a temp that later fails is counted in the
corresponding `dropped_*` bucket, not in `written`, so the equation never
double-counts. While a session is still running, accepted events are either
written, buffered, or dropped; at session end `buffered` is zero.

`danmaku_captures` standalone statistics are removed.

## 4. XML writer and file lifecycle

### 4.1 Naming, reservation and temp files

* Final XML path: `video_final_path.with_extension("xml")`. The **video path
  planner** must reserve both the video and XML final paths as free before a
  segment opens. Extend the existing unique-path helpers
  (`fsutil::unique_path`, `mesio::unique_final_output_path`,
  `bililive_flv::unique_output_path`) or the new segment planner so a candidate
  is skipped if either `candidate` or `candidate.with_extension("xml")` exists.
  This is necessary to obey the same-base rule without ever overwriting an XML.
* Temp path: `<final_dir>/.loom-danmaku/<binding_id>.xml.tmp`. The temp
  directory is on the same volume/directory tree as the final file, so the
  final rename is atomic. Temp files never end in `.xml`.
* Because the final path is fixed at open, engines that currently rename parts
  at the end (Bililive FLV `_PARTnnn` → final) must have a **deterministic
  mapping from part index to final path known at `PartOpened`**. Extend the
  part naming plan to choose final names before writing (for example part 0 =
  base, part n = the same collision-suffixed name the current
  `finalize_parts` would choose) and persist it. If an engine cannot provide
  the final path at open, its adapter cannot participate in live binding; see
  R7.
* Collision on the final XML at seal is a failure, never an overwrite. Keep
  the temp file (state `Failed`, reason `XmlExists`) for diagnosis and surface
  it in the UI; the final video still exists and its automation event is not
  blocked by XML.

### 4.2 Creation and header

The actor creates the temp file (create-new, never truncate) at `Open`, after
the coordinator has persisted the video/binding/XML-media rows and the video
is known to be open. The header is written and flushed immediately, so a
crash before any row still leaves a salvageable/truncatable document. The
writer does **not** create anything at transport start; the current
`Recorder::start` behavior (reserve the file before connecting) must be
removed.

Example (extension attributes and elements are additions to the current
`<d>`-only format; flags are described in §6.3):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<i recording_start_time_ms="1767000004321" room_id="5440"
   session_id="<LiveSession-id>" segment_id="<binding-id>"
   loom_version="1" gift="1" super_chat="1" guard="1"
   room_change="1" server_timestamp="1">
  <d p="0.000,1,25,16777215,1767000001200,0,12345,0" user="alice" ts_src="server">hello</d>
  <gift ts="1.234" uid="12345" user="alice" giftname="辣条" giftcount="1"
        server_ts="1767000005000" ts_src="server"/>
  <guard ts="2.000" uid="12345" user="alice" level="3" count="1"
         server_ts="1767000006000" ts_src="server"/>
  <sc ts="3.500" uid="12345" user="alice" price="30" time="60"
      server_ts="1767000007000" ts_src="server">super chat text</sc>
  <roomchange ts="4.000" title="new title" area="虚拟主播" parent_area="娱乐"/>
</i>
```

`recording_start_time_ms` is the segment's open anchor, not the session origin
and not the first-row time. `p[0]`/`ts` are generated from integer milliseconds
as shown in §3.3 so there is no float rounding drift. Text/attribute escaping
and XML 1.0 character filtering reuse the current `xml.rs` rules. The closing
root is written only by `seal`; `Drop` must not publish a file.

### 4.3 Flush, fsync, seal and failure

Proposed writer operations (timing is supplied by the actor/test tick, not an
internal `Instant`):

```rust
create_temp(temp_path, header) -> SegmentXmlWriter   // create_new, writes header
write_row(&mut self, row: &XmlRow)                    // precomputed ts/p
flush(&mut self)                                      // buffered writer -> OS
sync_data(&mut self)                                  // periodic durability
seal(self, final_path) -> Result<FileSize>            // "</i>\n", flush, sync_all,
                                                      // close, no-clobber rename
abort(self)                                           // close + remove temp
```

* Flush cadence: flush to the OS at least every 1 second of actor tick and
  after 64 rows (current constants), and before acknowledging a seal. No row is
  held only in an unbounded user-space buffer.
* Durability: call `sync_data` on a timer (suggest every 10 s while writing) and
  `sync_all` at seal before rename. This bounds power-loss exposure; process
  crash loses at most what was not yet flushed, never a published final XML's
  closing root. Tune the sync interval only with lead approval (R13).
* Seal order: write `</i>\n` → flush → `sync_all` → close file → rename
  temp→final using a no-replace operation; sync the parent directory where the
  platform supports it. Do not delete the temp until the rename succeeds.
* `Finalizing` XML media: on `Close { accepted }`, the coordinator calls
  `begin_finalizing()`; on successful seal it calls `close(size_bytes, None)`
  (the header guarantees a nonzero file even for zero rows). On seal failure it
  calls `fail`. On a rejected video it marks the XML media failed and deletes
  the temp; no final XML path exists.
* Writer failure matrix:

  | Failure | Binding/XML result | Files |
  |---|---|---|
  | temp create/header write | `Failed`, XML media `Failed`; target switches to none | no final XML; remove partial temp if possible |
  | row write/flush fails | binding `Failed`; target none so later rows buffer for the next segment; XML writer closed | final never created; try to close root and retain a diagnostic **non-`.xml`** file `<final>.xml.failed`; otherwise retain the temp for diagnosis (recovery does not publish a `Failed` binding) |
  | periodic `sync_data` fails | treat as writer failure for this binding (same as above) | same |
  | seal flush/`sync_all` fails | `Failed`; final not published | temp retained, recovery may salvage/truncate |
  | rename fails / final already exists | `Failed`; never overwrite | temp retained at `.loom-danmaku/<binding>.xml.tmp` |
  | video `Rejected`/empty after rows were written | binding `Failed`, rows counted as dropped | temp deleted; no final |

  A writer failure does not necessarily end the WebSocket session; later
  segments may create new XMLs. If the error is systemic (disk full,
  permission), each later binding fails individually and the UI shows the
  error.
* An accepted segment with no messages still gets a valid, closed XML
  containing only the header and root. This is a deliberate pairing rule:
  presence of the XML means "danmaku was captured for this accepted video
  segment"; absence means the video was not accepted or the binding failed.

### 4.4 Incomplete/failed segments

* A video that the supervisor accepts as non-empty but partial (engine crash
  after some bytes) is still a video `MediaFile` with `Closed` state (plus
  partial information); its XML is sealed normally and its binding is
  `Sealed`. Do not invent a special XML format for this case.
* A video that is empty/missing/rejected has no final XML. There is no
  "orphan" XML for a segment that never produced a usable video. The failed
  binding and XML media rows remain as audit records (`state = Failed`,
  reason), and rows written to the temp are counted in
  `dropped_with_rejected_video`.
* An XML-only failure for a valid video is represented by a `Failed` binding
  and XML media row, plus the best-effort `.xml.failed` diagnostic (not an
  `.xml` file). Consumers must not treat it as a usable sidecar.

### 4.5 No-orphan rule (normative)

A file with extension `.xml` is created by Loom only when all are true:
1. a video `MediaFile` for a segment already exists and is non-terminal;
2. the supervisor later accepts that segment's video as existing and
   non-empty;
3. the XML document has a closing root and has been flushed/fsynced.

Temp files are not `.xml`, live only under `.loom-danmaku`, and are either
renamed, deleted, or handled by recovery. A LiveSession that never opens a
video produces no XML.

Because a segment that fails after open must not leave a file, the temp is
created at open but the final rename waits for `SegmentClosed{accepted}`.

### 4.6 File naming and final naming of split parts

For an accepted video at final path `V`, the XML is `V.with_extension("xml")`.
For a split part that is still named `stream_PART001.flv` at `PartOpened`, the
adapter must have already assigned its accepted final path (for example
`stream (2).flv`) and registered a video `MediaFile` with that path; the XML
temp/root therefore targets `stream (2).xml`. Existing deferred renaming
(`bililive_flv::finalize_parts`) and deferred extra-media registration
(`recording_register_extra_parts`) must be replaced by a plan that creates
the video media row at part open. The same requirement applies to any future
FFmpeg pipe segmenter.

### 4.7 Crash recovery

Extend `RecordingStore::recover_after_restart_with` (and the startup sequence)
with a danmaku-binding pass. It runs after the engine's leftover-part renaming
(so video final paths are known) and before new work starts:

1. Every non-terminal `DanmakuSession` becomes `Stopped(Interrupted)`.
2. For each binding in `Open`/`Draining`/`Sealing`:
   * If the video `MediaFile` ended `Closed` with a positive size and the temp
     exists: salvage the temp XML by keeping all complete top-level rows/header
     up to the last complete element (drop a torn last line), append `</i>\n`,
     flush, `sync_all`, and no-clobber rename to the final path. If the final
     already exists, adopt it only if it is a readable, closed XML for this
     binding; otherwise mark the binding failed and never overwrite.
     Set binding `Sealed`, XML media `Closed` with the observed size; count
     `bindings_recovered`/`xml_salvaged` in `RecoveryReport`.
   * If the video is missing/empty/failed: delete the temp, mark the binding
     and XML media `Failed` (`VideoMissing`/`Interrupted`), and count it.
   * If the temp is missing but the final exists and is a closed XML: adopt it
     (crash after rename, before store save).
3. `Open` temp files with no binding record are deleted
   (`temp_orphans_removed`). Recovery never publishes a final XML for a temp
   without a matching, non-empty video.
4. Reconcile XML media sizes and binding row counters from the salvaged file
   where possible; UID/dedup statistics cannot be reconstructed exactly and
   remain checkpointed values (mark as recovered/approximate in the UI).
5. The pass is idempotent: a second run reports no changes.

The engine's own leftover-part recovery (Bililive FLV `_PARTnnn`) must run
before step 2 so the stored video path can be resolved. If the crash happened
before the binding/store was saved, step 3 removes the temp and there is no
final XML; that is the only permitted loss window and matches the persistence
order in §3.1.

## 5. Internal event contract and integration

### 5.1 Segment events (supervisor → coordinator)

These are internal typed events, not `WebhookEvent`s. The supervisor (one
event loop per engine manager) assigns `seq` under a lock so the order is
total per `LiveSession`; one dispatcher delivers them in that order to the
coordinator. Proposed payloads:

```rust
pub struct SegmentOpened {
    pub session_id: String,
    pub attempt_id: String,
    pub seq: u64,
    pub ordinal: u32,
    pub engine: EngineKind,
    pub video_media_id: String,
    pub final_video_path: PathBuf,   // reserved, same-base XML target
    pub opened_tick_ms: u64,         // HostClock, actual open or best observation
    pub opened_unix_ms: i64,         // wall at that open
    pub anchor_quality: AnchorQuality,
}

pub struct SegmentClosed {
    pub session_id: String,
    pub seq: u64,
    pub ordinal: u32,
    pub video_media_id: String,
    pub final_video_path: PathBuf,
    pub size_bytes: u64,
    pub duration_seconds: Option<f64>,
    pub outcome: SegmentOutcome,     // Accepted { partial } | Rejected { reason }
    pub closed_tick_ms: u64,
    pub closed_unix_ms: i64,
}
```

Contract guarantees the adapters must satisfy:

* `SegmentOpened` is emitted only after the video file exists/has been opened
  (or an engine callback has confirmed it), and the video `MediaFile` row
  exists. It carries a final path that will not change. No `Opened` means no
  binding and no XML.
* Every `Opened` gets exactly one `Closed` with a larger `seq`, in the same
  LiveSession, even if the attempt dies; the supervisor synthesizes it from
  the engine result/filesystem when the engine cannot report one.
* `Ordinal` is assigned at open and persists; it is unique per LiveSession.
  Overlap is allowed: `Opened(n+1)` may precede `Closed(n)` (embedded parts can
  do this); the actor handles it with `Draining`.
* Close `outcome` is authoritative for the video MediaFile. `Accepted` only
  when the video row will be `Closed` (possibly partial with a positive size);
  `Rejected` means empty/missing/failed and no final XML.
* Callbacks from embedded/native engines are enqueued, never processed on the
  callback thread. The phase-0 findings (concurrent callbacks, synchronous
  `starting`, late callbacks) require one serialization queue before host
  `seq` assignment.

Adapter mapping:

| Source | Opened | Anchor | Closed |
|---|---|---|---|
| FFmpeg native single output (today) | first non-empty output observed, after the video media row exists | file creation time converted to tick, else observed tick | when process is reaped and video media is accepted/rejected |
| Future FFmpeg pipe segmenter / native muxer | segmenter callback at actual file create/open | callback tick | segmenter close callback / process exit |
| mesio CLI native splits | file watcher sees a new output part; video media created then | creation/observed (until a split hook exists) | stable close/process exit |
| Embedded Bililive FLV (`PartOpened`/`PartClosed`, phase 0) | mapped final path at `PartOpened` (after file stream created) | callback tick | `PartClosed` with path/size/duration; synthesize on error/end if missing |
| BililiveRecorder v2 / external WebHook | none; no internal binding | — | — |
| Fallback to FFmpeg | new attempt; normal adapter events | normal | normal |

The Bililive FLV empty trailing metadata part is a SegmentOpened/Closed pair
with a non-zero metadata-only file. The recommended rule is to accept it as a
normal segment (XML with zero rows) so no rejection/re-attachment machinery is
needed; see R4.

The current internal FFmpeg `recording.started`/`recording.output.closed`
synthetic WebHooks are replaced for this purpose by the typed events above.
Any other code that needs a video `FileClosed` gets it from the supervisor's
own lifecycle, not from the danmaku binding.

### 5.2 Coordinator and actor sequence

1. On LiveSession creation, create `DanmakuSession` (if enabled), resolve
   options, start the actor and transport.
2. On `SegmentOpened`: supervisor creates/updates video media; coordinator
   allocates binding + XML media, assigns ordinal, commits rows; sends
   `Open(binding_spec)` to the actor.
3. Actor creates the temp and routes rows. There is no ack needed for the
   header beyond reporting creation failure.
4. On `SegmentClosed`: supervisor closes the video media; coordinator sends
   `Close(binding_id, accepted)`; it marks XML media `Finalizing`; actor
   seals/fails and acks; coordinator updates binding/XML media and emits the
   internal danmaku event on success/failure. Control commands are delivered
   even if the actor has a backlog, so a close does not wait for rows.
5. On LiveSession end: after all segment closures, supervisor sends `Stop`;
   actor drops the buffer and exits; coordinator marks the session ended.
6. The same WebSocket connection is never stopped, reconnected or restarted
   by steps 2–5. Only the transport thread changes its connection state.

### 5.3 `FileClosed`, `DanmakuFileClosed`, and external WebHooks

Recommended boundary:

* `FileClosed` (the existing `WebhookEvent`/`LoomEvent::Recording` path) remains
  **video-only**. It does not wait for XML completion and never implies that
  an XML exists or is complete.
* After a successful seal (or a terminal XML failure), the coordinator emits a
  new internal typed event, e.g.:

```rust
pub enum LoomEvent {
    Recording(RecordingEvent),
    Danmaku(DanmakuFileClosed),
}
pub struct DanmakuFileClosed {
    pub session_id: String,
    pub binding_id: String,
    pub attempt_id: String,
    pub video_media_id: String,
    pub xml_media_id: String,
    pub video_path: String,
    pub xml_path: String,
    pub state: DanmakuBindingState, // Sealed or Failed
    pub rows: u64,
    pub dropped: u64,
    pub occurred_at: DateTime<Utc>,
}
```

  This event is not a WebHook payload, not persisted in the external event
  ledger, and does not run rules by itself. When upload/automation resumes, a
  rule that needs the pair must trigger on this event (or check
  `DanmakuBinding.state == Sealed`), not on `FileClosed` alone. Since
  automation is paused, this rule-contract change can be made before re-enabling
  it.
* Alternative considered: make internal `FileClosed` wait for the XML seal.
  This gives a simple "FileClosed means pair complete" but couples video
  automation to disk fsync and can block on a stuck disk. It is not recommended
  (R6).
* **External WebHooks** (BililiveRecorder v2, blrec, custom): their
  `FileClosed`/`FileOpening` XML is produced and named by the external program.
  Loom does not create a `DanmakuBinding`, does not delay their events, and
never parses/rewrites/renames their XML. The new `DanmakuFileClosed` event applies
  only to internals.
* The current `EventSource::FfmpegInternal` path through
  `ingest_webhook("/webhook/internal-ffmpeg")` can remain for unrelated
  integration tests/legacy automation, but segment binding must not depend on
  it. A later cleanup can emit internal video events directly.

### 5.4 UI

* Remove manual "录制弹幕/停止弹幕" actions on room cards. The room card shows a
  passive badge driven by `DanmakuSession.state` (连接中/接收中/重连中/已停止)
  when the room's live session has capture; this is the same transport health
  the session already stores.
* Replace the "独立弹幕捕获" section in `pages/live.rs::attempts_tab` with a
  binding view under each session/attempt: for each video segment, show video
  name → XML name, XML state (写入中/已封存/失败/缺失), row count, and
  per-kind counts. Do not expose `.loom-danmaku` temp files as deliverables.
* Show one session-level summary: state, reconnect count, total rows by kind,
  distinct senders per kind, duplicates suppressed, buffered/unassigned drops,
  and last error. Failed bindings show the reason (video rejected vs XML
  writer failure vs collision).
* History/library listing must filter `MediaFileKind::Video` for video rows
  and treat `Danmaku` rows as sidecars; the existing "find subtitle" action can
  prefer the bound XML for a video if it is `Sealed`.
* No UI should claim the XML contains all danmaku when the root flags show a
  type was disabled, or when `DanmakuSession.state` ended in
  `TransportExhausted`/`AuthFailed`; the XML may be valid but empty.

## 6. Danmaku crate and provider changes

### 6.1 Crate API split

Replace the single continuous-file `Recorder` contract with two layers:

1. **Transport/parser** (`DanmakuClient`/`Transport`): room, endpoints, retry
   and timeouts, auth/token fetch, heartbeats, decode limits, reconnect and
   stop. Emits `TransportEvent` (Connecting/Connected/Disconnected/Stopped with
   attempt/epoch) and batches of normalized `DanmakuEvent`s with receive
   stamps. It never owns a path or a file.
2. **Segment XML writer** (`SegmentXmlWriter`): the lifecycle API from §4.3
   plus a recovery/salvage helper. It takes precomputed row positions; it has
   no `Instant` and no wall-clock calls, so boundary/timestamp behavior is
   testable with a fake clock.

Pure modules to keep: `protocol`, `ws`, `backoff`, `md5`, `token` and the
escaping/filtering code currently in `xml.rs`. Remove or stop exporting
`Recorder`, `RecorderConfig`, `OutputTarget`, `RecorderEvent`, `RecorderOutcome`,
`StopReason` in their current file-oriented form; `DisconnectReason` can be
reused as transport state. `Recorder::start*`'s create-file-before-connect
behavior must not survive in any new path.

### 6.2 Normalized events and XML mapping

One `DanmakuEvent` enum:

```rust
pub enum DanmakuEventKind {
    Chat { text, uid, username, color, mode, font_size, sent_at_ms },
    Gift { uid, username, gift_name, count, price, coin_type, total_coin, id },
    GuardBuy { uid, username, guard_level, count, gift_name, price, id },
    SuperChat { uid, username, text, price, duration_seconds, id },
    RoomChange { title, area, parent_area },
}
pub struct DanmakuEvent {
    pub kind: DanmakuEventKind,
    pub recv_tick_ms: u64,
    pub recv_unix_ms: i64,
    pub server_ts_ms: Option<i64>,
    pub transport_epoch: u32,
    pub transport_seq: u64,
}
```

`uid`/`username` are common where the platform provides them. Raw JSON is
retained only when the option is on, as a bounded `raw` attribute; it is not
needed for any of the five types. Commands to parse:

| Type | Command(s) | Required normalized fields | XML element |
|---|---|---|---|
| Chat | `DANMU_MSG` (with any `:suffix`) | text, uid, name, color, mode, font size, server time | `<d p="...">text</d>` (existing p layout, plus optional `ts_src`) |
| Gift | `SEND_GIFT` | uid, uname, giftName, num, price/coin type/total coin if present, transaction/batch id, timestamp if present | `<gift ts uid user giftname giftcount [price cointype server_ts ts_src] />` |
| Guard | `GUARD_BUY` | uid, username, guard_level (1 总督 / 2 提督 / 3 舰长), num months, price, gift name, id/start time if present | `<guard ts uid user level count [server_ts ts_src] />` |
| SuperChat | `SUPER_CHAT_MESSAGE` only (ignore `_JPN`) | id, uid, uname, message, price, display time, start time if present | `<sc ts uid user price time [server_ts ts_src]>text</sc>` |
| Room/title | `ROOM_CHANGE`; initial `PREPARED` as first room snapshot only | title, area_name, parent_area_name | `<roomchange ts title area parent_area />` |

Rules:

* Filter disabled kinds **before** reporting/XML and count them as
  `filtered_disabled_kind`; they are not "dropped due to failure".
* Do not parse aggregate/duplicate commands (`COMBO_SEND`, `_JPN`) into rows.
  `SEND_GIFT_V2` (protobuf `data.pb`) and any future command are a follow-up
  once its decoder is available; count as unsupported now.
* Validate/clamp numeric fields as the current `DanmakuMessage` parser does.
  Guard level outside 1..=3 and implausible epoch timestamps are rejected or
  left absent, never written as nonsense. Server seconds are converted to ms
  only after range validation.
* `recv_tick_ms` is stamped by the transport when the notification is read.
  `recv_unix_ms` is sampled at the same time (for p[4] fallback/audit).
  Server timestamps never influence p0/ts.
* The existing `DanmakuMessage` becomes the chat variant (or a thin wrapper);
  its `received_at_ms` becomes the host wall receive stamp and a monotonic tick
  is added. Current filtering/escaping tests move to the writer tests.

### 6.3 Options, XML flags and server timestamps

`DanmakuCaptureOptions` mapping from current settings:

| Option | Current source | Default |
|---|---|---|
| master enabled | `Settings.recorder_danmaku` / room `danmaku_enabled` | false |
| `gift` | `recorder_danmaku_gift` | false |
| `super_chat` | `recorder_danmaku_superchat` | true |
| `guard` | `recorder_danmaku_guard` | true |
| `room_changes` | new `recorder_danmaku_room_change` | true |
| `server_timestamp` | new `recorder_danmaku_server_timestamp` | true |
| `raw` | `recorder_danmaku_raw` | false |

Add the two missing switches to the settings UI (the existing gift/SC/guard/raw
switches remain, with the labels made explicit that they apply to the internal
danmaku capture). Add them to settings defaults/validation/save/load paths.
Per-room overrides remain limited to `danmaku_enabled` in phase 1; if the lead
wants per-room type flags, add them to `RoomOverrides`/`EffectiveConfig` as a
separate small change (R12).

XML flags are written in the root as `gift`, `super_chat`, `guard`,
`room_change`, `server_timestamp`, `raw` with `1`/`0`, so a consumer can tell
"no gift occurred" from "gift capture was disabled". Every row carries
`ts_src="server"` when its server timestamp was available and the flag is on,
otherwise `ts_src="host"`. For `<d>`, `p[4]` remains the server timestamp when
`ts_src=server`, otherwise local receive Unix ms. For extended rows, `ts` is
always host-relative elapsed; `server_ts` is omitted unless
`server_timestamp=1` and a plausible platform timestamp exists. This keeps
alignment stable even when server clocks drift.

`p[0]`/`ts` is the only value DanmakuFactory/BililiveRecorder-style consumers
use for placement. The extra attributes/elements must be verified against
DanmakuFactory; if a strict consumer rejects `<roomchange>` or extra `<d>`
attributes, fall back to emitting them only in a separate sidecar/comment
(R9). The standard `<d>` `p` layout itself is unchanged.

### 6.4 Dedup, sequence and stats

Implementation points:

* Put dedup and sequence assignment in the core `DanmakuActor` (or a small pure
  module it owns), not in the transport; transport retries must not reset them.
  The transport may discard exact duplicate business ids it knows, but the
  actor is the final gate.
* Keep per-session bounded dedup state and UID sets as described in §3.5/§3.6;
  persist counters only. Dedup state is not restored after a process restart
  (old LiveSession is terminal).
* `DanmakuSessionStats`/`DanmakuBindingStats` serialization replaces the
  current `DanmakuCapture.reconnect_count/last_error/media_files` usage. The
  UI and snapshot tests must use these fields.

### 6.5 Account lease and auth

Current reality: the crate fetches an anonymous token from public
`nav`/`getDanmuInfo` (WBI) on each connection, or accepts a pre-supplied
`DanmakuIdentity::{anonymous, authenticated}`. It does not read cookies and
does not implement logged-in token acquisition. The core only has biliup
account metadata (`models::Account`, `AccountProvider`); there is no public
credential/lease API yet.

Target:

```rust
pub enum DanmakuAuthRef {
    Anonymous,
    AccountLease { account_id: String, provider: AccountProvider, credential_version: u64 },
}
// No token/cookie is ever persisted in recording/store.json or snapshots.
```

* A lease is acquired by the core account provider **per transport connection
  attempt**, not per segment and not for the entire session. The provider
  resolves the account's cookie/credential, obtains a room token (WBI-signed
  `getDanmuInfo`) and returns an in-memory `DanmakuIdentity` plus optional
  host list. The token is held only by the transport, removed from `Debug`
  output, and dropped when the attempt ends.
* The DanmakuSession stores only the account lease descriptor. It never stores
  the token. The selected account cannot change while a connection is up. If
  the account is deleted/refreshed while connected, the current connection is
  not torn down; the next reconnect re-acquires the lease. If acquisition
  fails, fall back to the anonymous path for that attempt (public rooms) and
  record `auth_degraded`; do not silently pick another account. If anonymous
  also fails, normal retry/backoff then `TransportExhausted`.
* Release the lease when the LiveSession/DanmakuSession ends. Do not hold it
  while the app is idle between live sessions.
* Anonymous stays the default and needs no lease. Account use is opt-in, and
  the account source should be a room-level/global danmaku account field, not
  `Settings.biliup_account` (which is upload-default semantics); see R8.
* Future: the crate can accept a host-supplied `DanmakuIdentity` per attempt
  and use the `getDanmuInfo` `host_list` endpoints. Logged-in acquisition
  requires a new credential source in core (expose a named biliup account's
  cookie to a token fetcher, or implement the fetcher in core). This is not in
  the current API and should not be faked.

### 6.6 Implement now vs later

| Work | When |
|---|---|
| Store v2 entities/migration/invariants/recovery hooks; remove standalone capture code/UI/API | now |
| Core coordinator/actor, bounded buffer, assignment/timestamp/dedup/stats, segment event contract | now |
| Crate transport/parser split; five message types; XML segment writer + full flags; remove old recorder API/tests/README | now |
| FFmpeg single-output adapter using observed/file-creation anchors | now (lower anchor quality) |
| Embedded Bililive FLV `PartOpened`/`PartClosed` adapter, deterministic part→final naming, callback queue | with the embedded engine Rust host (phase 1 of that engine) |
| mesio split/multi-file adapter; FFmpeg pipe/native segmenter adapters | when those engines produce real segment open/close events |
| Logged-in account lease/token fetch, host-list use, post-connect lease refresh | later, behind an explicitly authorized account flow |
| `SEND_GIFT_V2`, protobuf gift decoding, richer raw retention | later/optional; not required for the five types |
| Upload/automation rule changes consuming `DanmakuFileClosed` | when automation execution is re-enabled |

## 7. Test plan

All state-machine and writer tests use an injectable `HostClock` (fake ticks;
no sleeps) and temp directories. Only the explicitly gated live test needs the
network.

### 7.1 Actor/state-machine unit tests

Feed control and message queues explicitly with fake `recv_tick`/anchors:

1. **Pre-open buffer:** messages before any `Open` are buffered FIFO; first
   `Open` flushes them in order with p0 clamped to 0; a later message gets its
   real offset. Assert buffer drained and counters.
2. **Boundary orders:** for each pair of events `(message, open)` and
   `(message, close)`, feed message-before-command and command-before-message
   variants. Verify exactly one XML assignment, no duplication, positive/zero
   offsets as specified, and non-decreasing p0.
3. **Close boundary:** after `Close` of the current target, messages buffer
   (do not append to the sealing XML); the next open receives them. With no
   next open and then `Stop`, they are counted as unassigned drops.
4. **Overlapping segments:** `Open B` while target A makes A `Draining`;
   `Close A` seals A without changing target B; `Close C` for a non-target
   seals/fails C independently. Assert at most one `Open` binding ever.
5. **Retries/fallback:** attempt fails before any open (buffer retained); fails
   after open with `Accepted{partial}` (XML sealed) and with `Rejected` (temp
   gone, no final); next attempt opens a higher ordinal; transport state
   never changes due to attempt events.
6. **Pre-open overflow:** with small bounds, oldest rows drop, newest retained,
   counters/`buffer_peak` correct; active rows are unaffected.
7. **No-video/no-orphan:** many messages + stop with no `Open` produce no
   files and correct `dropped_unassigned_at_end`; open then reject produces no
   final XML.
8. **Writer failure:** inject failure at create/write/flush/sync/rename;
   binding fails, target clears, later messages buffer for the next segment,
   no final XML appears; final-exists path does not overwrite.
9. **Timestamps:** fake receive/anchor ticks; p0 integer-ms formatting; anchor
   clamp; pre-anchor clamp; no use of server time for position; rows beyond
   duration allowed; root origin = anchor wall; p0 non-decreasing; p[4] and
   `ts_src` obey the server flag.
10. **Dedup/sequence:** same-epoch repeated chat text at different server
    timestamps is kept; same fingerprint replayed across reconnect up to the
    recorded multiplicity is suppressed; business-id duplicates are suppressed;
    `event_seq` starts/increments once per accepted non-duplicate; UID sets and
    `duplicates_suppressed` counters match. Chunked/repeated batches from a
    single epoch are idempotent only per the stated rules.
11. **Accounting invariant:** random/seeded operation sequences satisfy the
    §3.6 equation, disjoint binding seq ranges, and XML parseability. Include
    an assertion that no accepted event is written to two bindings.
12. **Recovery hooks:** a binding left `Open`/`Sealing` with fake temp and
    fake video is sealed/failed correctly, including a repeated recovery.

### 7.2 XML writer tests

* Header/root attributes and flags; escaping/illegal XML chars, tabs/newlines/
  CR numeric refs (keep current xml tests).
* All five row types, server-ts on/off, `ts_src`, disabled-kind handling,
  empty XML, integer-ms offset formatting and non-decreasing offsets.
* Create-new/no-overwrite, collision suffix behavior of the path planner for
  both video and XML, temp never ends in `.xml`.
* Idempotent `seal`; `Drop` does not publish; flush cadence constants via fake
  tick.
* Salvage: complete temp → closed final; torn last row → truncated; truncated
  header/no rows → not published; missing video → deleted; existing final →
  adopt/no-overwrite.

### 7.3 Integration with fake engine events and fake video files

Add a fake engine/supervisor that creates real temporary video files and emits
`SegmentOpened`/`SegmentClosed` with deterministic seq/ordinal/paths/ticks. A
fake transport injects parsed `DanmakuEvent`s. Assert end to end:

* binding/XML/video media rows via `RecordingStore` validation;
* XML path equals video base; every final XML parses and has a closing root;
  every closed non-empty video has exactly one XML; no XML for rejected videos;
* when a binding reaches `Sealed`/`Failed`, the coordinator's internal event is
  emitted; video `FileClosed` is independent of XML seal timing;
* fake embedded-engine callback order (open/close/open, close-before-open
  variants, metadata-only final part) and part→final renaming;
* fake FFmpeg adapter with observation-only anchors: records
  `AnchorQuality::Observed`, and positions follow the observed anchor;
* store save failures between the persistence steps leave no final XML and
  recovery is idempotent;
* reopen the store after a simulated crash (kill actor without seal) and run
  recovery: salvage valid complete rows only; no orphan temp remains.

### 7.4 Real live-room E2E criteria

Gated by an environment room id, using the existing crate live-test pattern,
an internal engine (FFmpeg; embedded engine when available), and a room known
to be live. The run may be short but must meet all criteria:

1. At least one LiveSession with two video segments (force a split via embedded
   engine time/size split, or the future FFmpeg segmenter) and one transport
   reconnect or one attempt retry/fallback if test hooks permit. Logs show one
   WebSocket connection session across segment/attempt transitions: no new
   `Connecting` caused by those transitions.
2. For each final non-empty video file, `<video-base>.xml` exists, parses, has
   `</i>`, and has `recording_start_time_ms` equal to the binding's anchor.
   No XML exists without a corresponding accepted non-empty video.
3. Rows are non-decreasing by p0, each row count equals
   `binding.rows_written`, and `written + buffered/dropped` accounting matches
   the persisted session stats (allow checkpoint tolerance only for a forced
   kill test, not normal stop). No `event_seq`/row is duplicated across
   adjacent XMLs.
4. Messages captured while no segment was open (e.g. start the danmaku
   transport before the video stream resolves) appear in the first opened XML
   at 0.000; if no video ever opens, no XML is produced and the drop counters
   explain the messages.
5. If the live room naturally produces gifts/SC/guards/title changes, they
   appear as the specified elements/attributes with the configured flags. If
   not, deterministic mock/parser tests are the evidence; do not claim live
   coverage.
6. A forced video failure before open and after open: no XML for the failed
   video; the next accepted segment still gets XML; the WebSocket connection
   count is unchanged.
7. Kill the process during a segment, restart, open the store: final XMLs are
   well-formed, complete rows are salvaged, no malformed final or orphan temp
   remains, and UI shows interrupted/recovered states. This may be a separate
   short run from the normal E2E.
8. Run DanmakuFactory (when available) on one produced XML and confirm it
   converts without a parse error; record the exact command/output as
   evidence.

Record: logs, store excerpt (bindings + media), XML files, row/seq accounting,
and whether the run used real-time forcing or mock injection. A green
unit/fake-engine suite is required; the live run is evidence, not a substitute.

## 8. Migration and removal

No compatibility with the old standalone capture model is required. The
following are removed/replaced:

### 8.1 Core/store

* `recording/model.rs`: remove `DanmakuCapture`, `DanmakuCaptureState`, the old
  `DanmakuStopReason` (replaced by `DanmakuSessionStopReason`),
  `DanmakuCapture::independent` and all its transition methods; replace
  `MediaFileOwner::DanmakuCapture`.
  Change `LiveSession.danmaku_captures` to `danmaku_session`.
* `recording/store.rs`: bump `SCHEMA_VERSION` to 2; replace required array
  `danmaku_captures` with `danmaku_sessions` and `danmaku_bindings`; rewrite
  validation, recovery, pruning and import/export references. Remove
  `prune_finished_standalone_danmaku`. Provide a one-way v1→v2 store migration
  that retains rooms/sessions/attempts/video media and drops standalone
  capture rows and their Danmaku media (they have no video to bind to). Old
  captured XML files on disk are left untouched. If the lead explicitly wants
  no data migration at all, v1 stores should be rejected/quarantined instead
  (R10).
* `recording/mod.rs` exports, `recording/bililive.rs` callers, and all
  recovery tests adjusted.

### 8.2 Backend/API

Remove the standalone runtime: `DanmakuHandle`, `DanmakuStartGate`, the
`danmaku_handles`/`danmaku_manual_stop` maps and operation lock,
`reap_danmaku`, `start_danmaku_capture`/`start_danmaku_capture_inner`,
`stop_danmaku_capture`, `request_stop_danmaku`, `request_stop_all_danmaku`,
`stop_all_danmaku_and_wait`, `sync_danmaku_captures`,
`recording_reconcile_orphaned_danmaku`, `recording_on_danmaku_event`, and their
startup/shutdown call sites. Replace with the per-session coordinator/actor;
no manual "start danmaku capture" API is exposed. Remove the all-capture stop
at engine stop; the LiveSession/shutdown finalizer handles it.

Keep `Settings.recorder_danmaku*` and `recorder::EffectiveConfig.danmaku_enabled`
but change their meaning/documentation from "independent capture" to "capture
danmaku alongside this room's live video session"; add the new flags in §6.3.
The BililiveRecorder v2 external recorder configuration
(`recorder.rs` optional danmaku fields) is unchanged and independent; v2 keeps
its own XML.

> Historical note (later implementation): the built-in BililiveRecorder v2 CLI
> and `recorder.rs` were removed in later versions; the v2-independent danmaku
> XML described in this design section no longer exists. Danmaku is captured
> only alongside a recording session and produces one same-base XML per
> accepted video segment (see §11–§14 and `README.md`).

### 8.3 Danmaku crate

Remove the continuous-file API/behavior (`Recorder`, `RecorderConfig`,
`OutputTarget`, `RecorderEvent`, `RecorderOutcome`, `StopReason`, the old
`XmlWriter::create_at`/`reserve_capture_file` usage and the "one file for the
whole session" README/doctests). Keep/rework the protocol, WS, backoff, token,
WBI and escaping code. Replace unit tests that assert per-session file
creation with segment-writer tests; update `tests/live_public_room.rs` to the
new transport API (it now needs an explicit segment open/close to produce an
XML) and update the crate README's feature/out-of-scope lists (full types are
now in scope). `bililive_flv`/`mesio` helpers are not removed, but their
deferred part finalization must be adapted for the deterministic final-path
plan (§4.6).

### 8.4 Desktop UI

* `apps/desktop/src/pages/live.rs`: remove `LiveAct::StartDanmaku/StopDanmaku`,
  their dispatch/apply arms, `danmaku_active_rooms`, the per-room
  "录制弹幕/停止弹幕" button and tooltip, and the "独立弹幕捕获" attempts section.
  Replace with the passive session badge and binding view of §5.4.
* `apps/desktop/src/pages/settings.rs`, `forms.rs`: add the room-change and
  server-timestamp switches (and keep gift/SC/guard/raw); adjust labels/hints
  that still say the capture is independent or FFmpeg-only. Update the room
  config sheet's "同时独立录制弹幕（XML）" label/hint to "随录像保存弹幕（XML）";
  mesio/FLV engines become supported once their segment adapters exist, so
  remove the blanket "only FFmpeg" hint and gate on per-engine capability.
* Remove calls/references in desktop tests/screenshots fixtures if any.

### 8.5 Legacy `live.json`

The standalone capture code paths are independent of the legacy `live.json`
store, but the broader refactor removes `live_path`/`LiveStore`/
`AppSnapshot.live` and the legacy `LiveSession`/`RecordedFile` model. This
design assumes that removal and does not add any compatibility bridge for old
`live.json` histories or old capture ids. If `live.json` removal lands
separately, the danmaku change can still land first; the two should not
reintroduce any legacy capture reference.

## 9. Risks and decisions requiring lead confirmation

Each item has a recommendation; R numbers are referenced above.

* **R1 — "One WebSocket connection".** Recommendation: one
  `DanmakuSession`/one active socket at a time, with automatic transport
  reconnects after network failure. Do not reconnect on segment switch/retry/
  fallback; after retry exhaustion, do not open another socket in the same
  LiveSession. Confirm that "one connection" does not forbid transport-level
  reconnects (which is impossible to guarantee on the public Internet).
* **R2 — Assignment rule.** Recommendation: actor processing order +
  receive-tick positions as in §3.3. A strictly timestamp-partitioned
  assignment would require a lookahead/reorder window, delay rows, and still
  be approximate at event latency. Confirm that bounded misordering at
  engine-event latency is acceptable; no loss/dup is guaranteed either way.
* **R3 — Messages in failed segments and post-roll.** Recommendation: discard
  rows belonging to a video the supervisor rejects (count them) and drop
  post-last-close buffer at session end; the alternative is re-homing them to
  the next segment, which breaks the time axis. Confirm.
* **R4 — Empty/metadata-only trailing parts.** Recommendation: accept every
  opened, non-zero-size engine part as a video segment (including Bililive's
  metadata-only ~113 KB tail) and emit a zero-row XML. Suppressing such parts
  requires a `SegmentRejected` path and a decision about re-attaching their
  rows. Confirm.
* **R5 — Buffer policy.** Recommendation: bounded FIFO, drop oldest on
  overflow, no TTL/disk spill; defaults 8,192 rows / 8 MiB. Confirm limits and
  drop direction.
* **R6 — `FileClosed` vs XML.** Recommendation: decouple; `FileClosed` stays
  video-only, add internal `DanmakuFileClosed` for sealed/failed XML, and
  require pair-consuming automation to use that event/state. If the product
  wants "FileClosed means XML is ready", the supervisor must block the event
  on an XML seal ack (with a timeout policy); confirm which semantic to
  expose.
* **R7 — Final paths for deferred-rename engines.** Recommendation: make the
  final video path known at segment open and reserve video+XML together;
  extend the embedded FLV adapter (and future segmenters) accordingly. If an
  engine cannot do this, it cannot have live-bound XML without a fallback
  rename protocol; do not ship a silent mismatch.
* **R8 — Account lease source.** Recommendation: phase 1 anonymous only;
  phase 2 per-room/global danmaku account field with a host credential/token
  provider. `Settings.biliup_account` is upload-scoped. Need a credential API
  from the account provider and a decision on which account a room should use.
* **R9 — XML extension schema.** Recommendation: the elements/attributes in
  §6.2/§6.3 (BililiveRecorder-compatible `<gift>/<sc>/<guard>` plus a new
  `<roomchange>` and explicit flags). Validate with DanmakuFactory; if it
  rejects unknown top-level elements/attributes, put room changes in a
  separate sidecar or comments and keep only root flags. Confirm server
  timestamp default true and attribute names.
* **R10 — v1 store migration.** Recommendation: one-way v1→v2 migration
  retaining video history and dropping standalone capture rows. If no data
  migration is required, reject v1 instead; confirm which is expected for
  existing users.
* **R11 — Mid-session option changes.** Recommendation: freeze capture
  options at LiveSession start; changes apply next session. If users expect a
  toggle to start/stop danmaku mid-session, define whether stopping ends the
  session (and whether re-enabling may create a second socket, conflicting
  with R1).
* **R12 — Per-room flags.** Recommendation: only `danmaku_enabled` is
  per-room in phase 1; gift/SC/guard/room-change/server flags are global and
  snapshotted. Add per-room overrides only if explicitly required.
* **R13 — Durability interval.** Recommendation: flush to the OS every 1 s/64
  rows, `sync_data` every ~10 s, `sync_all` at seal, temp files unflushed
  beyond that are lost on power failure. Confirm the acceptable power-loss
  window; process-crash durability is stronger (OS cache survives).
* **R14 — Transport anchor quality for existing CLI engines.** Current
  FFmpeg/mesio/Bililive FLV CLI provide no open callback; anchor quality is
  `FileCreation` or `Observed`. Confirm accepting this limitation until
  pipe/native split adapters exist, and that no filesystem timestamps will be
  treated as exact.
* **R15 — Raw retention.** Recommendation: keep the existing raw switch,
  attach a bounded raw JSON attribute only when enabled; otherwise cap and
  count it. If not wanted, remove the switch rather than leaving a no-op.

## 10. Lead decisions (2026-12-28)

These decisions resolve R1–R15 for the implementation phase. They are binding
unless superseded by a newer decision recorded here.

* **R1 accepted.** One DanmakuSession with at most one active socket per
  LiveSession. Transport reconnects after network failures are allowed; no
  reconnect on segment switches, retries or engine fallback. After retry
  exhaustion the session does not open another socket.
* **R2 accepted.** Actor processing order plus receive-tick positions, with
  bounded misordering at engine-event latency. No lookahead/reordering. No
  loss or duplication is claimed across a boundary if an engine supplies a
  reordered event; the ticks are the source of truth.
* **R3 accepted.** Rows assigned to a rejected video part are discarded and
  counted. The post-last-close buffer is dropped at session end. Rows are not
  re-homed to a later segment.
* **R4 changed from the recommendation: suppress empty/metadata-only parts.**
  An engine part flagged `hasMedia=false` (or a zero-size part) does not
  become video history and does not get a same-base XML. The file may remain
  on disk for diagnostics, but it is never shown as a recording and never has
  an orphan XML. Rows buffered for that part are discarded with a counter. At
  least one non-empty video part is required for the attempt to succeed. If
  the engine cannot distinguish an empty part, the supervisor uses size/media
  probing and treats an unconfirmable tail conservatively.
* **R5 accepted.** Bounded FIFO, 8,192 rows / 8 MiB by default, drop oldest and
  count dropped rows. No disk spill.
* **R6 accepted with an additional completion barrier.** `FileClosed` stays a
  video-only event. XML sealing is acknowledged through an internal
  `DanmakuFileClosed` (sealed/failed). Automation that needs both must use the
  XML-closed state. In addition, an attempt/session is not finalized as
  complete until every accepted video segment's XML seal has succeeded or
  terminally failed with a visible error; this does not block the earlier
  video `FileClosed` events.
* **R7 accepted.** Final video paths are reserved/known at segment open, and
  video/XML names are reserved together. The embedded FLV adapter, FFmpeg
  segment/mesio segmenters must expose deterministic final paths. The
  supervisor must stop renaming finished parts after the fact; anything that
  cannot provide a final path at open needs an explicit fallback protocol or
  no live-bound XML.
* **R8: anonymous first.** The current danmaku implementation uses anonymous
  access; authenticated token/cookie helpers exist but are not enabled in the
  product until the recording-account credential/lease bridge is wired. The
  upload-only `biliup_account` is not silently reused.
* **R9 accepted.** Keep the BiliLive/DanmakuFactory-compatible row elements
  plus `<roomchange>` and the explicit flags. DanmakuFactory 2.1.2 accepting
  the generated document is the compatibility target; a strict third-party
  consumer may ignore unknown extension elements. Revisit a sidecar only if
  a supported consumer rejects them.
* **R10: no v1 migration.** The product does not carry standalone-capture or
  v1 XML store compatibility. The old standalone danmaku UI/API/writer is
  removed when the session-bound implementation lands; recordings that
  predate the change keep their video media rows.
* **R11 accepted.** Capture options are frozen at LiveSession start; changes
  apply to the next session. Enabling/disabling mid-session does not create a
  second socket in the same session.
* **R12 accepted.** Only `danmaku_enabled` is per-room initially. Content-type
  flags (gift/guard/SC/room changes/server timestamps/raw) are global and
  snapshotted, with defaults chosen for full content capture. Add finer room
  overrides only on explicit demand.
* **R13 accepted.** Flush to the OS every 1 s or 64 rows, `sync_data` roughly
  every 10 s, and `sync_all` at seal. The power-loss window is the documented
  unsynced interval; process-crash recovery uses the temp-file/rename rules.
* **R14 accepted as a limitation.** Existing FFmpeg/mesio/native sources
  without an exact open timestamp use `FileCreation`/`Observed` anchors and
  are recorded as approximate. Filesystem timestamps are never presented as
  exact engine timestamps.
* **R15 accepted.** Retain the raw switch, attach bounded raw JSON only when
  enabled, and otherwise count/cap it. Reintroduce the content-type settings
  removed with the v2 daemon as part of session-bound capture, not as dead
  controls.

Implementation ordering consequence: path-at-open (R7) and per-part
MediaFile/XML binding must land together with or before the native supervisor
switch for segmented recordings. The transitional supervisor that renames
`_PARTnnn` files to a single final path is not sufficient for multi-part XML.

## 11. Implementation status (2026-12-28, branch `feat/danmaku-binding`)

Core session-bound danmaku capture is wired end to end; the legacy
`Recorder`/`DanmakuCapture` domain, desktop UI and most legacy backend helpers
are intentionally **still present** for the follow-up removal commit (manual
start is disabled, auto-start is disabled, no second socket or XML is opened by
the legacy path).

### 11.1 Implemented

* **Runtime (`crates/bililiveloom-core/src/danmaku_binding.rs`).** One
  `DanmakuLiveSession` + one `DanmakuSegmentActor` per recording `LiveSession`
  while the effective `danmaku_enabled` is on. Anonymous only (R8).
  Transport starts at LiveSession creation (before the first segment) and
  stops with the LiveSession; only transport-level reconnects exist (R1).
  Fallback attempts and segment switches reuse the same transport/actor and
  `DanmakuSession`.
* **Single ordered dispatcher.** One dispatcher thread per runtime owns every
  actor mutation. Supervisor `Open`/`Accept`/`SessionEnd`/`Barrier` commands
  are prioritized in send order; transport rows arrive through a bounded
  drop-oldest ingress ring (`DEFAULT_INGRESS_MAX_EVENTS = 8,192`) and are
  forwarded in ≤256-row batches with one barrier per batch. Overflow rows are
  counted in `DanmakuSessionCounters::dropped_transport_overflow_events`
  (persisted/visible). The dispatcher ticks the actor with `host_tick_ms()`
  every 250 ms for flush/`sync_data`, drains terminal records, and checkpoints
  counters/transport status. A `Barrier` snapshots the ingress sequence total
  when it is enqueued and only waits for rows accepted before that snapshot
  (`pop_batch_until`), so a continuous producer cannot make it loop forever.
  Rows dropped when `enqueue_event`/`barrier` fails because the actor stopped
  are counted together with the ring remainder. Terminal records drained from
  the actor are retained in the runtime until their store write succeeds and
  retried on later dispatcher passes (a transient save failure never turns a
  known seal into a generic failure). `DanmakuFileClosed` publish failures are
  surfaced in `state_error` (failed subscriber count). Because control has
  priority, an already queued `Open`/`Accept` is applied before
  not-yet-forwarded rows; those rows then land in the new target/buffer at
  offsets clamped to zero. No row is written twice or moved after writing.
* **Per-segment XML binding.** `RecordingStore` gains additive
  `danmaku_sessions` and `danmaku_bindings` arrays plus
  `LiveSession.danmaku_session`. Binding + same-base XML `MediaFile` rows are
  persisted before the actor creates the temp XML
  (`<final-dir>/.loom-danmaku/<binding-id>.xml.tmp`). The temp is sealed with
  `sync_all` + no-clobber hard-link promotion only after the explicit
  `SegmentMediaProbe::MediaPresent`; empty/metadata-only/rejected parts pass
  `NoMedia` and never get a final XML. Embedded parts are opened as segment
  targets from `PartOpened` (video row + binding + temp XML while the part is
  open, so rows are routed immediately); a part that turns out empty at
  `PartClosed` (`hasMedia=false`/zero size/missing) has its provisional
  row/binding retracted and its assigned rows discarded in the empty-segment
  counter. A closed empty record with no row (never observed open) is a no-op:
  no ephemeral actor target is opened, so the shared pre-open FIFO is never
  drained for an empty part. Closed empty records that repeat every tick are
  therefore handled once. Each terminal record is drained exactly once and
  applied to binding/XML media state plus the new internal
  `LoomEvent::Danmaku(DanmakuFileClosed)` (sealed/failed, rows, dropped,
  error) — distinct from the video-only `FileClosed`.
* **Completion barrier (R6).** An attempt is finalized `Completed` only after
  every accepted video segment's XML binding is terminal (`Sealed` or
  visibly `Failed`), while video `FileClosed` events are still emitted
  earlier. Store validation rejects a `Completed` attempt with a non-terminal
  binding, requires at least one closed `Video` media row, and (when the
  LiveSession has session-bound danmaku) requires a binding for every Closed
  non-empty `Video` owned by the attempt. Phase 2 of the finish path backfills
  a binding for any accepted video row that lacks one, then seals it. An XML
  terminal failure is visible through the binding error, `state_error`, the
  internal event and the retained temp/diagnostic; it never blocks video
  completion.
* **All video sources.** Off single-file FFmpeg/mesio persists its durable
  binding row (H4) at attempt start together with the eager video row, but the
  **actor `SegmentOpen` and the anchor are deferred** until the file is created
  / first non-empty bytes are observed (or `close`/finish activates the
  binding with the best available anchor before accepting); attempt start is
  never used as an anchor, so a file created T after attempt start gets
  `recording_start_time_ms`/row `p[0]` anchored to file creation (or first
  observation when the filesystem has no creation time). A quick
  exit/offline/user stop within the first supervisor tick still gets its XML
  via that close/finish activation, and a zero-byte/never-created file fails
  the binding visibly with no XML. FFmpeg/mesio time segments (per-part media
  rows + same-base XML), embedded single/multi-part (rows and bindings created
  at `PartOpened`), manual cuts, size mode, and embedded→FFmpeg fallback (same
  session, session-wide ordinals) are unchanged. Pause/marker events never
  create segments or XML.
* **Persistence, validation, recovery.** `RecordingStore::validate` rejects
  dangling/duplicate/invalid bindings, duplicate ordinals, two bindings for
  one video, duplicate XML refs, non-same-base XML paths, mismatched
  owners/sessions/attempts, inconsistent terminal states, multiple `Open`
  bindings in a `DanmakuSession`, unlisted bindings, and attempt-owned
  `Danmaku` media without a binding. Session-level invariants: a `Stopped`
  `DanmakuSession` has `ended_at` + `stop_reason`; an `Ended` `LiveSession` that
  has a `danmaku_session` requires that session to be `Stopped` and all its
  bindings terminal (backend paths stop the danmaku runtime before saving the
  Ended session; sessions without danmaku and old stores are unaffected).
  `RecordingStore::recover_after_restart_with`
  skips binding-owned XML media, stops non-terminal `DanmakuSession`s and
  preserves video/legacy behaviour; `recover_danmaku_bindings` (called by
  `RecordingStore::open`) runs the `recover_temp_xml` policy: verified
  interrupted accepted video → salvage/adopt final; missing/empty/unaccepted
  video → fail binding, delete temp, never publish; failed-binding temps get
  one `.failed` diagnostic; orphan `.loom-danmaku/*.xml.tmp` under surviving
  media parents are removed. `prune_finished_sessions` additionally removes
  retained temp files of pruned failed bindings (only regular `*.xml.tmp`
  files directly inside a `.loom-danmaku` directory). The pass is idempotent.
* **Settings.** `Settings` gains global `recorder_danmaku_gift`,
  `recorder_danmaku_superchat`, `recorder_danmaku_guard`,
  `recorder_danmaku_room_change`, `recorder_danmaku_server_timestamp`
  (all default `true`) and `recorder_danmaku_raw` (default `false`), with
  serde defaults so old settings JSON still loads. `recorder_danmaku` remains
  the global enable source inherited by the per-room `danmaku_enabled`
  override (R12); only the enable flag is per-room. Content flags are frozen
  into the `DanmakuSession`/`SessionCaptureOptions` at LiveSession start (R11);
  mid-session settings changes apply to the next session. UI controls remain a
  follow-up.
* **Path reservation (R7).** FFmpeg single-file (`fsutil::unique_video_path`),
  mesio single-file (`unique_final_output_path`), and embedded
  (`unique_output_path` incl. `_PARTnnn.xml`) skip a candidate when the video
  or its same-base XML/part-XML already exists; FFmpeg/mesio time segmentation
  already reserves bases whose `_part*`/`_partNNN` names (now including XML)
  exist.
* **Embedded case-insensitive fix (from the segment review).**
  `embedded_engine::part_paths`, `part_index`, `part_xml_exists`,
  `unique_output_path` and `recover_leftover_parts` match `_PART`/`.flv`/`.FLV`
  case-insensitively; `collect_valid_parts` and the supervisor
  (`observe_parts` open/closed tracking, `recording_reconcile_part` media-row
  dedupe) use a case-folded path key on Windows while storing the on-disk
  spelling (`on_disk_spelling`). Duplicate `PartClosed` records and
  case-variant reports are counted once.

### 11.2 Deviations from the design text (binding decisions)

* **XML `MediaFile` owner is `Attempt(attempt_id)`** (kind `Danmaku`), not
  `MediaFileOwner::DanmakuSession`. The lead's implementation task specified
  "owned by the attempt (kind Danmaku)"; the `DanmakuBinding` record carries
  the `danmaku_session_id`/video/xml linkage and validation enforces it. This
  avoids changing the existing owner enum/legacy `DanmakuCapture` domain until
  the follow-up removal. `LiveSession.danmaku_session: Option<String>` and the
  new `RecordingStore.danmaku_sessions`/`danmaku_bindings` arrays are additive.
* **`SCHEMA_VERSION` stays 1** while the legacy standalone domain is still
  present; new arrays are serde-defaulted, so existing stores load. No v1→v2
  migration (R10) was written; when the follow-up removes legacy
  `danmaku_captures`/`DanmakuCapture`, the schema can be bumped then.
  *(Superseded by §12: schema 2 with tolerant v1 load normalization.)*
* **`LiveSession.danmaku_captures` and legacy validation are kept** until that
  removal; new binding validation is additive.
* **Ingress/control priority (review H2).** The crate's actor queue is
  unbounded; the core bounds the transport→dispatcher handoff with the
  drop-oldest counted ring described above and forwards only bounded batches
  with barriers, so memory cannot grow without bound even when the actor is
  blocked on disk I/O. Control commands do not preempt events already inside
  the actor queue (bounded by the ≤256-row batch), only rows not yet forwarded
  from the ring. This is the explicit overload policy; a full lossless
  bounded-blocking channel with independent heartbeat scheduling was not
  implemented in the crate.
* **Transport stop promptness.** `stop`/`join` are prompt during backoff/socket
  read but can wait for an in-progress TCP connect or token HTTP request
  (bounded by connect/timeout values; OS DNS is not interruptible). Session
  stop may therefore wait up to those bounds.
* **`DanmakuSession.stop_reason`** is set by the LiveSession-end stop
  (`SessionEnded`/`Interrupted`/`Disabled`) unless the transport already
  stopped earlier with `TransportExhausted`/`StartFailed`; the first recorded
  reason wins.
* **Raw retention counters** (`raw_events_stripped` etc.) are not exposed in
  the persisted session summary; with `raw` off the coordinator's
  `raw_events_stripped` is always 0 and oversized parsed raw shows as
  `raw_events_unavailable` (known crate semantics).

#### 11.2.1 Independent-review follow-up (second commit on this branch)

An independent review of the merged binding commit found the following; all
are fixed on `feat/danmaku-binding` in a follow-up commit (not rebased; details
of the review IDs are preserved here for traceability):

* **H1 anchor tick vs wall anchor.** `open_binding_for_video` now derives the
  anchor tick from the anchor wall time: `observation_tick -
  max(0, observation_wall - anchor_wall)`, so `recv_tick - anchor_tick` and the
  XML root's `recording_start_time_ms` describe the same instant. Rows of
  embedded parts observed at `PartClosed` no longer collapse to `0.000`, and
  FFmpeg Off/time rows keep their true offset from file creation/attempt
  start. Tests assert the tick age matches the wall age and the exact `p[0]`
  for a synthetic old anchor, the embedded `PartOpened` anchor, and Off/anchor
  rows.
* **H2 embedded rows only at PartClosed.** `observe_parts` now turns every
  `opened_parts` fact without a closed/scanned observation into an open-only
  observation; `reconcile_recording_parts` creates the video row and opens the
  XML binding/temp at that point (idempotently), so rows are routed to the
  open part immediately. At `PartClosed` a non-empty part is accepted/sealed;
  an empty/metadata-only/missing part has its provisional video row, binding
  and XML media row **retracted** (`retract_empty_video_part`) and its actor
  segment failed with `NoMedia` (rows counted in `dropped_empty_segment_rows`,
  no `DanmakuFileClosed` event). Opened parts still open at `finished` with no
  `PartClosed`/file are retracted instead of left dangling.
* **H3 empty parts replayed every tick.** Removed the ephemeral `has_media =
  false` actor target: a closed empty record without a row (never observed
  open) is a no-op and never drains the shared pre-open FIFO; a part observed
  open has a real target and is retracted exactly once (subsequent replays find
  no row). Tested with an opened empty part followed by buffer preservation
  and a valid next part receiving the preserved buffered row.
* **H4 Off/single-file attempts could complete without XML.** Off/single-file
  attempts persist their binding row at attempt start (primary and fallback),
  Phase 2 of `recording_finish_ffmpeg_attempt` backfills a binding for every
  Closed non-empty video row that lacks one before sealing, and store
  validation rejects a `Completed` attempt in a danmaku-enabled LiveSession
  that has a Closed non-empty Video without a binding. *(Superseded detail: the
  actor open/anchor is no longer taken at attempt start — it is deferred to
  file creation / first non-empty bytes, or close/finish uses the best
  available anchor; see §14.1.)*
* **M1 stop_session leaks on early return.** The final persist step now uses a
  labelled block; the runtime map entry, dispatcher join and bump happen
  unconditionally (missing row or save error included). Tested.
* **M2 terminal records lost on save failure.** Drained records are kept in
  `DanmakuRuntime.unsaved_records` until `apply_records` writes them; later
  dispatcher passes retry. `fail_binding_if_open` does not overwrite a binding
  whose terminal record is pending, so a sealed XML is never rewritten as
  Failed by the "no terminal record" fallback. Tested by forcing the store
  save to fail, repairing it, and asserting the retry seals/publishes once.
* **M3 session-level invariants.** Validate now requires a stopped
  `DanmakuSession` to have `ended_at` + `stop_reason`, and an Ended
  `LiveSession` with a `danmaku_session` to have that session Stopped and all
  its bindings terminal. `recording_record_failed_attempt`,
  `recording_end_open_session` and `recording_finish_ffmpeg_attempt` stop the
  runtime before saving the Ended session. Old stores/LiveSessions without a
  `danmaku_session` are unaffected (tested).
* **M4 pruned sessions' retained temps.** `prune_finished_sessions` removes
  retained `binding.temp_path` files for pruned sessions, only when the path is
  a regular `*.xml.tmp` directly inside a `.loom-danmaku` directory. Tested
  with an outside file and a non-temp file left untouched.
* **L1 unbounded Barrier.** Barrier targets the ingress sequence snapshot taken
  when it is enqueued and only forwards rows below it; rows arriving later stay
  queued. Unit test for bounded `pop_batch_until` under a continuous producer
  and a runtime test with a producer thread and repeated barriers.
* **L2 open/close race.** `close_binding_for_video` now takes the runtime
  `open_lock` (re-reading the binding under it), serializing open/close/retract
  for the runtime so Accept cannot overtake Open.
* **L3 uncounted drops on actor failure.** Rows not delivered because
  `enqueue_event` failed mid-batch (the failed event and the rest of the batch)
  plus the ring remainder, and rows enqueued but unacknowledged when
  `barrier` fails, are added to the dropped counter.
* **L4 ignored publish failures.** `DanmakuFileClosed` publish reports are
  checked; failed subscriber count and messages are surfaced through
  `state_error` (tested with a panicking subscriber; the seal itself still
  succeeds).

Remaining limitations after this follow-up: L2/L3 are verified by construction
and code review (inducing actor death or a deterministic open/close race in a
unit test is not practical here); a persistently failing store write keeps the
drained records pending and makes the subsequent attempt-completion save fail
validation (visible error; retry happens on later dispatcher ticks/restart
recovery) rather than silently losing or mis-marking the seal; the real
embedded-engine test still relies on synthetic tests for danmaku row content
(it now also asserts the binding anchor tick tracks the PartOpened wall age);
and real-network E2E / a dedicated `Backend::cut_recording` E2E remain out of
scope of this offline environment.

### 11.3 Remaining / not done in this branch

* Removal of legacy `Recorder`/`DanmakuCapture` domain/store/backend helper
  functions and the desktop manual danmaku UI — completed in §12 (on this
  branch manual `start_danmaku_capture` returned an explicit unavailable error
  and auto-start was disabled so no second socket/XML could open).
* Desktop binding/session view and the new settings switches in the UI —
  completed in §12 (global enable/content switches, per-room override badge,
  XML media beside the paired video in Attempts).
* Authenticated danmaku account lease/token bridge (R8).
  Reviewer H1 (a credentials-token socket that closes/EOFs/times out or fails
  before any `AUTH_REPLY` not triggering the one-time anonymous degradation) is
  fixed in the crate (commit `f5a35e6`); the account selection/lease bridge
  landed later as Phase 0+1 in §13 and per-room selection as Phase 2a
  and per-attempt re-lease/refresh/revocation as Phase 2b in §13 (real-account
  E2E remains unverified; see `docs/plans/danmaku-account-bridge.md`).
* Real-network E2E against a live Bilibili room and a DanmakuFactory
  conversion run were not executed as part of this binding work; coverage is
  deterministic store/filesystem/fake-transport tests plus a real local
  embedded-engine recording producing `<base>_PART000.flv` + same-base `.xml`.
  The crate-level real-room smoke (`tests/live_session_public_room.rs`) was run
  separately on 2026-12-28 against room 47867: anonymous connection, 116
  notifications, 9 accepted rows and a sealed same-base XML.
* Automation/upload/subscription execution gates remain paused and untouched;
  `LoomEvent::Danmaku` is delivered to in-process subscribers only (no ledger,
  no rule execution).

## 12. Legacy removal follow-up (2026-12-28, branch `feat/remove-legacy-danmaku`)

§11 described the state on `feat/danmaku-binding`, where the legacy standalone
capture was disabled but still present. This branch removes it and finishes the
deferred items from §11.3. **§10 (R1–R15) remains the binding contract and is
unchanged.**

### 12.1 Removed

* **Core domain/store/backend.** `DanmakuCapture`, `DanmakuCaptureState`,
  `DanmakuStopReason`, `LiveSession.danmaku_captures`, `MediaFileOwner::DanmakuCapture`,
  `RecorderRoom.danmaku_status`, the standalone-capture validation/recovery/prune
  helpers and `RecoveryReport.danmaku_captures_stopped` are gone. In the backend:
  `DanmakuHandle`, `DanmakuStartGate`, the `danmaku_handles` /
  `danmaku_manual_stop` / `danmaku_op_lock` state, `start_danmaku_capture*`,
  `stop_danmaku_capture`, `request_stop_danmaku*`,
  `stop_all_danmaku_and_wait`, `sync_danmaku_captures`,
  `recording_reconcile_orphaned_danmaku`, `recording_on_danmaku_event` and
  `reconcile_danmaku_engine_after_config_change` (with their call sites) are
  deleted. There is no second code path that can open a danmaku socket or XML;
  the only path is the session-bound runtime in `danmaku_binding.rs`.
* **Crate.** `Recorder`, `RecorderConfig`, `OutputTarget`, `RecorderEvent`,
  `RecorderOutcome`, `StopReason`, `DisconnectReason`, `Error` and the
  continuous single-file `XmlWriter`/capture-name reservation are removed,
  along with `tests/live_public_room.rs` and the legacy unit tests. The
  session-bound live transport, parser, coordinator, actor, storage/row writer,
  recovery, protocol/token/auth helpers, `DanmakuCaptureOptions`,
  `SessionCaptureOptions`, `RetryPolicy`/`Timeouts`/`DanmakuIdentity` and
  `DanmakuMessage` (used by the full-content parser) stay.
* **Desktop.** Manual "录制弹幕/停止弹幕" buttons, the standalone-capture
  badges/list, `LiveAct::StartDanmaku/StopDanmaku`, the app
  `start_danmaku_capture`/`stop_danmaku_capture` helpers and the copy promising
  independent FFmpeg danmaku are removed.

Kept for the new path: `DanmakuSession`/`DanmakuBinding`/`DanmakuCaptureOptions`
and all `recorder_danmaku*` settings (global `recorder_danmaku` is inherited by
the per-room `danmaku_enabled`; content flags are global and frozen at
LiveSession start, R11/R12). Anonymous-only capture (R8) is unchanged.

### 12.2 Store schema and old stores

`SCHEMA_VERSION` is now **2**. `RecordingStore::load` accepts both schema 1 and
schema 2; other versions are rejected untouched. A schema-1 document is
normalized in memory before deserialization and then persisted as schema 2:

* the top-level `danmaku_captures` array and each `LiveSession.danmaku_captures`
  list are dropped;
* every `MediaFile` owned by `danmaku_capture` (all legacy standalone XML rows)
  is dropped, and its id is defensively removed from session/attempt
  `media_files` lists;
* all rooms, live sessions, attempts, video media rows, other media rows and any
  additive `danmaku_sessions`/`danmaku_bindings` written by the binding branch
  are preserved and revalidated with the new binding invariants.

This is not a v1 capture/XML migration (R10): old standalone captures and their
XML rows are not carried forward, and existing XML files on disk are left
untouched. Recordings predating the change keep their video history. A fixture
test (`v1_store_with_legacy_standalone_danmaku_loads_and_drops_only_legacy_rows`)
covers a schema-1 store with legacy captures, legacy-owned XML, preserved
videos and a session-bound binding, including the persisted schema-2 JSON and a
stable second load.

### 12.3 Desktop UI

* **Settings → 直播录制** has a "弹幕（随录制会话采集）" card: the global
  `recorder_danmaku` switch is labelled "随录制会话采集弹幕（匿名）；没有录制
  会话就不采集", followed by the global content switches for gift, SuperChat,
  guard, room change, server timestamp and raw (defaults shown in the labels;
  raw off, the rest on). Hints state that capture follows the LiveSession, that
  there is one anonymous WebSocket per session regardless of segments/retries/
  fallback, that only accepted valid video segments get same-base XML, and that
  content changes apply to the next LiveSession while only enable is per-room.
* **Room config sheet** shows "随录像保存弹幕（XML）" for every engine, with
  inherit / room-enable / room-disable via the existing override switch plus
  boolean switch, and hints describing the same behaviour for FFmpeg, mesio and
  the embedded engine (anonymous by default; the account lease is opt-in; empty
  parts get no XML).
* Room cards show a passive session-bound badge (`弹幕连接中/弹幕接收中/
  弹幕重连中/弹幕已停止`) driven by the room's active `LiveSession` →
  `DanmakuSession.state`, with no manual control.
* The Attempts view lists an attempt's `Danmaku` media as "弹幕 XML" beside its
  video rows and shows the paired same-base video filename. The History tab
  now reads the recording-domain store but lists video media only; Danmaku
  sidecars are not shown there yet (Attempts lists them).

### 12.4 Verification

Verified on this branch: `cargo test --locked --workspace` is green (core lib
352, `e2e_tools` 5, `ffmpeg_engine_probe` 1, `flv_repair_engines` 1,
`native_engine_host` 8, danmaku lib 141, `full_content_api` 2,
`segment_coordinator` 33, desktop `BiliLiveLoom` 7 and `screenshots` 7, danmaku
doctests 3; the only ignored test is the opt-in real-room
`live_session_public_room`), and
`cargo check -p bililiveloom-desktop --bins --locked` passes. Re-running the
core lib, `native_engine_host` and `flv_repair_engines` suites with
`BILILIVELOOM_NATIVE_ENGINE_DIR` pointing at the hostfxr engine layout and
`BLT_MESIO`/`BILILIVELOOM_REQUIRE_MESIO=1` is also green. New tests cover the
schema-1 store normalization, per-room `danmaku_enabled` resolution for all
three engines, settings/content-flag defaults and serde, and the desktop
settings/room-override forms. Automation/upload/subscription paused gates are
untouched.

### 12.5 Still open

* Logged-in danmaku account lease/token bridge: the explicit global biliup
  account lease landed later in §13 (anonymous remains the default; per-room
  selection and per-attempt re-lease/refresh/revocation landed in §13; a
  real logged-in account E2E remains open). The crate's
  close-before-`AUTH_REPLY` degradation is fixed (`f5a35e6`).
* Real-network backend E2E (real Bilibili room through the supervisor and
  backend store) and a DanmakuFactory conversion run: executed 2026-12-28 by
  the opt-in `tests/real_backend_e2e.rs` (`BLT_E2E_NETWORK=1`). Room 47867 was
  recorded for 35.7 s (H.264/AAC); 21 anonymous danmaku rows were written to the
  same-base XML and the sealed binding, and DanmakuFactory 2.1.2 converted the
  XML to an ASS with 21 dialogue lines. The crate-level opt-in real-room smoke
  (`tests/live_session_public_room.rs`, also passed against room 47867 on
  2026-12-28) remains a separate check. On 2026-12-29 the same test was
  parameterized by `BLT_REAL_BACKEND_ENGINE` and passed against room 47867
  for FFmpeg, mesio and the embedded BililiveRecorder engine (15 s each:
  FFmpeg 16.5 s, 8 rows/8 dialogue lines; mesio 15.0 s, 8 rows/8 dialogue
  lines; embedded hostfxr layout 15.0 s, one `<base>_PART000.flv` part,
  25 rows/25 dialogue lines). Each completed attempt reported the requested
  engine with no `fallback_reason` and no FFmpeg fallback attempt; mesio
  remains experimental and unbundled, and a real logged-in account run is
  still not verified.
* History tab shows recording-domain video rows only; Danmaku sidecars/binding
  state are shown in Attempts but not yet in History.
* `LoomEvent::Danmaku` still has no ledger/rules; upload/automation/subscription
  execution remains paused.

## 13. Recording-account credential bridge (2026-12-28, feat/danmaku-auth-bridge)

Commit `8465a16` implements Phase 0+1 of `docs/plans/danmaku-account-bridge.md`.
Anonymous remains the default; the bridge is explicit opt-in.

Phase 2a (per-room capture-account selection, branch
`feat/danmaku-account-phase2`) adds the following on top of Phase 0+1:

* **Per-room selection:** `RoomOverrides.danmaku_account:
  Option<DanmakuAccountSelection>` with `None` = inherit the global
  `recorder_danmaku_account_id`, `Some(Anonymous)` = explicit anonymous, and
  `Some(Account(String))` = explicit application `Account.id`. JSON is
  `"anonymous"` / `{"account":"<id>"}`; missing/`null` inherits, serialization
  omits unset, and the store schema version is unchanged. Account ids are
  trimmed, non-empty, at most 128 chars and control-character free;
  `EffectiveConfig::resolve` rejects invalid ids (so `set_room_overrides`
  fails and keeps the previous overrides), and lease resolution never treats
  an invalid id as usable. Explicit room anonymous overrides a global account;
  a room pointing at an unknown/unusable account degrades to anonymous for
  that room only (`credential_unavailable`) and never falls back to the global
  or another account.
* **Resolution/snapshot:** `EffectiveConfig.danmaku_account: Resolved<String>`
  (empty = anonymous, source `Room` when an override is present including
  explicit anonymous, else `Global`). `AttemptConfigSnapshot.danmaku_account:
  String` carries the resolved selection; serde default makes old snapshots
  without the field load as empty = anonymous (the default global semantics),
  and the snapshot remains historical evidence that never drives a lease.
  `summary()` appends the account id only for a non-anonymous selection.
* **Session-start lease:** `recording_begin_ffmpeg_attempt_with_config`
  resolves the lease from `snapshot.danmaku_account` when the caller supplies
  a snapshot; without one it resolves the room's effective selection at that
  moment. The provider is consulted only when capture is enabled and the
  selection is non-empty. Mid-session changes of the global/room selection or
  account deletion/expiry leave the current LiveSession's **selection** and
  persisted auth status untouched; they apply to the next new LiveSession.
  (Phase 2b additionally re-resolves the same frozen account at the start of
  each connection attempt — see below.) The existing `DanmakuAuthMode`
  persistence rules are unchanged.
* **Desktop:** the room config sheet has a "弹幕采集账户" tri-state select
  (继承全局 with the current global label/unusable warning, 匿名, eligible
  accounts label+UID); unusable/deleted explicit selections stay visible with
  a warning and are never auto-switched; "恢复继承全局" resets to inherit. The
  hint now explains inherit/anonymous/account, read-only in-memory Cookie,
  session-start freeze, degradation to anonymous, and upload-account
  independence. The global settings picker is unchanged.
* **Verified by offline tests:** config resolution/source/invalid ids/JSON,
  snapshot round-trip and old-snapshot JSON, store round-trip and old store
  JSON, backend lease matrix (room anonymous over global account, room
  account over global anonymous, unknown room account degrades without
  fallback), frozen-snapshot precedence, frozen next-session semantics,
  `set_room_overrides` invalid-id rejection, and desktop tri-state round-trip.
  **Not verified:** no real logged-in account E2E and no real-network
  authenticated danmaku run.

Phase 2b (per-attempt credential re-lease/refresh/revocation, branch
`feat/danmaku-reletease`) adds:

* **Crate refresher callback:** `LiveCredentialRefresher` (Clone; `Debug`
  prints `<callback>`, never credentials; a panicking closure is treated as
  unavailable) and `LiveSessionConfig::with_credential_refresher`. At the
  start of every connection attempt while the session is still
  `Authenticated`, no caller token is configured and `credentials` are
  present, the transport calls the refresher before the authenticated token
  fetch. Fresh credentials for the same uid replace the cookie for that
  attempt's `getDanmuInfo` request and resulting uid/token. `None`, a panic or
  credentials for another uid are treated as unavailable: fail closed, never
  switch accounts. With `anonymous_fallback` the attempt switches to
  `Degraded` and immediately fetches an anonymous token (no retry budget
  consumed); with fallback disabled it returns a normal token error without
  secrets. The refresher is never called for a caller token, without
  configured credentials, or after degradation. Without a refresher the
  configured credentials are reused every attempt. The buvid stays the
  session-stable value chosen at start; a refreshed `buvid3` is not adopted
  mid-session. `LiveAuthDegradeReason { CredentialUnavailable,
  TokenFetchFailed, AuthRejected }` is exposed as `auth_degrade_reason` on both
  `LiveSessionStatus` and `LiveSessionOutcome`; the first degrade reason wins
  and is sticky.
* **Core wiring:** only an Authenticated lease gets a refresher. The closure
  captures the frozen application `Account.id`, the initial lease uid (both
  non-secret) and a `Weak<Inner>` (no cycle). Each call copies current account
  metadata transiently, resolves `BiliupAccountFileProvider::from_env()` and
  runs the same fail-closed `resolve_danmaku_credential_lease`; fresh
  credentials are returned only when the result is `Authenticated` with the
  initial uid. Deleted, expired or ineligible accounts, provider failures,
  uid changes and a dropped backend yield unavailable. No store/settings
  persistence and no network in the callback; at most one bounded local file
  read. Anonymous/degraded-at-start sessions get no refresher; per-room
  selection, the session-start lease and freeze semantics are unchanged.
* **Persisted status:** the periodic refresh and `stop_session`'s final merge
  share `apply_reported_auth`. `CredentialUnavailable` → persisted
  `credential_unavailable`; `TokenFetchFailed` / `AuthRejected` (or a missing
  reason) → `auth_failed`. The first-degrade reason stays sticky, `Degraded`
  is never overwritten by `Anonymous`, and a core-side start-time
  `credential_unavailable` is preserved. The desktop live card already renders
  the persisted row/reason codes.
* **Latency/limits:** a refreshed credential or revoked/deleted/expired
  account takes effect at the start of the next connection attempt of the
  live session (after a reconnect). There is no mid-connection refresh and no
  proactive timer; if the socket stays connected nothing changes until the
  next attempt, and account/room selection changes still apply only to a new
  LiveSession.
* **Verified by offline tests (fixtures/mock transport only):** crate — new
  cookie on the next attempt (second `getDanmuInfo` carries the new SESSDATA,
  old not reused, token refetched), unavailable refresher → `Degraded` +
  `CredentialUnavailable` + anonymous token + rows delivered with
  `max_retries = 0` not consumed, uid mismatch rejected (no request with the
  new uid), fallback disabled fails closed without secrets, refresher not
  called for caller token / no credentials / after degradation, Debug/errors
  free of sentinel secrets; core — refresher only for Authenticated leases,
  helper re-resolution after deletion/expiry/uid change/ineligibility, rotated
  file cookie, fixed reason mapping and sticky first-degrade merge used by
  refresh and stop. **Not verified:** no real logged-in account E2E and no
  real-network authenticated danmaku reconnect.

* **Selection:** `Settings.recorder_danmaku_account_id` (`""` = anonymous)
  references an application biliup-backed `Account.id`; it is never derived
  from `biliup_account` or biliup's current active account.
* **Provider:** `recording_credentials.rs` reads only
  `$BILIUP_CONFIG_DIR`/OS config → `accounts/<backend_key>.json`, read-only,
  with name validation (Windows device names included), symlink/reparse and
  regular-file checks, a 1 MiB cap, UID equality with `Account.uid`, and fixed
  path/cookie-free errors. Only `SESSDATA`, a positive `DedeUserID` and optional
  `buvid3` are copied; OAuth tokens/`bili_jct` are ignored. The biliup 1.5.1
  managed-file layout was confirmed with a fake-credential import into a
  throwaway config dir; no real login was used.
* **Lease:** one credential snapshot is resolved on the worker at LiveSession
  start (only when capture is enabled), frozen for the session, passed into
  `LiveSessionConfig::with_credentials` with anonymous fallback forced on, and
  never written to settings/recording store/snapshots/logs. Missing, unusable
  or invalid selection starts the transport anonymously and persists
  `DanmakuAuthMode::Degraded` (`credential_unavailable`); a crate-side auth
  failure records `auth_failed`. The non-secret `DanmakuAuthMode` plus
  `auth_account_id`/`auth_account_label`/`auth_degraded_reason` are stored on
  the `DanmakuSession` row; old `"anonymous"` JSON loads unchanged.
* **UI:** Settings → 直播录制 → 弹幕 has an account picker (匿名（默认） plus
  usable accounts with consent/cookie-lifetime hints), account cards show the
  selected-account badge and deleting it warns; live cards show
  匿名/账户/已降级 reasons.
* **Not implemented (Phase 3):** biliup export or OS keyring, app-owned login.
  Real-account authenticated capture (non-zero WS uid, server
  expiry/fallback) and per-attempt refresh/revocation have not been verified
  end to end (fixtures/mock transport only, and refresh only at the next
  attempt after a reconnect). Windows file permissions are inherited ACLs, and
  the cookie is plaintext in same-user process memory. Upload account handling
  and all execution pause gates are untouched.

## 14. Robustness review follow-up (2026-12-28, branch `fix/review-robustness`)

An independent robustness review of the merged monitor/danmaku/storage work
found the items below. They are fixed on `fix/review-robustness` (based on main
`7496c5d`); the already-fixed auth env race, end-of-session auth mirror, legacy
ended-at ranking and ledger TTL-at-lookup are not repeated here.

### 14.1 Off/fallback single-file XML anchor (R7/R14)

The durable binding + XML media row is still persisted at attempt start (H4),
but its anchor is provisional and the actor `SegmentOpen` is **deferred** until
file creation / first non-empty bytes are observed
(`recording_mark_ffmpeg_writing` → `open_binding_for_video` re-anchors and
opens). `close_binding_for_video` (finish/stop/early exit) opens a still
unopened binding with the best available anchor (file creation, else this
first observation) before sending `MediaPresent`/`NoMedia`;
`recording_finish_ffmpeg_attempt` Phase 2 backfills with file-creation/first
observation, never the media row's `opened_at`/attempt start. An early stop
before any file exists still produces `Failed`/no XML. Fixed by
`off_single_file_anchor_uses_file_creation_when_created_after_attempt_start`
(file created 80 ms after attempt start; root `recording_start_time_ms` and
row offset equal the file-creation anchor) while the existing early-stop /
no-bytes tests still pass.

### 14.2 Tolerant store open with repair, strict writes

`RecordingStore::load`/`from_text`/`save` stay strict. `RecordingStore::open`
(the backend startup path) now falls back, only on `InvalidInvariants`, to
parse-without-validation → `repair_inconsistent_state` → in-memory
`recover_after_restart` → validate a **projection** that resolves every pending
binding to its expected terminal shape → `recover_danmaku_bindings` (the only
pass that renames/promotes/quarantines/deletes temp XML) → `validate` → save. A
store that would still be invalid is rejected before XML recovery, so its temp
XML files are left byte-for-byte untouched (tested with a dangling reference
plus a recoverable temp XML, `rejected_open_repair_does_not_touch_recoverable_temp_xml`;
a repairable store's temp is still salvaged).
Repairs:

* **Pre-fix H4 (Completed attempt + Closed non-empty Video + session-bound
  DanmakuSession, no binding):** a terminal `Failed` binding plus its same-base
  `.xml` `MediaFile` (state `Failed`, linked from the attempt/session and the
  DanmakuSession) is backfilled. No XML file is fabricated on disk; the
  recording history and an explicit "XML missing" failure stay visible.
* **Pre-fix M3 (Stopped DanmakuSession missing `ended_at`/`stop_reason`):**
  filled with the LiveSession end time (or `now`) and `Interrupted`.
* **Ended LiveSession + active DanmakuSession/open bindings:** handled by the
  normal recovery pass that now runs before validation (bindings seal/fail
  from their temp/final XML facts; session becomes Stopped).

Schema-1 normalization still happens before validation. Tests:
`open_recovers_a_pre_fix_ended_session_with_active_danmaku_and_open_binding`,
`open_repairs_a_pre_fix_completed_attempt_whose_video_has_no_binding`, and the
existing schema-1 tests.

### 14.3 Finish retry / pending terminal records

Drained terminal XML records now live in a bounded backend-level queue
(`Inner::pending_terminal_records`, newest per binding, cap 512 with a visible
error on overflow) instead of the per-runtime `unsaved_records`, so
`stop_session` removing the runtime cannot drop them. Retried by dispatcher
passes, finish/stop paths and every supervisor tick. `finish` returns `bool`:
if terminal records are still unsaved after flush it does **not** complete the
attempt; the attempt is queued in a bounded `pending_finishes` list (deduped by
attempt id, cap 64) and retried by `ffmpeg_tick`, `refresh_ffmpeg_recorder`
and `start_ffmpeg_recorder`. A queued finish is idempotent (Phase 1/2/3/4
re-run). A finish queued for a fallback hand-off is converted to
`end_session=true` if the fallback cannot start, so the open session cannot
block future recordings. Defensive: a non-terminal binding with no runtime and
no pending record is failed visibly instead of retrying forever. Tested by
injecting repeated terminal-record save failures through the test seam
(`finish_stays_retryable_when_terminal_xml_record_saves_keep_failing`).
If the store write that creates a binding fails and the runtime is then gone
(for example Phase 2 persistence fails and Phase 3 removes the runtime), the
finish backfills a durable terminal `Failed` binding plus its same-base
`Failed` `.xml` media row (`RecordingStore::backfill_failed_binding_for_video`,
shared with `repair_inconsistent_state`; no file is fabricated on disk) once no
runtime exists for the session, so H4 validation can pass and the attempt/
session can complete. This never happens while the session still has a live
runtime or the video already has a (possibly unsealed) binding; those keep
their normal seal/fail paths. Tested by
`retried_finish_backfills_a_terminal_binding_after_the_runtime_is_gone`.
Residual: a persistent store failure keeps the attempt non-terminal and the
session open until the store accepts writes again (bounded by the queue caps).

### 14.4 Danmaku actor spawn failure (M4)

When `DanmakuSegmentActor::spawn` fails, the LiveSession is converted to a
non-danmaku session: the empty `DanmakuSession` row is removed and
`LiveSession.danmaku_session` is unlinked in one store transaction (if any
binding exists the row is only marked Stopped). The attempt can then complete
without XML, like a danmaku-off session; no binding/H4 violation. Tested via a
test-only spawn-failure flag
(`danmaku_actor_spawn_failure_turns_the_session_into_a_completable_non_danmaku_one`).

### 14.5 Finish / reconcile serialization (M5)

`Inner::finish_lock` now serializes supervisor reconcile/finalize
(`reconcile_recording_parts`, `finalize_recording_parts`, splitter pump
open/close/fail updates) with `recording_finish_ffmpeg_attempt`. New part rows
are refused for terminal attempts as well as terminal sessions, and
`open_binding_for_video` refuses new opens once the session/attempt is
terminal. Finish Phase 2/3 re-checks that every binding of the attempt is
terminal after flushing pending records before it may complete the attempt.
Residual window: a tick that already passed the open checks before the session
became terminal is serialized so it either runs fully before finish starts or
after; after finish the session/attempt terminal checks make it a no-op. The
legacy `recording_mark_ffmpeg_writing` path still opens a binding only while
the session/attempt are non-terminal.

### 14.6 BililiveRecorder domain mapping/save failure

The per-event pipeline maps/saves the recording domain **before** inserting
the id into the idempotency ledger. A mapping/save failure now returns the
error to the provider (HTTP 500) without marking the event seen or publishing
it; a provider retry is processed normally and mapping is idempotent. A
degraded mode without a domain store still accepts events. DDTV / oneLiveRec /
blrec / custom are unaffected (they never touch the domain store), and
notifications/EventHub semantics for successful events are unchanged. Tested
by `bililive_domain_mapping_failure_does_not_mark_the_event_seen_and_retry_succeeds`
(first save rejected by an invalid store copy, then repaired and retried).

### 14.7 Ledger unread/corrupt backup and legacy arrays

`fsutil::backup_corrupt_file` reserves its destination with `create_new` and
adds a numeric suffix on collision, so backups from the same second no longer
overwrite each other (`corrupt_backups_get_unique_names_and_never_overwrite_earlier_copies`).
An unreadable (I/O error) ledger is preserved before it can be replaced:
`preserve_unreadable_file` copies it, or moves the original aside when it
cannot be copied; the warning names the preserved path. Tests cover a
directory-in-place ledger path through `WebhookLedger::load` and backend
startup (`unreadable_ledger_is_preserved_and_ingest_keeps_working`).
`legacy_live.rs` accepts a missing `sessions` or `events` array with
`#[serde(default)]` (matching the old reader) while still rejecting wrong
types (`legacy_document_arrays_default_when_absent_but_strict_types_still_reject`).

### 14.8 Auth UI / edge polish

* The settings picker offers only accounts accepted by the same check as
  session-start resolution: `danmaku_capture_account_eligible` (provider,
  platform, usable UID, and `backend_key` passing the credential provider's
  name validation, including Windows device names / path components). Tested
  in `picker_eligibility_matches_resolution_and_rejects_unusable_backend_keys`.
* `Settings::fill_missing` trims `recorder_danmaku_account_id` (also on load);
  the picker normalizes the draft and all account/live badge comparisons trim,
  so whitespace-padded ids either resolve consistently or are rejected cleanly.
* A hint is shown when the global `recorder_danmaku` switch is off: the account
  selection has no effect unless capture is enabled globally or a room turns on
  its per-room override.
* Server-controlled transport error text is no longer persisted: only a fixed
  category (`token_error`, `connection_error`, `protocol_error`,
  `auth_rejected:<code>`, ...) goes into `DanmakuSession.last_error` via
  `persisted_transport_error`. A malicious/compromised API reflecting the
  Cookie header in an error message can therefore not put credential material
  into the row/store/snapshot. Tested in
  `persisted_transport_errors_are_fixed_categories_without_reflected_credentials`.
* **Caveats (unchanged):** the credential file is still read by path after an
  `lstat`, then re-checked on the opened handle; a same-user swap between
  check and open is a small TOCTOU window (bounded read; on Windows reparse
  points rejected). The config directory is resolved from
  `$BILIUP_CONFIG_DIR` / the OS config dir at session start; changing that
  environment variable or the directory contents concurrently can change
  which file the lease reads, but never which account name was validated.

### 14.9 Monitor-mode concurrency / gating (independent monitor review)

* **HIGH — stale tick resurrecting Auto:** skip clearing/setting is now
  skip-only (`persist_room_skip_marker`, never writes monitoring mode or
  `auto_record`) and conditional under the store lock on the expected
  mode/marker. The tick's poll-driven clear passes `(expected Auto, expected
  marker)` and only removes the barrier when the conditional update applied.
  Manual-start skip clear, `clear_skip_current_live`, `skip_current_live` and
  `stop_room_recording` are skip-only too; `stop_room_recording` captures the
  per-room monitor generation before its blocking stop and re-checks it (plus
  the expected mode) under the transition lock before writing, so a mode change
  or an Auto re-enable that cleared the marker/barrier during the wait always
  wins; it still returns an error if the skip marker could not be persisted
  instead of swallowing it.
* **MEDIUM — mode transitions vs. start/resume:** `Inner::monitor_transition_lock`
  serializes mode/skip mutations with the automatic start gate and
  `commit_start`; `StartGuard` carries the monitor generation, and automatic
  starts (`Auto`/`Retry`) are cancelled at commit if the room is no longer Auto
  or its generation changed. The supervisor captures a per-room generation at
  tick start and passes it through the start gate, so a stale poll cache cannot
  start a room after Off→Auto. Entering Auto (or leaving Off) clears the room's
  poll cache / last-poll / offline streak **before** publishing the new mode.
  A tick no longer writes a whole pre-poll cache snapshot back: it inserts only
  the rooms it actually polled successfully, under the transition lock and only
  when the room's monitor generation is still the one captured before that
  poll, so an in-flight tick cannot restore a pre-switch live entry (or apply
  the stale observation's offline/skip rules) after Off/Manual→Auto.
  Tested by `mode_switch_during_automatic_start_preparation_wins_and_stale_generation_is_rejected`
  and `tick_in_flight_across_off_to_auto_switch_cannot_restore_a_stale_live_cache`,
  and `stale_skip_clear_cannot_resurrect_auto_over_a_newer_mode_choice`.
  A stop that blocks while Auto is re-enabled (or Manual/Off→Auto is switched)
  no longer writes its marker afterwards:
  `stop_blocked_while_auto_is_re_enabled_does_not_write_a_stale_skip_marker`.
* **MEDIUM — runtime fallback vs. mode-leave:** `StartReservation.fallback`
  marks runtime fallback continuations; `cancel_non_manual_starts` (Auto→
  Manual/Off) cancels only unprotected automatic reservations. Stop/remove/
  shutdown/skip still cancel them (`cancel_start`). Tested by
  `runtime_fallback_reservation_is_protected_from_mode_leave_but_auto_is_cancelled`.
* **MEDIUM — HTTPS→HTTP retry bypass:** the retry creates a new LiveSession and
  now passes the same current-Auto / live / not-skipped / no-barrier gate
  (`https_retry_auto_gate_allows`) under the monitor transition lock before
  `begin_start`; Off/Manual therefore never starts a new recording via this
  retry. Tested by `https_retry_gate_obeys_auto_live_skip_and_stop_barrier`.
* **LOW — skip cancels in-flight manual start:** `skip_current_live` rejects
  when a manual reservation is in flight instead of cancelling it; fallback and
  automatic reservations may still be cancelled by an explicit skip.
* **LOW — store-only room vs. mirror:** startup hydrates missing mirror rows
  from the authoritative recording store (and rewrites the mirror when it
  changed), so a store-only room is listed/polled again.
  (`open_hydrates_a_store_only_room_into_the_managed_mirror`).
* **LOW — missing `#[test]`:** the previously unregistered
  `one_offline_poll_keeps_skip_and_two_confirmed_offline_polls_clear_it` (and
  two other pre-existing test functions without the attribute) now carry
  `#[test]` and run in the suite.
* **LOW — UI copy:** the stop-recording dialog explains that only Auto rooms
  resume on a new broadcast; Off/Manual rooms keep their mode (an Off room with
  an active recording still truthfully shows "录制中", with the existing
  "当前录像会继续录到结束" copy).

### 14.10 Left for follow-up

* Snapshot capture and `DanmakuSession` option/lease freeze still happen at
  different instants (configuration snapshot before blocking stream selection,
  capture options/lease when the attempt row is created). A mid-start settings
  change can select different options for that attempt; a single freeze point
  would require moving the lease resolution earlier.
* Automation dedupe keys remain `rule.id:event.id` (source-scoped ledger ids
  could collide across providers for the same rule); multiple `Open` bindings
  per DanmakuSession remain unrepresentable by validation; per-part
  persistence is not batched.

An independent read-only follow-up review (2026-12-28, after `ca001d3` /
`33905cf`) found no High issues and four confirmed Medium ones. All four are
now fixed:

* **tick stale whole-cache write-back — FIXED.** `ffmpeg_tick` no longer writes
  a pre-poll `room_cache` snapshot back. It captures each room's monitor
  generation before polling, and after polling inserts only the successfully
  polled rooms under `monitor_transition_lock`, only if that generation is
  unchanged (so an Off/Manual→Auto switch or skip/mode mutation during the poll
  discards the stale observation entirely, including its offline/skip rules).
  Off rooms are still not polled, last-poll bookkeeping is unchanged and
  confirmed-offline clearing still works. Test:
  `tick_in_flight_across_off_to_auto_switch_cannot_restore_a_stale_live_cache`.
* **pending-finish retry missing H4 binding — FIXED.** `finish_attempt_inner`
  now backfills a durable terminal `Failed` binding + same-base `Failed` `.xml`
  media row (never creating a file) via
  `RecordingStore::backfill_failed_binding_for_video` when a Closed non-empty
  video of the attempt has no binding and the session has no live runtime. It
  never runs while a runtime exists (which could still seal normally), and a
  video with an existing non-terminal binding keeps the existing
  seal/pending/fail-stalled path. Test:
  `retried_finish_backfills_a_terminal_binding_after_the_runtime_is_gone`.
* **stop marker after mode change during blocking stop — FIXED.**
  `stop_room_recording` captures the per-room monitor generation before the
  blocking stop and re-checks generation + mode under the transition lock
  before persisting; an Auto re-enable or Off/Manual→Auto switch during the
  wait wins and no stale marker is written. Normal Auto/Manual/Off stops are
  unchanged. Test:
  `stop_blocked_while_auto_is_re_enabled_does_not_write_a_stale_skip_marker`.
* **`open_repairing` mutating XML before validation — FIXED.** After repair +
  in-memory recovery it validates a projection of the pending-binding terminal
  state and rejects an otherwise-invalid store before
  `recover_danmaku_bindings`, so rejected stores touch no temp XML; strict
  `load`/`save` and XML recovery for valid/repairable stores are unchanged.
  Test: `rejected_open_repair_does_not_touch_recoverable_temp_xml`.
