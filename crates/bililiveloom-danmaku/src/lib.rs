// BiliLiveLoom danmaku engine — independent implementation.
//
// Protocol, message and XML concepts are derived from biliup's danmaku crate
// (https://github.com/biliup/biliup, crates/danmaku/src/protocols/bilibili.rs and
// crates/danmaku/src/output/xml.rs), which is dual-licensed MIT OR Apache-2.0.
// No source code is copied verbatim; see docs/THIRD_PARTY.md for attribution.
// This crate is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Independent Bilibili live danmaku recording engine.
//!
//! The crate connects anonymously to a public Bilibili live room's danmaku
//! WebSocket, records text chat (`DANMU_MSG`) as a DanmakuFactory-compatible
//! XML document, reconnects with bounded exponential backoff, and stops
//! cleanly. It is a blocking, single-background-thread engine with no
//! dependency on FFmpeg or the video recording pipeline.
//!
//! # Lifecycle
//!
//! 1. [`RecorderConfig`] selects the room, display name, output target
//!    (directory or file), optional retry/backoff policy and optional
//!    caller-supplied identity/token. Anonymous public-room mode is the
//!    default.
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
//! # Bilibili protocol
//!
//! The client authenticates with `protover: 2`, which makes the server send
//! zlib-compressed JSON notification packets. Brotli (`protover: 3`) is
//! intentionally not requested: it would add a heavy dependency without
//! improving the recorded text chat. Frame, packet, nesting, packet-count
//! and decompressed-size limits bound memory and CPU even for hostile input.
//! See [`protocol`] for the framing layer and constants.
//!
//! Bilibili's WebSocket now closes a connection whose auth packet carries an
//! empty `key`. In anonymous mode (empty token) the worker therefore fetches an
//! anonymous token for each connection attempt from the public `getDanmuInfo`
//! endpoint using WBI request signing, over public HTTPS endpoints and without
//! any cookies. After authentication a heartbeat is sent immediately and then
//! every `timeouts.heartbeat`; some server edges only deliver notifications
//! after the first heartbeat.
//!
//! # Anonymous mode and future authentication
//!
//! The crate never reads cookies, keychains, browser data or environment
//! credentials. [`DanmakuIdentity::default`] is `uid = 0` with an empty token.
//! That empty token triggers the anonymous token fetch described above. A
//! caller can bypass the fetch by supplying an already obtained token (a
//! pre-fetched anonymous token, or one from a future, explicitly authorized
//! login flow) via [`DanmakuIdentity::authenticated`] and
//! [`RecorderConfig::with_identity`]. Tokens are included only in auth
//! requests and are redacted from `Debug` output. No logged-in token
//! acquisition is implemented.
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

mod backoff;
mod config;
mod md5;
mod message;
pub mod protocol;
mod recorder;
mod token;
mod ws;
mod xml;

pub use config::{
    ConfigError, DanmakuIdentity, DEFAULT_WS_ENDPOINT, OutputTarget, RecorderConfig, RetryPolicy,
    Timeouts,
};
pub use message::DanmakuMessage;
pub use protocol::{DecodeLimits, Packet, ProtocolError};
pub use recorder::{
    DisconnectReason, Error, Recorder, RecorderEvent, RecorderOutcome, StopReason,
};
