// BiliLiveLoom danmaku engine — independent implementation.
//
// Protocol, message and XML concepts are derived from biliup's danmaku crate
// (https://github.com/biliup/biliup, crates/danmaku/src/protocols/bilibili.rs and
// crates/danmaku/src/output/xml.rs), which is dual-licensed MIT OR Apache-2.0.
// No source code is copied verbatim; see docs/THIRD_PARTY.md for attribution.
// This crate is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Independent Bilibili live danmaku transport, parser and XML data layer.
//!
//! The crate has three layers:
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
//!    yet wired into [`Recorder`] or the future segment-bound live session.
//! 3. **Deterministic segment coordinator/writer** — [`DanmakuSegmentCoordinator`]
//!    is the session actor state machine: it owns per-segment streaming temp XML
//!    writers, the bounded pre-open FIFO, actor-side dedup (business-id
//!    suppression within an epoch plus a bounded fingerprint replay guard across
//!    reconnects), internal event sequencing, stats, and deterministic terminal
//!    [`SegmentXmlRecord`]s (`Sealed`/`Failed`, distinct from video
//!    `FileClosed`). [`SessionCaptureOptions`] freezes the one options value for
//!    a session; [`recover_temp_xml`]/[`salvage_temp_xml_bytes`] handle crash
//!    leftovers. It performs no network I/O, reads no clock (all ticks are
//!    caller supplied) and is not yet wired to the backend store or transport
//!    actor. See the crate README for the full lifecycle, temp-retention and
//!    accounting contracts.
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

mod auth;
mod backoff;
mod config;
mod event;
mod md5;
mod message;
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
    RecoveryError, SalvagedXml, TempRecoveryOutcome, recover_temp_xml, salvage_temp_xml_bytes,
};
pub use row::{
    RowSkip, XmlFlags, XmlHeader, XmlRow, XmlRowKind, render_document,
};
pub use segment::{
    CoordinatorError, DEFAULT_BUFFER_MAX_BYTES, DEFAULT_BUFFER_MAX_ROWS,
    DEFAULT_DEDUP_MAX_ENTRIES, DEFAULT_FLUSH_INTERVAL_MS, DEFAULT_FLUSH_ROW_LIMIT,
    DEFAULT_REPLAY_WINDOW_MS, DEFAULT_SYNC_INTERVAL_MS, DanmakuSegmentCoordinator,
    EventDisposition, EventReport, SegmentOpen, SegmentOpened, SegmentXmlFailure,
    SegmentXmlRecord, SegmentXmlState, SessionCaptureOptions, SessionStats, SessionSummary,
    TEMP_XML_DIR_NAME, temp_xml_path_for, xml_path_for_video,
};
pub use stats::{
    DEFAULT_MAX_UNIQUE_UIDS_PER_KIND, KindCounts, UniqueUidCounts, UniqueUidTracker,
};
pub use token::{DanmuToken, TokenSource};
