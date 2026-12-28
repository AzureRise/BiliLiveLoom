// BiliLiveLoom danmaku engine — independent implementation.
//
// Protocol, message and XML concepts are derived from biliup's danmaku crate
// (https://github.com/biliup/biliup, crates/danmaku/src/protocols/bilibili.rs and
// crates/danmaku/src/output/xml.rs), which is dual-licensed MIT OR Apache-2.0.
// No source code is copied verbatim; see docs/THIRD_PARTY.md for attribution.
// This crate is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Independent Bilibili live danmaku transport, parser and XML data layer.
//!
//! The crate has four layers:
//!
//! 1. **Legacy standalone recorder** ([`Recorder`]) — connects to a public
//!    Bilibili live room's danmaku WebSocket, records text chat (`DANMU_MSG`)
//!    as one continuous DanmakuFactory-compatible XML file, reconnects with
//!    bounded exponential backoff and stops cleanly. This API is kept working
//!    unchanged for the current backend integration; it still records only
//!    `<d>` rows and does not use the full-content options below.
//! 2. **Full-content data layer** — [`parse_notification`] decodes chat, gifts
//!    (`SEND_GIFT`), guards (`GUARD_BUY`), SuperChat (`SUPER_CHAT_MESSAGE`) and
//!    room changes (`ROOM_CHANGE`) into [`DanmakuEvent`]s. [`DanmakuCaptureOptions`]
//!    selects which kinds/raw/server timestamps are recorded,
//!    [`XmlRow::from_event`] converts an event at a host-relative offset into
//!    an XML row, and [`XmlHeader`]/[`render_document`] render the phase-0
//!    root flags and row extensions. [`UniqueUidTracker`] and [`KindCounts`]
//!    provide bounded UID/kind statistics. These APIs are additive and are not
//!    wired into [`Recorder`]; the live transport below uses this parser.
//! 3. **Deterministic segment coordinator/writer** — [`DanmakuSegmentCoordinator`]
//!    owns per-segment streaming temp XML writers, the bounded pre-open FIFO,
//!    dedup (business-id suppression within an epoch plus a bounded fingerprint
//!    replay guard across reconnects, skipped when the event has no server
//!    timestamp), internal event sequencing, stats, and exactly-once terminal
//!    [`SegmentXmlRecord`]s (`Sealed`/`Failed`, distinct from video
//!    `FileClosed`). Accepting requires the explicit [`SegmentMediaProbe`]; an
//!    open flagged empty or a probe of `NoMedia` never seals. [`DanmakuSegmentActor`]
//!    wraps one coordinator in a single ordered ingress thread, and
//!    [`SessionCaptureOptions`] freezes all options (including open-writer and
//!    pending-record caps). Binding/policy-aware [`recover_temp_xml`] and the
//!    pure [`salvage_temp_xml_bytes`] handle crash leftovers; only the explicit
//!    "verified interrupted accepted video" policy may publish a final `.xml`.
//!    It performs no network I/O, reads no clock (all ticks are caller supplied)
//!    and is not yet wired to the backend store or transport.
//! 4. **Live full-content transport** — [`DanmakuLiveSession`] drives one room's
//!    root WebSocket on a dedicated worker thread: per-attempt token/host
//!    acquisition with the existing helpers, automatic reconnect with bounded
//!    backoff and one active socket, and every parsed [`DanmakuEvent`] delivered
//!    to a sink or channel with host receive ticks and the frozen raw retention.
//!    [`DanmakuLiveSession::status`] exposes lifecycle, auth mode, errors and
//!    counters. It is not yet wired to the backend session or store.
//!
//! # Standalone recorder lifecycle
//!
//! 1. [`RecorderConfig`] selects the room, display name, output target
//!    (directory or file), optional retry/backoff policy and optional
//!    caller-supplied identity/token, plus optional in-memory account
//!    credentials ([`RecorderConfig::with_credentials`]). Anonymous public-room
//!    mode is the default.
//! 2. [`Recorder::start`] or [`Recorder::start_with_callback`] reserves a
//!    unique, never-overwritten XML file, persists the clock origin, and
//!    spawns one worker thread. [`Recorder::output_path`] and
//!    [`Recorder::origin_unix_ms`] are available immediately.
//! 3. The worker emits [`RecorderEvent`]s through the callback: `Connecting`,
//!    `Connected`, `Disconnected` (with the retry delay, if any) and finally
//!    `Stopped` (with the final XML path and counters). Events are delivered
//!    synchronously on the worker thread, so callbacks should be quick and
//!    must not block. A panicking callback is contained and does not stop the
//!    recording.
//! 4. [`Recorder::stop`] requests a stop without blocking; the worker wakes
//!    immediately, closes the socket, finalizes the XML document and emits
//!    `Stopped`. [`Recorder::join`] waits for that and returns a
//!    [`RecorderOutcome`]. Dropping an unjoined handle also stops and joins
//!    the worker, so the XML document is finalized even without an explicit
//!    stop. An in-progress OS DNS lookup cannot be interrupted and may delay
//!    `join`/`Drop`; `timeouts.connect` bounds TCP connects after resolution,
//!    not DNS resolution itself.
//!
//! One recorder owns exactly one capture file for its whole lifetime, across
//! any number of reconnects. The file is opened with create-new semantics and
//! an existing file is never truncated or replaced; collisions get `_2`, `_3`
//! and so on. The root element carries
//! `recording_start_time_ms="<unix epoch milliseconds>"`, and every `<d>` row
//! carries `p="elapsed_seconds,mode,size,color,source_timestamp_ms,0,uid,0"`.
//! `elapsed_seconds` is measured from the clock origin with a monotonic
//! [`std::time::Instant`], so it is the preferred alignment value when the
//! caller pairs the XML with a video started at the same origin.
//!
//! # Full-content XML mapping (verified against references)
//!
//! | Command | Element | Notes |
//! |---|---|---|
//! | `DANMU_MSG` (any `:suffix`) | `<d p user ts_src [raw]>text</d>` | `p` keeps the 8-field layout |
//! | `SEND_GIFT` | `<gift ts uid user giftname giftcount [price cointype server_ts ts_src raw] />` | `SEND_GIFT_V2` is unsupported |
//! | `GUARD_BUY` | `<guard ts uid user level count [server_ts ts_src raw] />` | level must be 1..=3 |
//! | `SUPER_CHAT_MESSAGE` | `<sc ts uid user price time [server_ts ts_src raw]>text</sc>` | `_JPN` duplicate is ignored |
//! | `ROOM_CHANGE` | `<roomchange ts title area parent_area ts_src [raw] />` | extension accepted by DanmakuFactory |
//!
//! `INTERACT_WORD` (follow/share/enter), `PREPARING`/`LIVE`/`WARNING`/`CUT_OFF`
//! and `ROOM_REAL_TIME_MESSAGE_UPDATE` are parsed as non-XML signals; the
//! parser never invents an XML element for them. `COMBO_SEND` and
//! `SUPER_CHAT_MESSAGE_JPN` are ignored as duplicates instead of producing
//! rows. Raw JSON is only retained when [`RawRetention`]/`options.raw` is
//! enabled and is bounded per string (oversized raw is omitted, never
//! truncated into invalid JSON). See [`XmlRow`], [`DanmakuEvent`] and
//! [`parse_notification`] for the row, event and parser types.
//!
//! # Segment coordinator and ordered ingress
//!
//! [`DanmakuSegmentCoordinator`] is deterministic but mutex-serialized:
//! concurrent calls are ordered by lock acquisition, not engine order. For
//! production wiring use [`DanmakuSegmentActor`], which owns one coordinator on
//! one thread and applies every event/command in one queue order.
//! [`DanmakuSegmentActor::enqueue_event`] is fire-and-forget;
//! [`DanmakuSegmentActor::barrier`] (or any synchronous call) waits for
//! everything enqueued before it. Read-only snapshots (`stats`, `summary`,
//! `record_for`, ...) are commands too and never take the core lock on the
//! caller thread. The actor does **not** choose engine order between a
//! transport thread and a supervisor thread: the backend must enqueue transport
//! events and supervisor Open/Close commands from one ordered dispatcher.
//!
//! Accepting is only possible with an explicit probe:
//! [`DanmakuSegmentCoordinator::accept_segment`] takes a [`SegmentMediaProbe`],
//! and sealing requires both `SegmentOpen::has_media` and `MediaPresent`.
//! Terminal records are delivered exactly once by
//! [`DanmakuSegmentCoordinator::drain_records`], never by accept/reject return
//! values; `record_for` is an inspection accessor. `SessionCaptureOptions` caps
//! open writers (64 by default) and undrained terminal records (1,024 by
//! default); opening fails until the caller drains. Unique binding ids, seqs,
//! ordinals and lexically normalized final XML paths are enforced per session.
//!
//! # Crash recovery
//!
//! [`recover_temp_xml`] takes a [`RecoveryRequest`] with the expected
//! [`RecoveryBinding`] (`session_id`/`segment_id`) and an explicit
//! [`RecoveryPolicy`]. `InterruptedAcceptedVideo` is a caller attestation that
//! the binding is non-terminal and the supervisor accepted a non-empty video;
//! only that policy may publish the normal final. `FailedOrRejectedDiagnostic`
//! writes only a `.failed[.N]` sibling and never touches the normal final.
//! Recovery rejects temp/final aliases and symlinks or other non-regular paths,
//! streams bounded lines (64 KiB header, 8 MiB row), writes salvage to a fresh
//! sibling, fsyncs it, then no-clobber hard-link promotes it; quarantine and
//! diagnostic names are no-replace. The helper cannot read the core binding
//! store or probe video media, so the policy choice remains the caller's
//! responsibility. See the crate README for details and limitations.
//!
//! # Live transport session
//!
//! [`DanmakuLiveSession`] is the full-content transport for one room. It owns
//! one worker thread and at most one WebSocket, obtains a token (and the
//! advertised host list) with the existing token helpers, reconnects with
//! bounded backoff and parses every notification into [`DanmakuEvent`]s that
//! are delivered to a sink or a channel. It is the producer for a
//! [`DanmakuSegmentActor`]:
//!
//! ```no_run
//! use bililiveloom_danmaku::{
//!     DanmakuCaptureOptions, DanmakuLiveSession, DanmakuSegmentActor,
//!     LiveSessionConfig, SessionCaptureOptions,
//! };
//! use std::sync::Arc;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let options = SessionCaptureOptions::new(
//!     5440,
//!     "live-session-id",
//!     DanmakuCaptureOptions::default(),
//! );
//! let actor = Arc::new(DanmakuSegmentActor::spawn(options.clone())?);
//! let actor_for_events = Arc::clone(&actor);
//! let session = DanmakuLiveSession::start(
//!     LiveSessionConfig::new(options),
//!     move |event| {
//!         let _ = actor_for_events.enqueue_event(event);
//!     },
//! )?;
//! // Supervisor commands go to the same actor queue; the transport never
//! // receives segment commands and never opens a socket because a segment
//! // changed.
//! session.stop();
//! let outcome = session.join();
//! # let _ = (actor, outcome);
//! # Ok(())
//! # }
//! ```
//!
//! Events carry `recv_tick_ms` from [`host_tick_ms`], the process-wide monotonic
//! clock. The supervisor must use the same function for
//! [`SegmentOpen::opened_tick_ms`], accept/reject closing ticks and
//! [`DanmakuSegmentActor::tick`]; there is no separate clock origin per segment.
//! `transport_epoch` increments on every successfully authenticated connection
//! and `transport_seq` counts every processed notification in that epoch. The
//! transport does not filter kinds: all parsed event kinds, including those
//! with no XML row, are delivered and the coordinator counts disabled or
//! non-recordable ones. Raw retention is derived from the same
//! [`SessionCaptureOptions`].
//!
//! Authentication follows the same rules as the standalone recorder (anonymous
//! token flow, or account credentials with the Cookie placed only on
//! `getDanmuInfo` and uid/buvid in the WebSocket auth body). Unlike the legacy
//! recorder, the live session refreshes the token and advertised hosts for each
//! attempt, reuses one session-stable buvid, and — when
//! `anonymous_fallback` is enabled — degrades once to anonymous after a failed
//! authenticated token acquisition or a WebSocket `AuthRejected` of a
//! credentials-fetched token, reported as [`LiveAuthMode::Degraded`]. A
//! caller-supplied token is used unchanged and the caller owns its refresh.
//! Calling [`DanmakuLiveSession::stop`] is non-blocking and interrupts socket
//! connect/read/backoff promptly; an in-flight OS DNS lookup or token HTTP
//! request is not cancellable and can delay `join`/`Drop`. See the crate README
//! for the full state, counter and limitation list.
//!
//! # Bilibili protocol and authentication
//!
//! The client authenticates with `protover: 2`, which makes the server send
//! zlib-compressed JSON notification packets. Brotli (`protover: 3`) is
//! intentionally not requested: it would add a heavy dependency without
//! improving the recorded text chat. Frame, packet, nesting, packet-count
//! and decompressed-size limits bound memory and CPU even for hostile input.
//! See [`protocol`] for the framing layer and constants.
//!
//! Bilibili's WebSocket now closes a connection whose auth packet carries an
//! empty `key`. In anonymous mode (empty token) each connection attempt fetches
//! an anonymous token from the public `getDanmuInfo` endpoint using WBI
//! request signing, without any cookies. After authentication a heartbeat is
//! sent immediately and then every `timeouts.heartbeat`; some server edges only
//! deliver notifications after the first heartbeat. Auth bodies include the
//! locally generated/account `buvid` (as the reference recorders do), which
//! some edges require before delivering notifications.
//!
//! Authentication is opt-in. This crate never reads cookies, keychains, browser
//! data or environment credentials. A caller may supply:
//!
//! * a pre-fetched token via [`DanmakuIdentity::authenticated`] and
//!   [`RecorderConfig::with_identity`] (a non-zero uid must match the token's
//!   account), optionally with [`DanmakuIdentity::with_buvid`]; or
//! * an in-memory account cookie via [`DanmakuCredentials::from_cookie`] and
//!   [`RecorderConfig::with_credentials`]. The cookie is validated
//!   (`SESSDATA` + `DedeUserID`), sent only as the `Cookie` header of the
//!   `getDanmuInfo` request through [`TokenSource::authenticated_danmu_token`],
//!   never persisted and redacted from `Debug`. If token acquisition fails and
//!   `anonymous_fallback` is enabled (the default), the attempt falls back to
//!   the anonymous token flow and [`RecorderOutcome::auth_degraded`] is set.
//!
//! Tokens are included only in auth requests and are redacted from `Debug`
//! output. The token/account lease itself (refresh, revocation, choosing the
//! account) remains the host's responsibility.
//!
//! # Example
//!
//! ```no_run
//! use bililiveloom_danmaku::{Recorder, RecorderConfig, RecorderEvent};
//! use std::time::Duration;
//!
//! fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let config = RecorderConfig::new(6, "示例直播间", "recordings");
//!     let recorder = Recorder::start_with_callback(config, |event| {
//!         if let RecorderEvent::Stopped { file_path, .. } = event {
//!             eprintln!("danmaku saved to {}", file_path.display());
//!         }
//!     })?;
//!
//!     // ... let the video recorder run ...
//!     std::thread::sleep(Duration::from_secs(1));
//!
//!     recorder.stop(); // non-blocking request; the worker closes the XML
//!     let outcome = recorder.join(); // final path, counters and stop reason
//!     assert!(outcome.file_path.exists());
//!     Ok(())
//! }
//! ```

#![forbid(unsafe_code)]

mod actor;
mod auth;
mod backoff;
mod config;
mod event;
mod live_session;
mod md5;
mod message;
mod paths;
pub mod protocol;
mod recorder;
mod recovery;
mod row;
mod segment;
mod stats;
mod token;
mod ws;
mod xml;

pub use auth::{DanmakuCredentials, generate_buvid3};
pub use live_session::{
    DanmakuLiveSession, LiveAuthMode, LiveDisconnectReason, LiveSessionConfig, LiveSessionError,
    LiveSessionOutcome, LiveSessionState, LiveSessionStats, LiveSessionStatus, LiveStopReason,
    host_tick_ms,
};
pub use actor::DanmakuSegmentActor;
pub use config::{
    ConfigError, DanmakuCaptureOptions, DanmakuIdentity, DEFAULT_WS_ENDPOINT, OutputTarget,
    RecorderConfig, RetryPolicy, Timeouts,
};
pub use event::{
    DEFAULT_RAW_MAX_BYTES, DanmakuEvent, DanmakuEventKind, IgnoreReason, InteractAction,
    NotificationOutcome, ParsedNotification, RawRetention, ReceiveStamp, RoomStatus,
    parse_notification, parse_notification_value,
};
pub use message::DanmakuMessage;
pub use protocol::{DecodeLimits, Packet, ProtocolError};
pub use recorder::{
    DisconnectReason, Error, Recorder, RecorderEvent, RecorderOutcome, StopReason,
};
pub use recovery::{
    MAX_RECOVERY_HEADER_LINE_BYTES, MAX_RECOVERY_ROW_LINE_BYTES, RecoveryBinding, RecoveryError,
    RecoveryPolicy, RecoveryRequest, SalvagedXml, TempRecoveryOutcome, XmlRootIdentity,
    recover_temp_xml, salvage_temp_xml_bytes,
};
pub use row::{
    RowSkip, XmlFlags, XmlHeader, XmlRow, XmlRowKind, render_document,
};
pub use segment::{
    CoordinatorError, DEFAULT_BUFFER_MAX_BYTES, DEFAULT_BUFFER_MAX_ROWS,
    DEFAULT_DEDUP_MAX_ENTRIES, DEFAULT_FLUSH_INTERVAL_MS, DEFAULT_FLUSH_ROW_LIMIT,
    DEFAULT_MAX_OPEN_SEGMENTS, DEFAULT_MAX_PENDING_RECORDS, DEFAULT_REPLAY_WINDOW_MS,
    DEFAULT_SYNC_INTERVAL_MS, DanmakuSegmentCoordinator, EventDisposition, EventReport,
    SegmentMediaProbe, SegmentOpen, SegmentOpened, SegmentXmlFailure, SegmentXmlRecord,
    SegmentXmlState, SessionCaptureOptions, SessionStats, SessionSummary, TEMP_XML_DIR_NAME,
    temp_xml_path_for, xml_path_for_video,
};
pub use stats::{
    DEFAULT_MAX_UNIQUE_UIDS_PER_KIND, KindCounts, UniqueUidCounts, UniqueUidTracker,
};
pub use token::{DanmuToken, TokenSource};
