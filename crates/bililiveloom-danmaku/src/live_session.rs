// BiliLiveLoom danmaku engine — independent implementation.
//
// Live connection lifecycle, token/host refresh and full-content event pumping
// follow docs/phase0-danmaku-binding.md §6.1 (transport/parser split) and §9
// (R1 reconnect semantics). This file is part of BiliLiveLoom and is licensed
// GPL-3.0-or-later.

//! Live full-content danmaku transport session for one Bilibili room.
//!
//! [`DanmakuLiveSession`] is the transport/parser layer from the phase-0 design:
//! it owns one root WebSocket at a time, fetches a room token (and the server's
//! advertised hosts) for connection attempts, parses **every** notification
//! through [`crate::parse_notification`], and delivers each normalized
//! [`DanmakuEvent`] to a caller-supplied sink. It never owns a path, an XML
//! writer or a segment; segment lifecycle stays in
//! [`crate::DanmakuSegmentActor`]/[`crate::DanmakuSegmentCoordinator`].
//!
//! # Threading model
//!
//! [`DanmakuLiveSession::start`] spawns one dedicated worker thread and returns
//! immediately. The blocking TLS/WebSocket I/O and the sink calls happen only on
//! that thread. A sink that bridges into [`crate::DanmakuSegmentActor`] should
//! use its fire-and-forget [`crate::DanmakuSegmentActor::enqueue_event`]:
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
//!     DanmakuCaptureOptions { chat: true, ..Default::default() },
//! );
//! let actor = Arc::new(DanmakuSegmentActor::spawn(options.clone())?);
//! let actor_for_events = Arc::clone(&actor);
//! let session = DanmakuLiveSession::start(
//!     LiveSessionConfig::new(options),
//!     move |event| {
//!         // Non-blocking: queue order is the actor's ingress order.
//!         let _ = actor_for_events.enqueue_event(event);
//!     },
//! )?;
//! // ... supervisor opens/closes segments on the same actor ...
//! session.stop();
//! let outcome = session.join();
//! # let _ = (actor, outcome);
//! # Ok(())
//! # }
//! ```
//!
//! `enqueue_event` only pushes onto the actor queue, so the transport thread
//! does not wait for the coordinator's disk I/O. The actor still needs the
//! backend to enqueue transport events and supervisor commands in the intended
//! order (see [`crate::DanmakuSegmentActor`]); the live session provides no
//! segment API and never opens a socket because a segment changed.
//!
//! Every event is stamped with:
//!
//! * `recv_tick_ms` — [`host_tick_ms`], the crate's process-wide monotonic
//!   millisecond clock. The supervisor must use the same function for
//!   `SegmentOpen::opened_tick_ms` and for close/`tick` commands, otherwise
//!   `p[0]`/`ts` offsets are computed against different time bases. The tick is
//!   sampled when the WebSocket binary message is read; all notifications in
//!   one message share it.
//! * `recv_unix_ms` — wall-clock Unix milliseconds sampled with the tick.
//! * `transport_epoch` — increments on every successfully authenticated
//!   connection (1 for the first connection, 2 after the first reconnect, ...).
//! * `transport_seq` — 1-based sequence of the notification within its
//!   connection epoch; it counts every `OP_NOTIFICATION` body processed
//!   (including ignored/unsupported/malformed ones), not only delivered events.
//! * `raw` — bounded raw JSON from the parser when `content.raw` is enabled,
//!   using the same `raw_max_bytes` bound as the coordinator.
//!
//! # Reconnect and authentication semantics
//!
//! * Only **one** active WebSocket exists at a time. After a failure the
//!   worker waits with bounded exponential backoff and retries; a successful
//!   authentication resets the backoff. The retry budget counts consecutive
//!   failed attempt cycles. Exhaustion ends the session with
//!   [`LiveStopReason::RetriesExhausted`] and the last
//!   [`LiveDisconnectReason`]; it is not reported as a normal stop.
//! * Each attempt (when no caller-supplied token is used) fetches a fresh
//!   `getDanmuInfo` token and its advertised host list. The WBI mixin key is
//!   cached by [`TokenSource`]; tokens are never cached. Advertised hosts are
//!   preferred and rotated across attempts; the configured endpoint list is the
//!   fallback when the API does not advertise a host. `host_list` changes take
//!   effect on the next attempt without starting a new session.
//! * A caller-supplied [`DanmakuIdentity`] with a token skips token/host fetch
//!   and is used as-is for every attempt (the caller owns its refresh). When
//!   both a token and `credentials` are configured, the token takes precedence
//!   and the credentials are never sent.
//! * Without a caller token and with `credentials`, the authenticated token is
//!   fetched with the account cookie; the uid, token and (session-stable) buvid
//!   go into the WebSocket auth body. If authenticated token acquisition fails
//!   the attempt falls back to the anonymous token flow when
//!   `anonymous_fallback` is enabled, and the auth mode becomes
//!   [`LiveAuthMode::Degraded`] from then on.
//! * **Per-attempt credential re-lease:** an optional
//!   [`LiveCredentialRefresher`] (see
//!   [`LiveSessionConfig::with_credential_refresher`]) is called at the start
//!   of every attempt while the session is still authenticated and uses
//!   configured account credentials. Fresh credentials for the **same
//!   account uid** replace the cookie for that attempt's token fetch and auth
//!   body; credentials for another uid are rejected (the account is never
//!   switched mid-session). If the refresher returns `None` (or credentials
//!   for another uid) the session degrades like a token failure: with
//!   `anonymous_fallback` it switches to [`LiveAuthMode::Degraded`] and fetches
//!   an anonymous token for this attempt; without it the attempt fails under
//!   the retry policy. The refresher is never called when a caller token is
//!   configured, when no credentials were configured, or after degradation.
//!   The reason for the first degrade is exposed as
//!   [`LiveSessionStatus::auth_degrade_reason`] /
//!   [`LiveSessionOutcome::auth_degrade_reason`] and is sticky.
//! * **WebSocket auth-failure degradation:** if an attempt used an account
//!   token fetched from `credentials` and Bilibili rejects it — a non-zero
//!   `AUTH_REPLY` code, or the attempt ends after the auth packet was sent but
//!   before any `AUTH_REPLY` (WebSocket close, bare TCP EOF, auth timeout,
//!   malformed reply, protocol error) — while `anonymous_fallback` is enabled,
//!   the session switches to [`LiveAuthMode::Degraded`] and immediately makes
//!   one anonymous retry (fetching an anonymous token). Bilibili commonly
//!   closes the socket instead of replying when it rejects a token, so both
//!   forms count as an auth failure here. This transition happens once and does
//!   not consume the retry budget. A close/EOF after a successful `AUTH_REPLY`
//!   is a normal post-connect drop and reconnects as before. A failure of a
//!   caller-supplied token, an anonymous attempt, or with `anonymous_fallback`
//!   disabled is a normal attempt failure (subject to the retry budget).
//! * The `buvid` is chosen once per session (the credentials' buvid3 when
//!   credentials are used, otherwise a caller-supplied value, otherwise one
//!   locally generated value) and reused on every attempt and auth body. It is
//!   never regenerated per reconnect, and a refreshed credential's `buvid3` is
//!   not adopted mid-session (the token request uses the refreshed cookie, the
//!   WebSocket auth body keeps the session `buvid`).
//! * The cookie is placed only on the `getDanmuInfo` request; the WebSocket
//!   upgrade request carries no Cookie header. Tokens and cookies are not
//!   included in status/outcome errors and are redacted from `Debug`.
//!
//! # Cancellation
//!
//! [`DanmakuLiveSession::stop`] sets a flag, wakes the backoff wait and shuts
//! down the current TCP socket so TLS/WebSocket handshakes and reads return
//! promptly. `stop()` itself never blocks. A session stopped while connecting
//! or connected ends promptly and is reported as [`LiveStopReason::Requested`].
//! Two blocking steps remain outside that wake-up: the operating system's DNS
//! lookup and an in-flight token HTTP request. The crate imposes no deadline or
//! cancellation on `ToSocketAddrs`, and the HTTP client is bounded by
//! `timeouts.connect`/`timeouts.handshake` but is not cancelled by `stop()`;
//! `join()`/`Drop` may wait for those calls to return. See [`Timeouts`].
//!
//! # Counters and capture options
//!
//! The session takes the frozen [`SessionCaptureOptions`] used by the
//! coordinator. It uses `room_id` for the API/auth packet and derives raw
//! retention from `content.raw`/`raw_max_bytes`; the remaining options are the
//! coordinator's. The transport does not filter kinds: every parsed event
//! (including `Interact`, `RoomStatus` and `RoomStats`, which have no XML row)
//! is delivered, and the coordinator counts disabled/non-recordable kinds. The
//! parser's ignored (`COMBO_SEND`, `SUPER_CHAT_MESSAGE_JPN`), unsupported and
//! malformed notification counts are exposed separately in
//! [`LiveSessionStats`].
//!
//! [`Timeouts`]: crate::Timeouts

use crate::auth::generate_buvid3;
use crate::backoff::ReconnectBackoff;
use crate::config::{
    ConfigError, DanmakuIdentity, RetryPolicy, Timeouts, DEFAULT_WS_ENDPOINT,
};
use crate::event::{
    DanmakuEvent, NotificationOutcome, RawRetention, ReceiveStamp, parse_notification,
};
use crate::protocol::{self, DecodeLimits};
use crate::segment::SessionCaptureOptions;
use crate::token::{DANMU_INFO_URL, NAV_URL, TokenSource};
use crate::ws::{self, Endpoint, WsError, WsEvent, WsLimits, WsStream};
use crate::auth::DanmakuCredentials;
use chrono::Utc;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Socket read poll interval while connected. Stop requests normally wake a
/// blocked read earlier via a socket shutdown; this is the upper bound on how
/// long an idle read can delay heartbeat/timer checks.
const LIVE_READ_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Process-wide monotonic host tick in milliseconds.
///
/// This is the crate's single host time base for live events. [`DanmakuEvent`]
/// `recv_tick_ms` values produced by [`DanmakuLiveSession`] come from this
/// function, and the supervisor must use the same function for
/// [`crate::SegmentOpen::opened_tick_ms`], accept/reject/tick commands and
/// [`crate::DanmakuSegmentActor::tick`]. The origin is the first call in the
/// process (so the first value can be `0`); values are non-decreasing and do
/// not follow wall-clock changes. The coordinator and segment writer do not
/// call it; only the live transport and the future supervisor/deadline code
/// should.
pub fn host_tick_ms() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    u64::try_from(origin.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Lifecycle state exposed by [`DanmakuLiveSession::status`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveSessionState {
    /// No connection has been attempted yet or the first attempt is in
    /// progress. This is the only state before the first failed attempt.
    Connecting,
    /// The WebSocket authenticated and notifications are being received.
    Connected,
    /// At least one attempt or connection has failed. The session is waiting
    /// to retry, or a retry attempt is in progress.
    Reconnecting,
    /// The worker ended (normal stop, retry exhaustion or panic).
    Stopped,
}

/// Effective authentication mode of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveAuthMode {
    /// Anonymous flow: an anonymous token fetched from `getDanmuInfo` (or a
    /// caller-supplied anonymous token) and `uid = 0`.
    Anonymous,
    /// An account credential/token is in use: either `credentials` were
    /// configured (authenticated token fetch, account uid) or a caller-supplied
    /// token identity had a non-zero uid.
    Authenticated,
    /// Account credentials were configured but the session fell back to the
    /// anonymous flow (token-acquisition fallback or WebSocket `AuthRejected`).
    /// The session never returns to `Authenticated` once degraded.
    Degraded,
}

/// Why a credentials-backed session degraded to the anonymous flow.
///
/// Fixed, non-secret categories; no cookie, token or account data is ever part
/// of the value or its `Debug`. The first reason recorded in a session is kept
/// for the whole session ([`LiveAuthMode::Degraded`] is never left).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveAuthDegradeReason {
    /// Account credentials could not be re-leased for a connection attempt: the
    /// [`LiveCredentialRefresher`] returned `None` (or panicked) or returned
    /// credentials for a uid other than the session's original lease.
    CredentialUnavailable,
    /// Authenticated token acquisition (`nav`/`getDanmuInfo`) failed.
    TokenFetchFailed,
    /// Bilibili rejected the account token: a non-zero `AUTH_REPLY` code, or the
    /// attempt ended after the auth packet was sent but before any `AUTH_REPLY`
    /// arrived (the server commonly closes the socket on rejection).
    AuthRejected,
}

/// Host-supplied hook that re-resolves account credentials for one connection
/// attempt of a live session.
///
/// The transport calls the closure at the start of every attempt while the
/// session is still [`LiveAuthMode::Authenticated`], a caller-supplied token is
/// not configured and [`LiveSessionConfig::credentials`] is `Some`. It is never
/// called otherwise (in particular never after degradation). The closure runs
/// synchronously on the transport worker and should be quick: no UI work, no
/// persistence and at most a bounded local read. Returning `None` (or panicking)
/// marks the credentials unavailable and fails closed: with anonymous fallback
/// the session degrades to anonymous, without it the attempt fails.
///
/// `Debug` prints `<callback>`; credential material is never formatted.
#[derive(Clone)]
pub struct LiveCredentialRefresher {
    refresh: Arc<dyn Fn() -> Option<DanmakuCredentials> + Send + Sync>,
}

impl LiveCredentialRefresher {
    /// Wrap a refresh closure.
    pub fn new<F>(refresh: F) -> Self
    where
        F: Fn() -> Option<DanmakuCredentials> + Send + Sync + 'static,
    {
        Self {
            refresh: Arc::new(refresh),
        }
    }

    fn refresh(&self) -> Option<DanmakuCredentials> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.refresh)()))
            .ok()
            .flatten()
    }
}

impl fmt::Debug for LiveCredentialRefresher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<callback>")
    }
}

/// Why an attempt or a connected socket ended. Messages never include tokens,
/// cookies or credential values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveDisconnectReason {
    /// TCP/TLS/WebSocket connect or upgrade failed, or a socket read/write
    /// failed.
    Connection(String),
    /// Token acquisition (`nav`/`getDanmuInfo`) failed. The message includes
    /// the API/HTTP error but never a token or cookie value.
    Token(String),
    /// Bilibili answered the auth packet with a non-zero code.
    AuthRejected {
        /// Numeric `code` from the auth reply.
        code: i64,
    },
    /// Malformed WebSocket framing or Bilibili packet decoding. The connection
    /// is dropped so a desynchronised stream cannot be interpreted further.
    Protocol(String),
    /// The peer closed the connection (WebSocket close frame or transport EOF).
    UpstreamClosed,
    /// No inbound message arrived within `timeouts.idle`.
    IdleTimeout,
    /// Internal worker failure (a panic while joining).
    Internal(String),
}

impl fmt::Display for LiveDisconnectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(message) => write!(f, "connection error: {message}"),
            Self::Token(message) => write!(f, "token error: {message}"),
            Self::AuthRejected { code } => {
                write!(f, "Bilibili authentication was rejected with code {code}")
            }
            Self::Protocol(message) => write!(f, "protocol error: {message}"),
            Self::UpstreamClosed => f.write_str("connection closed by the server"),
            Self::IdleTimeout => f.write_str("no data received before the idle timeout"),
            Self::Internal(message) => write!(f, "internal error: {message}"),
        }
    }
}

impl std::error::Error for LiveDisconnectReason {}

/// Why the live session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveStopReason {
    /// [`DanmakuLiveSession::stop`] was called (or the handle was dropped).
    Requested,
    /// The retry budget was exhausted; `last_error` carries the failure.
    RetriesExhausted,
    /// The worker thread panicked (see `last_error`).
    Fatal,
}

/// Counters for one live session. All counters are cumulative over the session
/// (they survive reconnects and are not reset by a new transport epoch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LiveSessionStats {
    /// Attempt cycles started. Each cycle acquires (or reuses) a token, chooses
    /// an endpoint and makes at most one connection attempt. A one-time
    /// anonymous degradation retry is its own cycle and increments this counter.
    pub attempts: u32,
    /// WebSocket connections that completed authentication.
    pub successful_connections: u32,
    /// Successful connections after the first. Reconnecting never starts a new
    /// session or resets counters.
    pub reconnects: u32,
    /// Epoch of the current/last successful connection; `0` before the first.
    /// This is the `transport_epoch` stamped on events.
    pub transport_epoch: u32,
    /// `OP_NOTIFICATION` bodies processed. Equals `events_delivered +
    /// events_ignored + events_unsupported + events_malformed`.
    pub notifications: u64,
    /// Normalized [`DanmakuEvent`]s delivered to the sink. Includes all kinds,
    /// including those with no XML row.
    pub events_delivered: u64,
    /// Notifications classified as a recognized ignored duplicate/aggregate
    /// (`COMBO_SEND`, `SUPER_CHAT_MESSAGE_JPN`).
    pub events_ignored: u64,
    /// Notifications for commands this crate does not parse.
    pub events_unsupported: u64,
    /// Notifications with invalid structure/JSON/null body.
    pub events_malformed: u64,
    /// Notifications for which raw retention was enabled but at least one raw
    /// string was omitted because it exceeded the byte bound.
    pub raw_omitted: u64,
    /// Heartbeat packets successfully sent, including the immediate one after
    /// authentication.
    pub heartbeats_sent: u64,
}

/// Point-in-time snapshot returned by [`DanmakuLiveSession::status`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSessionStatus {
    /// Bilibili room id.
    pub room_id: u64,
    /// Current lifecycle state.
    pub state: LiveSessionState,
    /// Effective authentication mode of the session. Changes to `Degraded` on
    /// a fallback and stays there.
    pub auth_mode: LiveAuthMode,
    /// Why the session first degraded to anonymous; `None` while it has not
    /// degraded. Sticky for the session; fixed non-secret category.
    pub auth_degrade_reason: Option<LiveAuthDegradeReason>,
    /// Endpoint (raw `wss://` URL) of the current/last attempt, when one was
    /// chosen. `None` while a token is being fetched or before the first
    /// endpoint choice.
    pub endpoint: Option<String>,
    /// Most recent attempt/connection error. Cleared by a successful
    /// authentication; retained through backoff waits.
    pub last_error: Option<LiveDisconnectReason>,
    /// Cumulative counters.
    pub stats: LiveSessionStats,
}

/// Final result of a live session, returned by [`DanmakuLiveSession::join`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSessionOutcome {
    /// Room id from the configuration.
    pub room_id: u64,
    /// Why the session ended.
    pub stop_reason: LiveStopReason,
    /// Final authentication mode (may be `Degraded`).
    pub auth_mode: LiveAuthMode,
    /// Why the session first degraded to anonymous; `None` if it never did.
    pub auth_degrade_reason: Option<LiveAuthDegradeReason>,
    /// Final cumulative counters.
    pub stats: LiveSessionStats,
    /// Last error for `RetriesExhausted`/`Fatal`; `None` for a requested stop.
    pub last_error: Option<LiveDisconnectReason>,
}

/// Failure to create a live session (configuration or thread setup). The
/// returned error never contains a token or cookie value.
#[derive(Debug)]
pub enum LiveSessionError {
    /// The configuration was rejected by [`LiveSessionConfig::validate`].
    Config(ConfigError),
    /// Thread creation failed; `context` names the operation.
    Io {
        /// What failed.
        context: &'static str,
        /// Underlying OS error.
        source: io::Error,
    },
}

impl fmt::Display for LiveSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => write!(f, "invalid danmaku live session configuration: {error}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for LiveSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Io { source, .. } => Some(source),
        }
    }
}

impl From<ConfigError> for LiveSessionError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

/// Configuration for one [`DanmakuLiveSession`].
///
/// `capture` is the same frozen [`SessionCaptureOptions`] used by the
/// [`crate::DanmakuSegmentCoordinator`]/[`crate::DanmakuSegmentActor`]. The
/// transport reads `room_id` for `getDanmuInfo` and the auth packet and derives
/// raw retention from `content.raw`/`raw_max_bytes`; the coordinator uses the
/// remaining fields. A live session never writes XML or opens files.
///
/// The default is an anonymous public-room session using the production
/// Bilibili API endpoints and `wss://broadcastlv.chat.bilibili.com/sub` as the
/// fallback endpoint. [`DanmakuCredentials`] and any token identity are
/// redacted from `Debug`.
#[derive(Debug, Clone)]
pub struct LiveSessionConfig {
    /// Frozen session/capture options (room id, content flags, raw bound). The
    /// coordinator's buffer/dedup/timer fields are not used by the transport.
    pub capture: SessionCaptureOptions,
    /// Reconnect backoff and retry budget.
    pub retry: RetryPolicy,
    /// Connection, handshake, heartbeat and idle timeouts.
    pub timeouts: Timeouts,
    /// Fallback `wss://` endpoints used when `getDanmuInfo` advertises no host
    /// (or when a caller-supplied token skips `getDanmuInfo`). Must contain at
    /// least one endpoint.
    pub endpoints: Vec<String>,
    /// Optional caller-supplied identity/token. A non-empty token skips all
    /// token HTTP requests and is used on every attempt; the caller owns its
    /// refresh. With an empty token, the session fetches tokens itself.
    pub identity: DanmakuIdentity,
    /// Optional in-memory account cookie for authenticated token acquisition.
    /// Used only when `identity.token` is empty. Never logged or persisted;
    /// only the `getDanmuInfo` request and derived uid/buvid use it.
    pub credentials: Option<DanmakuCredentials>,
    /// If `true` (default), a failed authenticated token acquisition, a
    /// WebSocket `AuthRejected` reply, or an attempt that closes/EOFs/times
    /// out/fails after its auth packet was sent but before any `AUTH_REPLY` for
    /// a credentials-fetched token falls back to anonymous once. Set to `false`
    /// to surface the failure under the retry policy instead.
    pub anonymous_fallback: bool,
    /// Optional per-attempt credential refresher. Called at the start of every
    /// attempt while the session is authenticated, uses `credentials` and has
    /// no caller-supplied token. Without a refresher the configured
    /// `credentials` are reused on every attempt.
    pub credential_refresher: Option<LiveCredentialRefresher>,
    nav_url: String,
    danmu_info_url: String,
}

impl LiveSessionConfig {
    /// Anonymous public-room configuration for `capture`, with the default
    /// retry/timeout/endpoint settings. Network I/O starts only at
    /// [`DanmakuLiveSession::start`].
    pub fn new(capture: SessionCaptureOptions) -> Self {
        Self {
            capture,
            retry: RetryPolicy::default(),
            timeouts: Timeouts::default(),
            endpoints: vec![DEFAULT_WS_ENDPOINT.to_string()],
            identity: DanmakuIdentity::default(),
            credentials: None,
            anonymous_fallback: true,
            credential_refresher: None,
            nav_url: NAV_URL.to_string(),
            danmu_info_url: DANMU_INFO_URL.to_string(),
        }
    }

    /// Replace the retry/backoff policy.
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Replace the network timeouts.
    pub fn with_timeouts(mut self, timeouts: Timeouts) -> Self {
        self.timeouts = timeouts;
        self
    }

    /// Replace the fallback endpoint list. Endpoints must be `wss://` URLs.
    pub fn with_endpoints<I, S>(mut self, endpoints: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.endpoints = endpoints.into_iter().map(Into::into).collect();
        self
    }

    /// Supply a caller-managed identity/token. A non-empty token takes
    /// precedence over `credentials` and is never refreshed by this crate.
    pub fn with_identity(mut self, identity: DanmakuIdentity) -> Self {
        self.identity = identity;
        self
    }

    /// Supply in-memory account credentials for authenticated token
    /// acquisition. Ignored when `identity.token` is non-empty.
    pub fn with_credentials(mut self, credentials: DanmakuCredentials) -> Self {
        self.credentials = Some(credentials);
        self
    }

    /// Enable or disable the one-time anonymous fallback. Defaults to enabled.
    pub fn with_anonymous_fallback(mut self, enabled: bool) -> Self {
        self.anonymous_fallback = enabled;
        self
    }

    /// Supply a hook that re-leases account credentials at the start of every
    /// connection attempt. It is only called while the session is still
    /// authenticated, has configured `credentials` and no caller-supplied
    /// token. Fresh credentials must be for the same uid as `credentials`;
    /// otherwise the credentials are treated as unavailable and the session
    /// degrades (or fails with `anonymous_fallback` disabled). The session's
    /// buvid stays the one chosen at start.
    pub fn with_credential_refresher(mut self, refresher: LiveCredentialRefresher) -> Self {
        self.credential_refresher = Some(refresher);
        self
    }

    /// Replace the token API URLs (crate-internal test hook). Production code
    /// uses the fixed Bilibili `nav`/`getDanmuInfo` endpoints.
    #[cfg(test)]
    pub(crate) fn with_api_urls(
        mut self,
        nav_url: impl Into<String>,
        danmu_info_url: impl Into<String>,
    ) -> Self {
        self.nav_url = nav_url.into();
        self.danmu_info_url = danmu_info_url.into();
        self
    }

    /// Validate everything that can be checked without network or disk I/O.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.capture.room_id == 0 {
            return Err(ConfigError::new("room_id must be greater than zero"));
        }
        self.retry.validate()?;
        self.timeouts.validate()?;
        if self.endpoints.is_empty() {
            return Err(ConfigError::new(
                "endpoints must contain at least one wss:// URL",
            ));
        }
        for endpoint in &self.endpoints {
            Endpoint::parse(endpoint).map_err(ConfigError::new)?;
        }
        if self.identity.uid != 0 && self.identity.token.is_empty() {
            return Err(ConfigError::new(
                "identity.token must not be empty when identity.uid is non-zero",
            ));
        }
        Ok(())
    }
}

/// Handle to a running live transport session.
///
/// Dropping the handle calls [`Self::stop`] and joins the worker thread, so the
/// session and its socket are closed before the handle disappears. An in-flight
/// token HTTP request or OS DNS lookup can delay the join; see the module
/// documentation. `stop()` itself is non-blocking.
pub struct DanmakuLiveSession {
    shared: Arc<LiveShared>,
    thread: Option<JoinHandle<LiveSessionOutcome>>,
    room_id: u64,
}

impl fmt::Debug for DanmakuLiveSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = self.shared.status();
        f.debug_struct("DanmakuLiveSession")
            .field("room_id", &self.room_id)
            .field("state", &status.state)
            .field("auth_mode", &status.auth_mode)
            .field("running", &self.is_running())
            .finish()
    }
}

type EventSink = Box<dyn FnMut(DanmakuEvent) + Send>;
type TlsStream = StreamOwned<ClientConnection, TcpStream>;
type SessionWs = WsStream<TlsStream>;

impl DanmakuLiveSession {
    /// Start a live session and deliver every normalized [`DanmakuEvent`] to
    /// `on_event` on the worker thread.
    ///
    /// The callback runs synchronously on the transport worker, so it must be
    /// quick and must not block on long work. A panic in the callback is
    /// contained and does not stop the session. To feed the coordinator, call
    /// [`crate::DanmakuSegmentActor::enqueue_event`] from the callback.
    ///
    /// Returning from this function means the worker thread is running, not
    /// that a connection is established; observe [`Self::status`] or
    /// [`Self::join`].
    pub fn start<F>(
        config: LiveSessionConfig,
        on_event: F,
    ) -> Result<Self, LiveSessionError>
    where
        F: FnMut(DanmakuEvent) + Send + 'static,
    {
        Self::start_inner(config, on_event, default_tls_config())
    }

    /// Start a live session and return an event receiver.
    ///
    /// This is a convenience wrapper around [`Self::start`] using an unbounded
    /// `std::sync::mpsc` channel. A consumer that falls behind grows the queue;
    /// use [`Self::start`] with an actor sink when bounded handoff matters.
    /// Dropping the receiver does not stop the session.
    pub fn start_with_channel(
        config: LiveSessionConfig,
    ) -> Result<(Self, Receiver<DanmakuEvent>), LiveSessionError> {
        Self::start_with_channel_inner(config, default_tls_config())
    }

    fn start_with_channel_inner(
        config: LiveSessionConfig,
        tls: Arc<ClientConfig>,
    ) -> Result<(Self, Receiver<DanmakuEvent>), LiveSessionError> {
        let (sender, receiver) = mpsc::channel();
        let session = Self::start_inner(
            config,
            move |event| {
                let _ = sender.send(event);
            },
            tls,
        )?;
        Ok((session, receiver))
    }

    fn start_inner<F>(
        config: LiveSessionConfig,
        on_event: F,
        tls: Arc<ClientConfig>,
    ) -> Result<Self, LiveSessionError>
    where
        F: FnMut(DanmakuEvent) + Send + 'static,
    {
        config.validate()?;
        let room_id = config.capture.room_id;
        let auth_mode = initial_auth_mode(&config);
        let session_buvid = choose_session_buvid(&config);
        let shared = Arc::new(LiveShared::new(room_id, auth_mode));
        let worker_shared = Arc::clone(&shared);
        let sink: EventSink = Box::new(on_event);
        let handle = thread::Builder::new()
            .name(format!("bililiveloom-danmaku-live-{room_id}"))
            .spawn(move || {
                LiveWorker::new(
                    config,
                    worker_shared,
                    sink,
                    tls,
                    session_buvid,
                    auth_mode,
                )
                .run()
            })
            .map_err(|source| LiveSessionError::Io {
                context: "spawn danmaku live session thread",
                source,
            })?;
        Ok(Self {
            shared,
            thread: Some(handle),
            room_id,
        })
    }

    /// Ask the worker to stop. Non-blocking: sets the stop flag, wakes a
    /// backoff wait and shuts down the current socket. Call [`Self::join`] to
    /// wait for the worker to end.
    pub fn stop(&self) {
        self.shared.request_stop();
    }

    /// Stop the session and wait for the worker to finish, returning its
    /// outcome. This calls [`Self::stop`] first and is idempotent from the
    /// caller's perspective (the handle is consumed).
    pub fn join(mut self) -> LiveSessionOutcome {
        self.stop();
        match self.thread.take() {
            Some(handle) => match handle.join() {
                Ok(outcome) => outcome,
                Err(_) => self.panic_outcome(),
            },
            None => self.panic_outcome(),
        }
    }

    fn panic_outcome(&self) -> LiveSessionOutcome {
        let error = LiveDisconnectReason::Internal(
            "danmaku live session worker thread panicked".to_owned(),
        );
        let mut status = self.shared.lock_status();
        status.state = LiveSessionState::Stopped;
        status.last_error = Some(error.clone());
        let auth_mode = status.auth_mode;
        let auth_degrade_reason = status.auth_degrade_reason;
        let stats = status.stats;
        drop(status);
        LiveSessionOutcome {
            room_id: self.room_id,
            stop_reason: LiveStopReason::Fatal,
            auth_mode,
            auth_degrade_reason,
            stats,
            last_error: Some(error),
        }
    }

    /// Point-in-time lifecycle/auth/error/counter snapshot. Never blocks on
    /// network or disk I/O.
    pub fn status(&self) -> LiveSessionStatus {
        self.shared.status()
    }

    /// Shortcut for `self.status().stats`.
    pub fn stats(&self) -> LiveSessionStats {
        self.shared.status().stats
    }

    /// Current authentication mode.
    pub fn auth_mode(&self) -> LiveAuthMode {
        self.shared.status().auth_mode
    }

    /// `true` while the worker thread has not finished.
    pub fn is_running(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    /// `true` after a successful WebSocket authentication and before the
    /// session ends. Prefer [`Self::status`] for a consistent state/counter
    /// snapshot.
    pub fn is_connected(&self) -> bool {
        self.shared.status().state == LiveSessionState::Connected
    }

    /// Whether a stop has been requested.
    pub fn is_stop_requested(&self) -> bool {
        self.shared.is_stopped()
    }

    /// The configured room id.
    pub fn room_id(&self) -> u64 {
        self.room_id
    }
}

impl Drop for DanmakuLiveSession {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[allow(deprecated)]
fn default_tls_config() -> Arc<ClientConfig> {
    #[allow(deprecated)]
    let roots = {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        roots
    };
    Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

#[cfg(test)]
#[allow(deprecated)]
fn tls_config_with_roots(roots: RootCertStore) -> Arc<ClientConfig> {
    Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

fn initial_auth_mode(config: &LiveSessionConfig) -> LiveAuthMode {
    if !config.identity.token.is_empty() {
        if config.identity.uid != 0 {
            LiveAuthMode::Authenticated
        } else {
            LiveAuthMode::Anonymous
        }
    } else if config.credentials.is_some() {
        LiveAuthMode::Authenticated
    } else {
        LiveAuthMode::Anonymous
    }
}

/// Pick the buvid once for the whole session. Precedence: with credentials and
/// no caller token, the credentials' buvid3 (account value or its generated
/// fallback, matching the `getDanmuInfo` Cookie); otherwise a caller-supplied
/// buvid; otherwise a locally generated value. It is reused on every attempt so
/// a reconnect cannot look like a new device.
fn choose_session_buvid(config: &LiveSessionConfig) -> String {
    if config.identity.token.is_empty() {
        if let Some(credentials) = config.credentials.as_ref() {
            return credentials.request_buvid3();
        }
    }
    if !config.identity.buvid.is_empty() {
        return config.identity.buvid.clone();
    }
    generate_buvid3()
}

/// Shared stop path and status state between the public handle and the worker.
struct LiveShared {
    stop: AtomicBool,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
    socket: Mutex<Option<TcpStream>>,
    status: Mutex<LiveSessionStatus>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl LiveShared {
    fn new(room_id: u64, auth_mode: LiveAuthMode) -> Self {
        Self {
            stop: AtomicBool::new(false),
            wait_lock: Mutex::new(()),
            wait_cv: Condvar::new(),
            socket: Mutex::new(None),
            status: Mutex::new(LiveSessionStatus {
                room_id,
                state: LiveSessionState::Connecting,
                auth_mode,
                auth_degrade_reason: None,
                endpoint: None,
                last_error: None,
                stats: LiveSessionStats::default(),
            }),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn lock_status(&self) -> MutexGuard<'_, LiveSessionStatus> {
        lock(&self.status)
    }

    fn status(&self) -> LiveSessionStatus {
        self.lock_status().clone()
    }

    fn update(&self, mutate: impl FnOnce(&mut LiveSessionStatus)) {
        let mut status = self.lock_status();
        mutate(&mut status);
    }

    /// Request a stop. Safe to call repeatedly and from any thread; never
    /// blocks on I/O. Wakes a worker in backoff and shuts down the current
    /// socket so a blocked read/write/connect returns promptly.
    fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            let _guard = lock(&self.wait_lock);
            self.wait_cv.notify_all();
        }
        let socket = lock(&self.socket);
        if let Some(socket) = socket.as_ref() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    /// Wait up to `duration`; returns `true` if a stop was requested.
    fn wait(&self, duration: Duration) -> bool {
        let guard = lock(&self.wait_lock);
        if self.is_stopped() {
            return true;
        }
        let _ = self
            .wait_cv
            .wait_timeout_while(guard, duration, |_| !self.is_stopped())
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.is_stopped()
    }

    /// Publish a clone of the current socket so `request_stop` can shut it
    /// down. The returned guard owns that publication for the whole connection
    /// attempt and clears it when dropped. Returns `None` when a stop is
    /// already pending.
    fn attach_socket(self: &Arc<Self>, socket: &TcpStream) -> Option<SocketRegistration> {
        let clone = socket.try_clone().ok();
        {
            let mut slot = lock(&self.socket);
            if self.is_stopped() {
                drop(slot);
                if let Some(clone) = clone {
                    let _ = clone.shutdown(Shutdown::Both);
                }
                return None;
            }
            *slot = clone;
        }
        Some(SocketRegistration {
            shared: Arc::clone(self),
        })
    }
}

/// RAII owner of the stop-path socket clone. Dropping it detaches the clone
/// when the attempt ends.
struct SocketRegistration {
    shared: Arc<LiveShared>,
}

impl Drop for SocketRegistration {
    fn drop(&mut self) {
        *lock(&self.shared.socket) = None;
    }
}

enum AttemptEnd {
    Stopped,
    Failed(LiveDisconnectReason),
    /// The attempt ended after the auth packet was sent and before any
    /// `AUTH_REPLY` was received: WebSocket close, bare TCP EOF, auth timeout,
    /// malformed reply or a protocol error while waiting. A stop request is
    /// still [`AttemptEnd::Stopped`], and failures before the auth packet was
    /// sent are ordinary [`AttemptEnd::Failed`] attempts.
    AuthUnconfirmed(LiveDisconnectReason),
}

enum ConnectFailure {
    Stopped,
    Failed(LiveDisconnectReason),
    /// Authentication could not be confirmed: the auth packet was sent but no
    /// usable `AUTH_REPLY` arrived before the attempt ended. Kept distinct from
    /// ordinary connect/handshake failures so only this stage can contribute
    /// to the one-time anonymous degradation of a credentials-fetched token.
    AuthUnconfirmed(LiveDisconnectReason),
}

impl From<LiveDisconnectReason> for ConnectFailure {
    fn from(reason: LiveDisconnectReason) -> Self {
        Self::Failed(reason)
    }
}

struct AttemptPlan {
    identity: DanmakuIdentity,
    hosts: Vec<String>,
    used_credentials: bool,
}

/// One live worker: session options, token source, one sink and cumulative
/// counters shared with the handle.
struct LiveWorker {
    config: LiveSessionConfig,
    shared: Arc<LiveShared>,
    tls: Arc<ClientConfig>,
    decode_limits: DecodeLimits,
    ws_limits: WsLimits,
    token_source: TokenSource,
    sink: EventSink,
    retention: RawRetention,
    session_buvid: String,
    auth_mode: LiveAuthMode,
    auth_degrade_reason: Option<LiveAuthDegradeReason>,
    host_cursor: usize,
    had_failure: bool,
    attempts: u32,
    backoff: ReconnectBackoff,
    stop_reason: LiveStopReason,
    final_error: Option<LiveDisconnectReason>,
}

impl LiveWorker {
    fn new(
        config: LiveSessionConfig,
        shared: Arc<LiveShared>,
        sink: EventSink,
        tls: Arc<ClientConfig>,
        session_buvid: String,
        auth_mode: LiveAuthMode,
    ) -> Self {
        let token_source =
            TokenSource::with_urls(&config.timeouts, &config.nav_url, &config.danmu_info_url);
        let retention = config.capture.raw_retention();
        let backoff = ReconnectBackoff::new(config.retry.clone());
        Self {
            config,
            shared,
            tls,
            decode_limits: DecodeLimits::default(),
            ws_limits: WsLimits::default(),
            token_source,
            sink,
            retention,
            session_buvid,
            auth_mode,
            auth_degrade_reason: None,
            host_cursor: 0,
            had_failure: false,
            attempts: 0,
            backoff,
            stop_reason: LiveStopReason::Requested,
            final_error: None,
        }
    }

    fn run(mut self) -> LiveSessionOutcome {
        loop {
            if self.shared.is_stopped() {
                break;
            }
            self.attempts = self.attempts.saturating_add(1);
            let attempt = self.attempts;
            let state = if self.had_failure {
                LiveSessionState::Reconnecting
            } else {
                LiveSessionState::Connecting
            };
            let auth_mode = self.auth_mode;
            self.shared.update(|status| {
                status.stats.attempts = attempt;
                status.state = state;
                status.auth_mode = auth_mode;
                // The endpoint is chosen after token acquisition; do not show a
                // stale endpoint from a previous attempt while fetching.
                status.endpoint = None;
            });

            let plan = match self.acquire_plan() {
                Ok(plan) => plan,
                Err(reason) => {
                    if self.shared.is_stopped() {
                        break;
                    }
                    if !self.after_failure(reason) {
                        break;
                    }
                    continue;
                }
            };

            // Advertised hosts from this attempt's token are preferred and
            // rotated; the configured endpoints are the documented fallback.
            let raw_endpoint = {
                let candidates: &[String] = if plan.hosts.is_empty() {
                    &self.config.endpoints
                } else {
                    &plan.hosts
                };
                let index = self.host_cursor % candidates.len();
                self.host_cursor = self.host_cursor.wrapping_add(1);
                candidates[index].clone()
            };
            let endpoint = match Endpoint::parse(&raw_endpoint) {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    let reason = LiveDisconnectReason::Connection(format!(
                        "invalid danmaku endpoint {raw_endpoint:?}: {error}"
                    ));
                    if self.shared.is_stopped() || !self.after_failure(reason) {
                        break;
                    }
                    continue;
                }
            };
            {
                let endpoint_for_status = raw_endpoint.clone();
                let auth_mode = self.auth_mode;
                self.shared.update(|status| {
                    status.endpoint = Some(endpoint_for_status);
                    status.auth_mode = auth_mode;
                });
            }

            let used_credentials = plan.used_credentials;
            let (reason, auth_unconfirmed) =
                match self.run_attempt(&raw_endpoint, &endpoint, &plan.identity) {
                    AttemptEnd::Stopped => break,
                    AttemptEnd::Failed(reason) => (reason, false),
                    AttemptEnd::AuthUnconfirmed(reason) => (reason, true),
                };
            if self.shared.is_stopped() {
                break;
            }
            // A rejected account token from getDanmuInfo degrades once to
            // anonymous. Bilibili often delivers that rejection by closing the
            // socket before sending any AUTH_REPLY, so an auth-unconfirmed
            // credentials attempt counts as rejection too. Post-auth drops,
            // anonymous attempts and caller-supplied tokens stay normal
            // failures. This mirrors the token-acquisition fallback and does
            // not consume the retry budget.
            let account_auth_failure = matches!(reason, LiveDisconnectReason::AuthRejected { .. })
                || auth_unconfirmed;
            if account_auth_failure
                && used_credentials
                && self.config.anonymous_fallback
                && self.auth_mode == LiveAuthMode::Authenticated
            {
                self.degrade_auth(LiveAuthDegradeReason::AuthRejected);
                self.had_failure = true;
                let status_reason = reason.clone();
                self.shared.update(|status| {
                    status.state = LiveSessionState::Reconnecting;
                    status.last_error = Some(status_reason);
                });
                continue;
            }
            if !self.after_failure(reason) {
                break;
            }
        }
        self.finish()
    }

    fn finish(mut self) -> LiveSessionOutcome {
        let auth_mode = self.auth_mode;
        let auth_degrade_reason = self.auth_degrade_reason;
        let stop_reason = self.stop_reason;
        let final_error = self.final_error.take();
        let stats = {
            let mut status = self.shared.lock_status();
            status.state = LiveSessionState::Stopped;
            status.auth_mode = auth_mode;
            status.auth_degrade_reason = auth_degrade_reason;
            status.last_error = final_error.clone();
            status.stats
        };
        LiveSessionOutcome {
            room_id: self.config.capture.room_id,
            stop_reason,
            auth_mode,
            auth_degrade_reason,
            stats,
            last_error: final_error,
        }
    }

    /// Record a failed attempt, set the error/Reconnecting state, and wait out
    /// the backoff. Returns `true` when another attempt should follow.
    fn after_failure(&mut self, reason: LiveDisconnectReason) -> bool {
        if self.shared.is_stopped() {
            return false;
        }
        self.had_failure = true;
        let auth_mode = self.auth_mode;
        let status_reason = reason.clone();
        self.shared.update(|status| {
            status.auth_mode = auth_mode;
            status.state = LiveSessionState::Reconnecting;
            status.last_error = Some(status_reason);
        });
        match self.backoff.next_delay() {
            Some(delay) => !self.shared.wait(delay),
            None => {
                self.stop_reason = LiveStopReason::RetriesExhausted;
                self.final_error = Some(reason);
                false
            }
        }
    }

    /// Enter the sticky degraded mode. The first recorded reason wins; later
    /// degrades cannot replace it (and the session never returns to
    /// authenticated).
    fn degrade_auth(&mut self, reason: LiveAuthDegradeReason) {
        self.auth_mode = LiveAuthMode::Degraded;
        if self.auth_degrade_reason.is_none() {
            self.auth_degrade_reason = Some(reason);
        }
        let recorded = self.auth_degrade_reason;
        self.shared.update(|status| {
            status.auth_mode = LiveAuthMode::Degraded;
            status.auth_degrade_reason = recorded;
        });
    }

    /// Obtain the token/identity for one attempt. With a caller-supplied token
    /// no HTTP request is made; otherwise a fresh token (and advertised hosts)
    /// is fetched for this attempt. Account credentials degrade to anonymous
    /// inside this step when token acquisition fails and fallback is enabled.
    fn acquire_plan(&mut self) -> Result<AttemptPlan, LiveDisconnectReason> {
        let room_id = self.config.capture.room_id;
        let mut identity = DanmakuIdentity::anonymous().with_buvid(self.session_buvid.clone());
        let mut hosts = Vec::new();

        if !self.config.identity.token.is_empty() {
            identity.uid = self.config.identity.uid;
            identity.token = self.config.identity.token.clone();
            return Ok(AttemptPlan {
                identity,
                hosts,
                used_credentials: false,
            });
        }

        let mut used_credentials = false;
        // Per-attempt re-lease. Only a still-authenticated session with
        // configured credentials and no caller token (handled above) consults
        // the refresher; without one the configured copy is reused.
        let mut credentials: Option<DanmakuCredentials> = None;
        if self.auth_mode == LiveAuthMode::Authenticated {
            match (
                self.config.credentials.as_ref(),
                self.config.credential_refresher.as_ref(),
            ) {
                (Some(initial), Some(refresher)) => match refresher.refresh() {
                    // Fail closed: a fresh lease must belong to the same
                    // account uid as the session's original lease.
                    Some(fresh) if fresh.uid() == initial.uid() => {
                        credentials = Some(fresh);
                    }
                    _ => {
                        if !self.config.anonymous_fallback {
                            return Err(LiveDisconnectReason::Token(
                                "account credential refresh unavailable for this attempt"
                                    .to_owned(),
                            ));
                        }
                        self.degrade_auth(LiveAuthDegradeReason::CredentialUnavailable);
                    }
                },
                (Some(initial), None) => credentials = Some(initial.clone()),
                (None, _) => {}
            }
        }
        if let Some(credentials) = credentials {
            match self
                .token_source
                .authenticated_danmu_token(room_id, &credentials)
            {
                Ok(token) => {
                    identity.uid = credentials.uid();
                    identity.token = token.token().to_owned();
                    hosts = token.hosts().to_vec();
                    used_credentials = true;
                }
                Err(error) if self.config.anonymous_fallback => {
                    // Degrade for the rest of this session: later attempts go
                    // straight to the anonymous token flow.
                    self.degrade_auth(LiveAuthDegradeReason::TokenFetchFailed);
                    match self.token_source.anonymous_danmu_token(room_id) {
                        Ok(token) => {
                            identity.token = token.token().to_owned();
                            hosts = token.hosts().to_vec();
                        }
                        Err(fallback_error) => {
                            return Err(LiveDisconnectReason::Token(format!(
                                "authenticated token acquisition failed ({error}); anonymous fallback failed ({fallback_error})"
                            )));
                        }
                    }
                }
                Err(error) => {
                    return Err(LiveDisconnectReason::Token(format!(
                        "fetch authenticated danmaku token: {error}"
                    )));
                }
            }
        } else {
            match self.token_source.anonymous_danmu_token(room_id) {
                Ok(token) => {
                    identity.token = token.token().to_owned();
                    hosts = token.hosts().to_vec();
                }
                Err(error) => {
                    return Err(LiveDisconnectReason::Token(format!(
                        "fetch anonymous danmaku token: {error}"
                    )));
                }
            }
        }

        Ok(AttemptPlan {
            identity,
            hosts,
            used_credentials,
        })
    }

    /// Connect, authenticate, send the immediate heartbeat and pump
    /// notifications until the socket ends or a stop is requested.
    fn run_attempt(
        &mut self,
        raw_endpoint: &str,
        endpoint: &Endpoint,
        identity: &DanmakuIdentity,
    ) -> AttemptEnd {
        if self.shared.is_stopped() {
            return AttemptEnd::Stopped;
        }
        // The registration keeps the stop-path socket clone alive for the whole
        // attempt; it detaches when this function returns.
        let (mut stream, _socket_registration) = match self.connect(endpoint, identity) {
            Ok(connection) => connection,
            Err(ConnectFailure::Stopped) => return AttemptEnd::Stopped,
            Err(ConnectFailure::Failed(reason)) => return AttemptEnd::Failed(reason),
            Err(ConnectFailure::AuthUnconfirmed(reason)) => {
                return AttemptEnd::AuthUnconfirmed(reason)
            }
        };
        // Do not count a successful connection for an attempt that raced with
        // a stop request between the auth reply and this point.
        if self.shared.is_stopped() {
            let _ = stream.send_close(1000);
            return AttemptEnd::Stopped;
        }

        // Authentication is complete: this is a successful connection/epoch.
        let epoch = {
            let auth_mode = self.auth_mode;
            let endpoint_for_status = raw_endpoint.to_owned();
            let mut status = self.shared.lock_status();
            status.stats.successful_connections =
                status.stats.successful_connections.saturating_add(1);
            status.stats.transport_epoch = status.stats.successful_connections;
            status.stats.reconnects = status.stats.successful_connections.saturating_sub(1);
            status.state = LiveSessionState::Connected;
            status.auth_mode = auth_mode;
            status.endpoint = Some(endpoint_for_status);
            status.last_error = None;
            status.stats.transport_epoch
        };
        self.backoff.reset();

        let heartbeat_interval = self.config.timeouts.heartbeat;
        let mut transport_seq: u64 = 0;
        // Prime the connection with an immediate heartbeat, as the reference
        // web client and BililiveRecorder do. Some server edges only start
        // delivering notifications after the first heartbeat.
        if let Err(reason) = self.send_heartbeat(&mut stream) {
            if !self.shared.is_stopped() {
                self.drain_buffered_events(&mut stream, epoch, &mut transport_seq);
            }
            return AttemptEnd::Failed(reason);
        }
        let mut next_heartbeat = Instant::now() + heartbeat_interval;
        let mut last_receive = Instant::now();

        loop {
            if self.shared.is_stopped() {
                let _ = stream.send_close(1000);
                return AttemptEnd::Stopped;
            }
            let now = Instant::now();
            if now.saturating_duration_since(last_receive) >= self.config.timeouts.idle {
                return AttemptEnd::Failed(LiveDisconnectReason::IdleTimeout);
            }
            if now >= next_heartbeat {
                if let Err(reason) = self.send_heartbeat(&mut stream) {
                    if !self.shared.is_stopped() {
                        self.drain_buffered_events(&mut stream, epoch, &mut transport_seq);
                    }
                    return AttemptEnd::Failed(reason);
                }
                // Schedule from "now" instead of accumulating missed ticks, so
                // a slow write or a long poll can never cause a heartbeat burst.
                next_heartbeat = Instant::now() + heartbeat_interval;
            }

            // `next_event_until` checks stop and this deadline before every
            // socket read, so a peer trickling a partial frame cannot postpone
            // the idle timeout or a stop request.
            let idle_deadline = last_receive + self.config.timeouts.idle;
            match stream.next_event_until(idle_deadline, &self.shared.stop) {
                Ok(Some(WsEvent::Binary(payload))) => {
                    last_receive = Instant::now();
                    // Host receive stamp: sampled when the binary message is
                    // read; all notifications in it share the sample.
                    let recv_tick_ms = host_tick_ms();
                    let recv_unix_ms = Utc::now().timestamp_millis();
                    if let Err(reason) = self.process_binary(
                        &payload,
                        epoch,
                        &mut transport_seq,
                        recv_tick_ms,
                        recv_unix_ms,
                    ) {
                        let _ = stream.send_close(1002);
                        return AttemptEnd::Failed(reason);
                    }
                }
                Ok(Some(WsEvent::Ping(payload))) => {
                    last_receive = Instant::now();
                    if let Err(error) = stream.send_pong(&payload) {
                        return AttemptEnd::Failed(ws_reason(error));
                    }
                }
                Ok(Some(WsEvent::Pong(_) | WsEvent::Text(_))) => {
                    // Pongs are voluntary; Bilibili protocol traffic is binary,
                    // so an unexpected text frame is ignored after liveness is
                    // recorded.
                    last_receive = Instant::now();
                }
                Ok(Some(WsEvent::Close { .. })) => {
                    let _ = stream.send_close(1000);
                    return AttemptEnd::Failed(LiveDisconnectReason::UpstreamClosed);
                }
                Ok(None) => {}
                Err(WsError::Stopped) => {
                    let _ = stream.send_close(1000);
                    return AttemptEnd::Stopped;
                }
                Err(WsError::TimedOut) => {
                    return AttemptEnd::Failed(LiveDisconnectReason::IdleTimeout);
                }
                Err(error) => {
                    // A stop request shuts the socket down, which surfaces as a
                    // read error. That is an orderly stop, not a disconnect.
                    if self.shared.is_stopped() {
                        return AttemptEnd::Stopped;
                    }
                    if let Some(code) = close_code_for(&error) {
                        let _ = stream.send_close(code);
                    }
                    return AttemptEnd::Failed(ws_reason(error));
                }
            }
        }
    }

    /// Decode one binary message, parse every notification and deliver/count
    /// it. Only a fatal protocol error is returned for the connection.
    fn process_binary(
        &mut self,
        payload: &[u8],
        epoch: u32,
        transport_seq: &mut u64,
        recv_tick_ms: u64,
        recv_unix_ms: i64,
    ) -> Result<(), LiveDisconnectReason> {
        let packets = protocol::decode_message(payload, &self.decode_limits)
            .map_err(|error| LiveDisconnectReason::Protocol(error.to_string()))?;
        for packet in packets {
            if packet.operation != protocol::OP_NOTIFICATION {
                continue;
            }
            *transport_seq = transport_seq.saturating_add(1);
            let stamp = ReceiveStamp::new(recv_tick_ms, recv_unix_ms)
                .with_transport(epoch, *transport_seq);
            let parsed = parse_notification(&packet.body, &stamp, self.retention);
            let raw_omitted = parsed.raw_omitted;
            let count = match parsed.outcome {
                NotificationOutcome::Event(event) => {
                    deliver_event(&mut self.sink, event);
                    ParsedCount::Delivered
                }
                NotificationOutcome::Ignored(_) => ParsedCount::Ignored,
                NotificationOutcome::Unsupported => ParsedCount::Unsupported,
                NotificationOutcome::Malformed { .. } => ParsedCount::Malformed,
            };
            self.shared.update(|status| {
                let stats = &mut status.stats;
                stats.notifications = stats.notifications.saturating_add(1);
                match count {
                    ParsedCount::Delivered => {
                        stats.events_delivered = stats.events_delivered.saturating_add(1);
                    }
                    ParsedCount::Ignored => {
                        stats.events_ignored = stats.events_ignored.saturating_add(1);
                    }
                    ParsedCount::Unsupported => {
                        stats.events_unsupported = stats.events_unsupported.saturating_add(1);
                    }
                    ParsedCount::Malformed => {
                        stats.events_malformed = stats.events_malformed.saturating_add(1);
                    }
                }
                if raw_omitted {
                    stats.raw_omitted = stats.raw_omitted.saturating_add(1);
                }
            });
        }
        Ok(())
    }

    /// Deliver complete frames already buffered in the WebSocket decoder after
    /// a heartbeat write fails. A peer can send notifications and close
    /// immediately; the write may then fail before the read loop runs, but the
    /// notifications were already received and must not be dropped. No socket
    /// read is attempted: `next_event_until` checks the decoder before its
    /// deadline, so a deadline of `now` drains the buffer and then times out.
    /// This is best-effort and does not change the attempt's failure result.
    fn drain_buffered_events(
        &mut self,
        stream: &mut SessionWs,
        epoch: u32,
        transport_seq: &mut u64,
    ) {
        loop {
            match stream.next_event_until(Instant::now(), &self.shared.stop) {
                Ok(Some(WsEvent::Binary(payload))) => {
                    let recv_tick_ms = host_tick_ms();
                    let recv_unix_ms = Utc::now().timestamp_millis();
                    if self
                        .process_binary(
                            &payload,
                            epoch,
                            transport_seq,
                            recv_tick_ms,
                            recv_unix_ms,
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(Some(WsEvent::Ping(payload))) => {
                    if stream.send_pong(&payload).is_err() {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
    }

    fn send_heartbeat(&self, stream: &mut SessionWs) -> Result<(), LiveDisconnectReason> {
        stream
            .send_binary(&protocol::heartbeat_packet())
            .map_err(ws_reason)?;
        self.shared.update(|status| {
            status.stats.heartbeats_sent = status.stats.heartbeats_sent.saturating_add(1);
        });
        Ok(())
    }

    /// Resolve, connect, upgrade to TLS/WebSocket and authenticate. `Stopped`
    /// means a stop request interrupted the handshake.
    fn connect(
        &self,
        endpoint: &Endpoint,
        identity: &DanmakuIdentity,
    ) -> Result<(SessionWs, SocketRegistration), ConnectFailure> {
        if self.shared.is_stopped() {
            return Err(ConnectFailure::Stopped);
        }
        let addresses = (endpoint.host.as_str(), endpoint.port)
            .to_socket_addrs()
            .map_err(|error| {
                ConnectFailure::Failed(LiveDisconnectReason::Connection(format!(
                    "resolve {}:{}: {error}",
                    endpoint.host, endpoint.port
                )))
            })?;
        let mut last_error: Option<io::Error> = None;
        let mut connected: Option<TcpStream> = None;
        for address in addresses {
            if self.shared.is_stopped() {
                return Err(ConnectFailure::Stopped);
            }
            match TcpStream::connect_timeout(&address, self.config.timeouts.connect) {
                Ok(stream) => {
                    connected = Some(stream);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let Some(tcp) = connected else {
            let detail = last_error.map_or_else(
                || "the host resolved to no addresses".to_string(),
                |error| error.to_string(),
            );
            return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                format!("connect {}:{}: {detail}", endpoint.host, endpoint.port),
            )));
        };
        let _ = tcp.set_nodelay(true);

        // The duplicate handle lets stop() interrupt TLS/WebSocket reads and
        // writes for the whole attempt while the stream itself stays owned by
        // the TLS session. The guard returned with the stream detaches it when
        // the attempt ends (including on every error path below).
        let Some(socket_registration) = self.shared.attach_socket(&tcp) else {
            return Err(ConnectFailure::Stopped);
        };
        let result = self.upgrade_and_authenticate(tcp, endpoint, identity);
        if self.shared.is_stopped() {
            return Err(ConnectFailure::Stopped);
        }
        result.map(|stream| (stream, socket_registration))
    }

    /// Socket read poll timeout used during authentication and the main loop.
    /// Short enough to notice stop/deadlines without relying on socket
    /// shutdown, and never longer than the configured idle/handshake budgets.
    fn poll_interval(&self) -> Duration {
        LIVE_READ_POLL_INTERVAL
            .min(self.config.timeouts.idle)
            .min(self.config.timeouts.handshake)
            .max(Duration::from_millis(10))
    }

    fn upgrade_and_authenticate(
        &self,
        tcp: TcpStream,
        endpoint: &Endpoint,
        identity: &DanmakuIdentity,
    ) -> Result<SessionWs, ConnectFailure> {
        let server_name = endpoint
            .server_name()
            .map_err(|error| ConnectFailure::Failed(LiveDisconnectReason::Connection(error)))?;
        let connection = ClientConnection::new(self.tls.clone(), server_name).map_err(|error| {
            ConnectFailure::Failed(LiveDisconnectReason::Connection(format!(
                "TLS setup failed: {error}"
            )))
        })?;
        let mut tls = StreamOwned::new(connection, tcp);

        // --- TLS handshake, bounded by timeouts.handshake -------------------
        let tls_deadline = Instant::now() + self.config.timeouts.handshake;
        while tls.conn.is_handshaking() {
            if self.shared.is_stopped() {
                return Err(ConnectFailure::Stopped);
            }
            let now = Instant::now();
            if now >= tls_deadline {
                return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                    "TLS handshake timed out".into(),
                )));
            }
            let remaining = (tls_deadline - now).max(Duration::from_millis(1));
            // Poll with short socket timeouts even during the handshake. A
            // stop request normally wakes the socket via `shutdown`, but that
            // is not guaranteed to unblock a blocking read on every platform;
            // polling bounds the stop latency to one poll interval instead of
            // the whole handshake timeout.
            let step = remaining.min(self.poll_interval());
            let _ = tls.sock.set_read_timeout(Some(step));
            let _ = tls.sock.set_write_timeout(Some(step));
            match tls.conn.complete_io(&mut tls.sock) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                // `complete_io` retains the handshake state on WouldBlock; the
                // loop top re-checks stop and the overall deadline.
                Err(error) if is_timeout_error(&error) => continue,
                Err(error) => {
                    return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                        format!("TLS handshake failed: {error}"),
                    )));
                }
            }
        }

        // --- WebSocket upgrade ----------------------------------------------
        let key = ws::generate_ws_key().map_err(|error| ConnectFailure::Failed(ws_reason(error)))?;
        let request = ws::build_handshake_request(endpoint, &key);
        let _ = tls.sock.set_write_timeout(Some(self.config.timeouts.write));
        if let Err(error) = tls.write_all(&request).and_then(|_| tls.flush()) {
            return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                format!("send WebSocket upgrade request: {error}"),
            )));
        }

        let upgrade_deadline = Instant::now() + self.config.timeouts.handshake;
        let mut buffer: Vec<u8> = Vec::with_capacity(2048);
        let mut chunk = [0u8; 4096];
        let leftover = loop {
            if self.shared.is_stopped() {
                return Err(ConnectFailure::Stopped);
            }
            if let Some(end) = ws::find_header_end(&buffer) {
                let consumed = ws::parse_handshake_response(&buffer[..end + 4], &key)
                    .map_err(|error| ConnectFailure::Failed(ws_reason(error)))?;
                // The server may have sent WebSocket frames in the same TLS
                // record as the HTTP response; keep them for the frame decoder.
                break buffer[consumed..].to_vec();
            }
            if buffer.len() > ws::MAX_HANDSHAKE_RESPONSE + 4 {
                return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                    "WebSocket upgrade response headers are too large".into(),
                )));
            }
            let now = Instant::now();
            if now >= upgrade_deadline {
                return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                    "timed out waiting for the WebSocket upgrade response".into(),
                )));
            }
            let remaining = (upgrade_deadline - now).max(Duration::from_millis(1));
            // Same bounded polling as the TLS handshake so stop() cannot wait
            // for the whole upgrade timeout when socket shutdown does not wake
            // the read on this platform.
            let _ = tls.sock.set_read_timeout(Some(remaining.min(self.poll_interval())));
            match tls.read(&mut chunk) {
                Ok(0) => {
                    return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                        "connection closed during the WebSocket upgrade".into(),
                    )));
                }
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if is_timeout_error(&error) => continue,
                Err(error) => {
                    return Err(ConnectFailure::Failed(LiveDisconnectReason::Connection(
                        format!("read WebSocket upgrade response: {error}"),
                    )));
                }
            }
        };

        // From here on, short read timeouts turn the blocking stream into a
        // pollable one; stop() still wakes it immediately via shutdown.
        let _ = tls.sock.set_read_timeout(Some(self.poll_interval()));
        let _ = tls.sock.set_write_timeout(Some(self.config.timeouts.write));
        let mut stream = WsStream::new(tls, &leftover, self.ws_limits);
        self.authenticate(&mut stream, identity)?;
        Ok(stream)
    }

    /// Send the auth packet and wait for the `AUTH_REPLY`. Other inbound
    /// packets (heartbeat replies, early notifications) are ignored until the
    /// reply arrives; a rejection is reported with its non-zero code. Any
    /// failure after the auth packet was sent but before a usable reply —
    /// WebSocket close, EOF, the auth deadline, a malformed reply or a protocol
    /// error while waiting — is [`ConnectFailure::AuthUnconfirmed`]. A failure
    /// to send the packet itself, a stop request, and failures before this
    /// point stay ordinary failures/stops.
    fn authenticate(
        &self,
        stream: &mut SessionWs,
        identity: &DanmakuIdentity,
    ) -> Result<(), ConnectFailure> {
        let auth = protocol::auth_packet(self.config.capture.room_id, identity);
        stream
            .send_binary(&auth)
            .map_err(|error| ConnectFailure::Failed(ws_reason(error)))?;
        let deadline = Instant::now() + self.config.timeouts.handshake;
        loop {
            if self.shared.is_stopped() {
                return Err(ConnectFailure::Stopped);
            }
            if Instant::now() >= deadline {
                return Err(ConnectFailure::AuthUnconfirmed(
                    LiveDisconnectReason::Connection(
                        "timed out waiting for the Bilibili auth reply".into(),
                    ),
                ));
            }
            // `next_event_until` checks stop and the auth deadline before every
            // socket read, so a peer trickling partial-frame bytes during auth
            // cannot keep the handshake alive past `timeouts.handshake`.
            match stream.next_event_until(deadline, &self.shared.stop) {
                Ok(Some(WsEvent::Binary(payload))) => {
                    let packets = match protocol::decode_message(&payload, &self.decode_limits) {
                        Ok(packets) => packets,
                        Err(error) => {
                            let _ = stream.send_close(1002);
                            return Err(ConnectFailure::AuthUnconfirmed(
                                LiveDisconnectReason::Protocol(error.to_string()),
                            ));
                        }
                    };
                    for packet in packets {
                        if packet.operation != protocol::OP_AUTH_REPLY {
                            continue;
                        }
                        let Some(code) = auth_reply_code(&packet.body) else {
                            let _ = stream.send_close(1002);
                            return Err(ConnectFailure::AuthUnconfirmed(
                                LiveDisconnectReason::Protocol(
                                    "malformed Bilibili auth reply".into(),
                                ),
                            ));
                        };
                        if code == 0 {
                            return Ok(());
                        }
                        return Err(ConnectFailure::Failed(
                            LiveDisconnectReason::AuthRejected { code },
                        ));
                    }
                }
                Ok(Some(WsEvent::Ping(payload))) => {
                    if let Err(error) = stream.send_pong(&payload) {
                        return Err(ConnectFailure::AuthUnconfirmed(ws_reason(error)));
                    }
                }
                Ok(Some(WsEvent::Close { .. })) => {
                    let _ = stream.send_close(1000);
                    return Err(ConnectFailure::AuthUnconfirmed(
                        LiveDisconnectReason::UpstreamClosed,
                    ));
                }
                Ok(Some(_) | None) => {}
                Err(WsError::Stopped) => return Err(ConnectFailure::Stopped),
                Err(WsError::TimedOut) => {
                    return Err(ConnectFailure::AuthUnconfirmed(
                        LiveDisconnectReason::Connection(
                            "timed out waiting for the Bilibili auth reply".into(),
                        ),
                    ));
                }
                Err(error) => {
                    if let Some(code) = close_code_for(&error) {
                        let _ = stream.send_close(code);
                    }
                    return Err(ConnectFailure::AuthUnconfirmed(ws_reason(error)));
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum ParsedCount {
    Delivered,
    Ignored,
    Unsupported,
    Malformed,
}

fn deliver_event(sink: &mut EventSink, event: DanmakuEvent) {
    // A panic in the sink must not kill the transport thread (and with it the
    // session), so it is contained like any other external failure.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(event)));
}

fn is_timeout_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn ws_reason(error: WsError) -> LiveDisconnectReason {
    match error {
        WsError::Eof => LiveDisconnectReason::UpstreamClosed,
        WsError::Io(error) => {
            LiveDisconnectReason::Connection(format!("connection I/O error: {error}"))
        }
        WsError::Handshake(message) => {
            LiveDisconnectReason::Connection(format!("WebSocket handshake failed: {message}"))
        }
        WsError::Protocol(message) => LiveDisconnectReason::Protocol(message),
        WsError::TooLarge(message) => LiveDisconnectReason::Protocol(message),
        WsError::InvalidUtf8 => {
            LiveDisconnectReason::Protocol("text frame is not valid UTF-8".into())
        }
        WsError::Rng => LiveDisconnectReason::Connection("secure random generator failed".into()),
        WsError::Stopped => {
            LiveDisconnectReason::Connection("connection interrupted by a stop request".into())
        }
        WsError::TimedOut => {
            LiveDisconnectReason::Connection("WebSocket read deadline exceeded".into())
        }
    }
}

/// Best-effort RFC 6455 close status for a protocol-level WebSocket failure.
/// Transport errors and peer closes have no useful close frame to send.
fn close_code_for(error: &WsError) -> Option<u16> {
    match error {
        WsError::Protocol(_) => Some(1002),
        WsError::TooLarge(_) => Some(1009),
        WsError::InvalidUtf8 => Some(1007),
        _ => None,
    }
}

fn auth_reply_code(body: &[u8]) -> Option<i64> {
    let reply: serde_json::Value = serde_json::from_slice(body).ok()?;
    reply.get("code")?.as_i64()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DanmakuCaptureOptions;
    use crate::actor::DanmakuSegmentActor;
    use crate::segment::{SegmentMediaProbe, SegmentOpen};
    use crate::ws::{FrameDecoder, WsRole};
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::net::{SocketAddr, TcpListener};
    use std::sync::atomic::AtomicU32;
    use std::sync::mpsc::{self, Receiver};

    const TEST_CERT: &[u8] = include_bytes!("../tests/fixtures/localhost-cert.der");
    const TEST_KEY: &[u8] = include_bytes!("../tests/fixtures/localhost-key.der");
    const TEST_TOKEN: &str = "fixture-token";
    const NAV_JSON: &str = r#"{"code":-101,"message":"账号未登录","data":{"wbi_img":{"img_url":"https://i0.hdslb.com/bfs/wbi/0123456789abcdef0123456789abcdef.png","sub_url":"https://i0.hdslb.com/bfs/wbi/fedcba9876543210fedcba9876543210.png"}}}"#;

    fn test_capture_options(raw: bool) -> SessionCaptureOptions {
        SessionCaptureOptions::new(
            4242,
            "live-session-test",
            DanmakuCaptureOptions {
                chat: true,
                gift: true,
                super_chat: true,
                guard: true,
                room_changes: true,
                server_timestamp: true,
                raw,
            },
        )
    }

    fn test_retry(max_retries: Option<u32>) -> RetryPolicy {
        RetryPolicy {
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries,
        }
    }

    fn test_timeouts() -> Timeouts {
        Timeouts {
            // Generous local-loopback budgets: these tests run in parallel with
            // each other (and with other workspace tests in CI), where a tight
            // 2 s handshake occasionally loses a scheduling race and changes
            // attempt counts. Production defaults are defined separately.
            connect: Duration::from_secs(5),
            handshake: Duration::from_secs(8),
            write: Duration::from_secs(5),
            heartbeat: Duration::from_secs(5),
            idle: Duration::from_secs(60),
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration, what: &str) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn recv_event(receiver: &Receiver<DanmakuEvent>, timeout: Duration) -> DanmakuEvent {
        receiver
            .recv_timeout(timeout)
            .unwrap_or_else(|error| panic!("timed out waiting for a live event: {error}"))
    }

    fn ws_endpoint(address: SocketAddr) -> String {
        format!("wss://127.0.0.1:{}/sub", address.port())
    }

    fn test_token_body(token: &str, address: SocketAddr) -> String {
        serde_json::json!({
            "code": 0,
            "message": "0",
            "data": {
                "token": token,
                "host_list": [{"host": "127.0.0.1", "wss_port": address.port()}]
            }
        })
        .to_string()
    }

    fn chat_json(text: &str, uid: u64, sent_ms: i64) -> String {
        serde_json::json!({
            "cmd": "DANMU_MSG",
            "info": [[0, 1, 25, 16_777_215u32, sent_ms], text, [uid, "user"]]
        })
        .to_string()
    }

    fn gift_json(tid: &str, uid: u64, name: &str, count: u32, seconds: i64) -> String {
        serde_json::json!({
            "cmd": "SEND_GIFT",
            "data": {
                "uid": uid,
                "uname": "gifter",
                "giftName": name,
                "num": count,
                "price": 100,
                "coin_type": "gold",
                "total_coin": 100,
                "timestamp": seconds,
                "tid": tid,
            }
        })
        .to_string()
    }

    fn guard_json(id: &str, uid: u64, level: u8, seconds: i64) -> String {
        serde_json::json!({
            "cmd": "GUARD_BUY",
            "data": {
                "uid": uid,
                "username": "guard-user",
                "guard_level": level,
                "num": 1,
                "price": 198_000,
                "gift_name": "舰长",
                "start_time": seconds,
                "id": id,
            }
        })
        .to_string()
    }

    fn super_chat_json(id: u64, uid: u64, text: &str, seconds: i64) -> String {
        serde_json::json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": {
                "uid": uid,
                "user_info": {"uname": "sc-user"},
                "message": text,
                "price": 30,
                "time": 60,
                "start_time": seconds,
                "id": id,
            }
        })
        .to_string()
    }

    fn room_change_json(title: &str) -> String {
        serde_json::json!({
            "cmd": "ROOM_CHANGE",
            "data": {"title": title, "area_name": "虚拟主播", "parent_area_name": "娱乐"}
        })
        .to_string()
    }

    fn interact_json(uid: u64, uname: &str, seconds: i64) -> String {
        serde_json::json!({
            "cmd": "INTERACT_WORD",
            "data": {"uid": uid, "uname": uname, "msg_type": 1, "timestamp": seconds}
        })
        .to_string()
    }

    fn room_stats_json() -> String {
        serde_json::json!({
            "cmd": "ROOM_REAL_TIME_MESSAGE_UPDATE",
            "data": {"roomid": 1, "fans": 828_046, "fans_club": 8_744, "red_notice": -1}
        })
        .to_string()
    }

    #[allow(deprecated)]
    fn test_server_config() -> Arc<rustls::ServerConfig> {
        let certificates = vec![rustls::pki_types::CertificateDer::from(TEST_CERT.to_vec())];
        let key = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(TEST_KEY.to_vec()),
        );
        Arc::new(
            rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(certificates, key)
                .expect("test TLS server config"),
        )
    }

    fn test_client_config() -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(TEST_CERT.to_vec()))
            .expect("add test root");
        tls_config_with_roots(roots)
    }

    // ---------------------------------------------------------------------
    // Local mock HTTP server (nav + getDanmuInfo)
    // ---------------------------------------------------------------------

    #[derive(Clone)]
    struct RecordedHttpRequest {
        head: String,
        path: String,
    }

    impl RecordedHttpRequest {
        fn header(&self, name: &str) -> Option<&str> {
            self.head
                .split("\r\n")
                .skip(1)
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.trim()
                        .eq_ignore_ascii_case(name)
                        .then_some(value.trim())
                })
        }
    }

    struct MockHttpServer {
        address: SocketAddr,
        requests: Arc<Mutex<Vec<RecordedHttpRequest>>>,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn nav_url(&self) -> String {
            format!("http://{}/nav", self.address)
        }

        fn danmu_info_url(&self) -> String {
            format!("http://{}/danmu", self.address)
        }

        fn requests(&self) -> Vec<RecordedHttpRequest> {
            lock(&self.requests).clone()
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// Serve plain HTTP GETs on 127.0.0.1. Every request is recorded (head +
    /// path) and answered with the handler's JSON body and `Connection: close`.
    fn spawn_http_server<F>(mut handler: F) -> MockHttpServer
    where
        F: FnMut(&RecordedHttpRequest) -> String + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock HTTP listener");
        listener
            .set_nonblocking(true)
            .expect("non-blocking mock HTTP listener");
        let address = listener.local_addr().expect("mock HTTP address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if thread_stop.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        // Do not rely on the accepted socket inheriting blocking
                        // mode from the non-blocking listener: a non-blocking
                        // `write_all` may be partially applied and silently
                        // truncate the mock response under load.
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
                        let mut buffer = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let head_end = loop {
                            if let Some(end) = ws::find_header_end(&buffer) {
                                break Some(end);
                            }
                            if buffer.len() > 64 * 1024 {
                                break None;
                            }
                            match stream.read(&mut chunk) {
                                Ok(0) => break None,
                                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                                Err(_) => break None,
                            }
                        };
                        let Some(end) = head_end else {
                            continue;
                        };
                        let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
                        let path = head
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .to_owned();
                        let request = RecordedHttpRequest {
                            head,
                            path,
                        };
                        let body = handler(&request);
                        lock(&thread_requests).push(request);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            break;
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        MockHttpServer {
            address,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    // ---------------------------------------------------------------------
    // Local mock TLS WebSocket server (same frame codec, server role)
    // ---------------------------------------------------------------------

    struct LiveMockConnection {
        stream: StreamOwned<rustls::ServerConnection, TcpStream>,
        decoder: FrameDecoder,
    }

    impl LiveMockConnection {
        fn new(tcp: TcpStream, config: &Arc<rustls::ServerConfig>) -> Self {
            let _ = tcp.set_nonblocking(false);
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(30)));

            let connection =
                rustls::ServerConnection::new(config.clone()).expect("build mock TLS server");
            let mut stream = StreamOwned::new(connection, tcp);
            while stream.conn.is_handshaking() {
                stream
                    .conn
                    .complete_io(&mut stream.sock)
                    .expect("complete mock TLS handshake");
            }

            // Read the HTTP upgrade request up to its header terminator.
            let mut request: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                if let Some(end) = ws::find_header_end(&request) {
                    break end;
                }
                assert!(request.len() < 32 * 1024, "upgrade request headers too large");
                let read = stream.read(&mut chunk).expect("read upgrade request");
                assert!(read > 0, "client closed during the upgrade");
                request.extend_from_slice(&chunk[..read]);
            };
            let head = std::str::from_utf8(&request[..header_end]).expect("UTF-8 request head");
            assert!(
                head.starts_with("GET /sub HTTP/1.1\r\n"),
                "unexpected request line in {head:?}"
            );
            let mut key = None;
            let mut version_13 = false;
            for line in head.split("\r\n").skip(1) {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                let name = name.trim();
                let value = value.trim();
                if name.eq_ignore_ascii_case("sec-websocket-key") {
                    key = Some(value.to_string());
                } else if name.eq_ignore_ascii_case("sec-websocket-version") {
                    version_13 = value == "13";
                } else if name.eq_ignore_ascii_case("cookie") {
                    panic!("the danmaku WebSocket upgrade must not send a Cookie: {line:?}");
                }
            }
            assert!(version_13, "client must send Sec-WebSocket-Version: 13");
            let key = key.expect("client must send Sec-WebSocket-Key");

            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                ws::websocket_accept_key(&key)
            );
            stream
                .write_all(response.as_bytes())
                .expect("write upgrade response");
            stream.flush().expect("flush upgrade response");

            let mut decoder = FrameDecoder::new(WsRole::Server, WsLimits::default());
            let leftover = &request[header_end + 4..];
            if !leftover.is_empty() {
                decoder.push(leftover);
            }
            let _ = stream.sock.set_read_timeout(Some(Duration::from_millis(250)));
            Self { stream, decoder }
        }

        fn poll_event(&mut self) -> Result<Option<WsEvent>, WsError> {
            loop {
                if let Some(event) = self.decoder.next_event()? {
                    return Ok(Some(event));
                }
                let mut chunk = [0u8; 8 * 1024];
                match self.stream.read(&mut chunk) {
                    Ok(0) => return Err(WsError::Eof),
                    Ok(read) => self.decoder.push(&chunk[..read]),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) if is_timeout_error(&error) => return Ok(None),
                    Err(error) => return Err(WsError::Io(error)),
                }
            }
        }

        fn read_event(&mut self, timeout: Duration) -> WsEvent {
            let deadline = Instant::now() + timeout;
            loop {
                match self.poll_event() {
                    Ok(Some(event)) => return event,
                    Ok(None) => {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for a client frame"
                        );
                    }
                    Err(error) => {
                        panic!("client connection ended while waiting for a frame: {error}")
                    }
                }
            }
        }

        fn expect_auth(&mut self) -> serde_json::Value {
            let event = self.read_event(Duration::from_secs(15));
            let WsEvent::Binary(payload) = event else {
                panic!("expected the auth binary frame, got {event:?}");
            };
            let packets =
                protocol::decode_message(&payload, &DecodeLimits::default()).expect("auth decodes");
            assert_eq!(packets.len(), 1);
            assert_eq!(packets[0].operation, protocol::OP_AUTH);
            serde_json::from_slice(&packets[0].body).expect("auth body is JSON")
        }

        fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
            let frame = ws::encode_frame(true, opcode, payload, None).expect("server frame encodes");
            self.stream.write_all(&frame).expect("write server frame");
            self.stream.flush().expect("flush server frame");
        }

        fn send_binary(&mut self, payload: &[u8]) {
            self.send_frame(0x2, payload);
        }

        fn send_auth_reply(&mut self, code: i64) {
            let body = format!("{{\"code\":{code}}}");
            self.send_binary(&protocol::encode_packet(
                protocol::OP_AUTH_REPLY,
                0,
                body.as_bytes(),
            ));
        }

        fn send_notification(&mut self, json: &str) {
            self.send_binary(&protocol::encode_packet(
                protocol::OP_NOTIFICATION,
                0,
                json.as_bytes(),
            ));
        }

        fn send_compressed_notifications(&mut self, json: &[&str]) {
            let mut inner = Vec::new();
            for item in json {
                inner.extend_from_slice(&protocol::encode_packet(
                    protocol::OP_NOTIFICATION,
                    0,
                    item.as_bytes(),
                ));
            }
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&inner).expect("compress test payload");
            let compressed = encoder.finish().expect("finish test zlib stream");
            let packet = protocol::encode_packet(
                protocol::OP_NOTIFICATION,
                protocol::PROTOCOL_VERSION_ZLIB,
                &compressed,
            );
            self.send_binary(&packet);
        }

        fn send_ping(&mut self, payload: &[u8]) {
            self.send_frame(0x9, payload);
        }

        fn send_close(&mut self, code: u16) {
            self.send_frame(0x8, &code.to_be_bytes());
        }

        fn wait_for_pong(&mut self, expected: &[u8]) {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match self.poll_event() {
                    Ok(Some(WsEvent::Pong(payload))) => {
                        assert_eq!(payload, expected);
                        return;
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        assert!(Instant::now() < deadline, "timed out waiting for client pong");
                    }
                    Err(error) => panic!("connection ended before pong: {error}"),
                }
            }
        }

        fn wait_until_client_closes(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match self.poll_event() {
                    Ok(Some(WsEvent::Close { .. })) => return,
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        assert!(
                            Instant::now() < deadline,
                            "client did not close or stop within the test deadline"
                        );
                    }
                    Err(_) => return,
                }
            }
        }
    }

    /// Accept `connections` sequential TLS connections and run `handler` for
    /// each. The listener is non-blocking so a missing connection fails the
    /// server thread after 20 seconds instead of hanging forever.
    fn spawn_live_ws_server<F>(connections: usize, handler: F) -> (SocketAddr, JoinHandle<()>)
    where
        F: Fn(usize, &mut LiveMockConnection) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock live listener");
        listener
            .set_nonblocking(true)
            .expect("non-blocking mock live listener");
        let address = listener.local_addr().expect("mock live address");
        let config = test_server_config();
        let handle = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            for index in 0..connections {
                let tcp = loop {
                    match listener.accept() {
                        Ok((tcp, _)) => break tcp,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                Instant::now() < deadline,
                                "mock live server timed out waiting for connection {}",
                                index + 1
                            );
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock live accept failed: {error}"),
                    }
                };
                let mut connection = LiveMockConnection::new(tcp, &config);
                handler(index, &mut connection);
            }
        });
        (address, handle)
    }

    #[test]
    fn full_content_notifications_are_delivered_with_host_stamps_and_raw() {
        let sent_ms = 1_767_000_000_000i64;
        let (address, server) = spawn_live_ws_server(1, move |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["roomid"], 4242);
            assert_eq!(auth["uid"], 0);
            assert_eq!(auth["key"], TEST_TOKEN);
            assert!(
                auth["buvid"]
                    .as_str()
                    .is_some_and(|buvid| !buvid.is_empty() && buvid.ends_with("infoc")),
                "auth body must carry a locally generated buvid: {auth}"
            );
            connection.send_auth_reply(0);
            let events = [
                chat_json("full chat", 111, sent_ms),
                gift_json("gift-tid", 222, "辣条", 2, 1_767_000_005),
                guard_json("guard-id", 333, 3, 1_767_000_006),
                super_chat_json(444, 444, "full sc", 1_767_000_007),
                room_change_json("全量标题"),
                interact_json(555, "carol", 1_767_000_009),
                r#"{"cmd":"PREPARING"}"#.to_string(),
                room_stats_json(),
            ];
            let refs: Vec<&str> = events.iter().map(String::as_str).collect();
            connection.send_compressed_notifications(&refs);
            // One ignored duplicate/aggregate, one unsupported and one
            // malformed notification: all count, none is delivered.
            connection.send_notification(r#"{"cmd":"COMBO_SEND","data":{}}"#);
            connection.send_notification(r#"{"cmd":"SEND_GIFT_V2","data":{"pb":"AAAA"}}"#);
            connection.send_notification("{not json");
            connection.wait_until_client_closes();
        });
        let endpoint = ws_endpoint(address);
        let config = LiveSessionConfig::new(test_capture_options(true))
            .with_retry(test_retry(Some(1)))
            .with_timeouts(test_timeouts())
            .with_endpoints([endpoint.clone()])
            .with_identity(DanmakuIdentity::authenticated(0, TEST_TOKEN));
        let before_tick = host_tick_ms();
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let mut events = Vec::new();
        for _ in 0..8 {
            events.push(recv_event(&receiver, Duration::from_secs(15)));
        }
        wait_until(
            || {
                let status = session.status();
                status.stats.events_delivered == 8 && status.stats.notifications == 11
            },
            Duration::from_secs(15),
            "all notifications are processed",
        );
        let after_tick = host_tick_ms();
        assert!(session.is_connected());
        let status = session.status();
        assert_eq!(status.state, LiveSessionState::Connected);
        assert_eq!(status.auth_mode, LiveAuthMode::Anonymous);
        assert_eq!(status.endpoint.as_deref(), Some(endpoint.as_str()));
        assert!(status.last_error.is_none());
        assert_eq!(status.stats.attempts, 1);
        assert_eq!(status.stats.successful_connections, 1);
        assert_eq!(status.stats.reconnects, 0);
        assert_eq!(status.stats.transport_epoch, 1);
        assert_eq!(status.stats.notifications, 11);
        assert_eq!(status.stats.events_delivered, 8);
        assert_eq!(status.stats.events_ignored, 1);
        assert_eq!(status.stats.events_unsupported, 1);
        assert_eq!(status.stats.events_malformed, 1);
        assert_eq!(status.stats.raw_omitted, 0);
        assert!(status.stats.heartbeats_sent >= 1);

        let kinds: Vec<&str> = events.iter().map(DanmakuEvent::kind_name).collect();
        assert_eq!(
            kinds,
            vec![
                "chat",
                "gift",
                "guard",
                "super_chat",
                "room_change",
                "interact",
                "room_status",
                "room_stats",
            ]
        );
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.transport_epoch, 1);
            assert_eq!(event.transport_seq, index as u64 + 1);
            assert!(
                event.recv_tick_ms >= before_tick && event.recv_tick_ms <= after_tick,
                "event tick {} outside [{before_tick}, {after_tick}]",
                event.recv_tick_ms
            );
            assert!(event.recv_unix_ms > 1_600_000_000_000);
            // The parser keeps the kind's `info`/`data` raw section when raw
            // retention is enabled. A payload-less `PREPARING` status has no
            // section to retain; every other event here must carry raw JSON.
            if index == 6 {
                assert!(event.raw.is_none());
            } else {
                assert!(
                    event.raw.is_some(),
                    "raw retention must preserve raw JSON for {}",
                    event.kind_name()
                );
            }
        }
        assert!(events
            .windows(2)
            .all(|pair| pair[0].recv_tick_ms <= pair[1].recv_tick_ms));
        assert!(events[0]
            .raw
            .as_deref()
            .is_some_and(|raw| raw.contains("full chat")));
        assert!(events[1]
            .raw
            .as_deref()
            .is_some_and(|raw| raw.contains("辣条")));

        // While connected and idle the transport must not open another socket.
        thread::sleep(Duration::from_millis(150));
        let idle = session.status();
        assert_eq!(idle.stats.attempts, 1);
        assert_eq!(idle.stats.successful_connections, 1);
        assert!(session.is_connected());

        let stopped_at = Instant::now();
        session.stop();
        let outcome = session.join();
        assert!(
            stopped_at.elapsed() < Duration::from_secs(3),
            "stop/join took {:?}",
            stopped_at.elapsed()
        );
        server.join().expect("mock live server thread");
        assert_eq!(outcome.room_id, 4242);
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Anonymous);
        assert!(outcome.last_error.is_none());
        assert_eq!(outcome.stats, idle.stats);
    }

    #[test]
    fn anonymous_token_and_advertised_host_are_refreshed_for_each_reconnect() {
        let buvids = Arc::new(Mutex::new(Vec::<String>::new()));
        let buvids_a = Arc::clone(&buvids);
        let (address_a, server_a) = spawn_live_ws_server(1, move |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0);
            assert_eq!(auth["key"], "token-one");
            buvids_a
                .lock()
                .unwrap()
                .push(auth["buvid"].as_str().expect("buvid").to_owned());
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("epoch one", 1, 1_767_000_000_000));
            // Pong barrier, then a graceful close: the client has processed
            // the notification before the server closes the socket. (Closing
            // with unread client heartbeat data can turn the close into a TCP
            // reset and discard the notification before any client can read it.)
            connection.send_ping(b"one");
            connection.wait_for_pong(b"one");
            connection.send_close(1000);
        });
        let buvids_b = Arc::clone(&buvids);
        let (address_b, server_b) = spawn_live_ws_server(1, move |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0);
            assert_eq!(auth["key"], "token-two");
            buvids_b
                .lock()
                .unwrap()
                .push(auth["buvid"].as_str().expect("buvid").to_owned());
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("epoch two", 2, 1_767_000_001_000));
            connection.wait_until_client_closes();
        });
        let calls = Arc::new(AtomicU32::new(0));
        let handler_calls = Arc::clone(&calls);
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                let call = handler_calls.fetch_add(1, Ordering::SeqCst);
                let (token, address) = if call == 0 {
                    ("token-one", address_a)
                } else {
                    ("token-two", address_b)
                };
                test_token_body(token, address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(2)))
            .with_timeouts(test_timeouts())
            // Deliberately unreachable fallback: advertised hosts must win.
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let first = recv_event(&receiver, Duration::from_secs(15));
        let second = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(first.transport_epoch, 1);
        assert_eq!(second.transport_epoch, 2);
        assert_eq!(first.transport_seq, 1);
        assert_eq!(second.transport_seq, 1);
        assert_eq!(first.text(), Some("epoch one"));
        assert_eq!(second.text(), Some("epoch two"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected
                    && status.stats.successful_connections == 2
                    && status.stats.transport_epoch == 2
                    && status.stats.events_delivered == 2
            },
            Duration::from_secs(15),
            "the second connection is authenticated",
        );
        let status = session.status();
        assert_eq!(status.stats.attempts, 2);
        assert_eq!(status.stats.reconnects, 1);
        assert_eq!(status.stats.events_delivered, 2);
        session.stop();
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.stats.successful_connections, 2);
        assert_eq!(outcome.stats.reconnects, 1);
        assert_eq!(outcome.stats.transport_epoch, 2);
        server_a.join().expect("mock server A thread");
        server_b.join().expect("mock server B thread");

        let requests = http.requests();
        let nav: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/nav"))
            .collect();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(nav.len(), 1, "WBI key fetch is cached");
        assert_eq!(danmu.len(), 2, "a token is fetched for every attempt");
        assert!(
            requests
                .iter()
                .all(|request| request.header("Cookie").is_none()),
            "anonymous token requests must not send a Cookie"
        );
        let buvids = buvids.lock().unwrap();
        assert_eq!(buvids.len(), 2);
        assert!(!buvids[0].is_empty());
        assert_eq!(buvids[0], buvids[1], "buvid must be stable for the session");
    }

    #[test]
    fn authenticated_cookie_is_only_sent_to_get_danmu_info() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc; refresh_token=FIXTURE_REFRESH_TOKEN",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["roomid"], 4242);
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], "account-token-value");
            assert_eq!(auth["buvid"], "FIXTURE-BUVID3-infoc");
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("authenticated", 7, 1_767_000_000_000));
            connection.wait_until_client_closes();
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                test_token_body("account-token-value", address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(1)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let config_debug = format!("{config:?}");
        for secret in [
            "FIXTURE_SESSDATA_VALUE",
            "FIXTURE-BUVID3-infoc",
            "FIXTURE_REFRESH_TOKEN",
            "account-token-value",
        ] {
            assert!(
                !config_debug.contains(secret),
                "LiveSessionConfig Debug leaked {secret}: {config_debug}"
            );
        }
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("authenticated"));
        wait_until(
            || session.status().state == LiveSessionState::Connected,
            Duration::from_secs(15),
            "authenticated connection",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(status.stats.attempts, 1);
        assert_eq!(status.stats.successful_connections, 1);
        assert!(status.last_error.is_none());
        let status_debug = format!("{status:?}");
        for secret in [
            "FIXTURE_SESSDATA_VALUE",
            "FIXTURE-BUVID3-infoc",
            "FIXTURE_REFRESH_TOKEN",
            "account-token-value",
        ] {
            assert!(
                !status_debug.contains(secret),
                "live status Debug leaked {secret}: {status_debug}"
            );
        }
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert!(outcome.last_error.is_none());
        let outcome_debug = format!("{outcome:?}");
        for secret in [
            "FIXTURE_SESSDATA_VALUE",
            "FIXTURE-BUVID3-infoc",
            "FIXTURE_REFRESH_TOKEN",
            "account-token-value",
        ] {
            assert!(
                !outcome_debug.contains(secret),
                "outcome Debug leaked {secret}: {outcome_debug}"
            );
        }

        let requests = http.requests();
        let nav: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/nav"))
            .collect();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(nav.len(), 1);
        assert_eq!(danmu.len(), 1);
        assert!(nav[0].header("Cookie").is_none());
        let cookie = danmu[0].header("Cookie").expect("getDanmuInfo must send the Cookie");
        assert!(cookie.contains("SESSDATA=FIXTURE_SESSDATA_VALUE"), "{cookie}");
        assert!(cookie.contains("DedeUserID=12345"), "{cookie}");
        assert!(cookie.contains("buvid3=FIXTURE-BUVID3-infoc"), "{cookie}");
        assert!(!cookie.contains("FIXTURE_REFRESH_TOKEN"), "{cookie}");
        assert!(!cookie.contains("refresh_token"), "{cookie}");
    }

    /// Build account credentials with distinctive sentinel secrets for the
    /// re-lease tests. None of these values may reach Debug output or errors.
    fn lease_credentials(sessdata: &str, uid: u64, buvid3: &str) -> DanmakuCredentials {
        DanmakuCredentials::from_cookie(format!(
            "SESSDATA={sessdata}; DedeUserID={uid}; buvid3={buvid3}"
        ))
        .unwrap()
    }

    #[test]
    fn credential_refresher_debug_never_formats_its_callback() {
        const SECRET: &str = "FIXTURE_REFRESHER_CAPTURED_SESSDATA_SECRET";
        let captured = lease_credentials(SECRET, 12345, "FIXTURE-REFRESHER-BUVID3-infoc");
        let refresher = LiveCredentialRefresher::new(move || Some(captured.clone()));
        let rendered = format!("{refresher:?}");
        assert_eq!(rendered, "<callback>");
        assert!(!rendered.contains(SECRET), "{rendered}");
    }

    #[test]
    fn refresher_supplies_a_fresh_cookie_for_the_next_attempt_and_refetches_the_token() {
        const OLD_SESSDATA: &str = "FIXTURE_OLD_SESSDATA_SECRET";
        const NEW_SESSDATA: &str = "FIXTURE_NEW_SESSDATA_SECRET";
        let old_credentials =
            lease_credentials(OLD_SESSDATA, 12345, "FIXTURE-OLD-BUVID3-infoc");
        let new_credentials =
            lease_credentials(NEW_SESSDATA, 12345, "FIXTURE-NEW-BUVID3-infoc");
        let (address_a, server_a) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], "account-token-old");
            assert_eq!(auth["buvid"], "FIXTURE-OLD-BUVID3-infoc");
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("lease one", 1, 1_767_000_000_000));
            // Pong barrier, then a graceful close so the row is delivered
            // before the reconnect.
            connection.send_ping(b"one");
            connection.wait_for_pong(b"one");
            connection.send_close(1000);
        });
        let (address_b, server_b) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], "account-token-new");
            // The session-stable buvid is not replaced by the refreshed buvid3.
            assert_eq!(auth["buvid"], "FIXTURE-OLD-BUVID3-infoc");
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("lease two", 2, 1_767_000_001_000));
            connection.wait_until_client_closes();
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                let cookie = request.header("Cookie").unwrap_or("");
                if cookie.contains(OLD_SESSDATA) && !cookie.contains(NEW_SESSDATA) {
                    test_token_body("account-token-old", address_a)
                } else if cookie.contains(NEW_SESSDATA) {
                    test_token_body("account-token-new", address_b)
                } else {
                    panic!("getDanmuInfo without one of the leased cookies: {cookie:?}")
                }
            }
        });
        let leases = Arc::new(AtomicU32::new(0));
        let refresher_leases = Arc::clone(&leases);
        let refresher_old = old_credentials.clone();
        let refresher_new = new_credentials.clone();
        let refresher = LiveCredentialRefresher::new(move || {
            let call = refresher_leases.fetch_add(1, Ordering::SeqCst);
            Some(if call == 0 {
                refresher_old.clone()
            } else {
                refresher_new.clone()
            })
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(2)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(old_credentials)
            .with_credential_refresher(refresher)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let config_debug = format!("{config:?}");
        assert!(config_debug.contains("<callback>"), "{config_debug}");
        for secret in [
            OLD_SESSDATA,
            NEW_SESSDATA,
            "FIXTURE-OLD-BUVID3-infoc",
            "FIXTURE-NEW-BUVID3-infoc",
            "account-token-old",
            "account-token-new",
        ] {
            assert!(
                !config_debug.contains(secret),
                "LiveSessionConfig Debug leaked {secret}: {config_debug}"
            );
        }
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let first = recv_event(&receiver, Duration::from_secs(15));
        let second = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(first.text(), Some("lease one"));
        assert_eq!(second.text(), Some("lease two"));
        assert_eq!(first.transport_epoch, 1);
        assert_eq!(second.transport_epoch, 2);
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected
                    && status.stats.successful_connections == 2
            },
            Duration::from_secs(15),
            "the re-leased connection is authenticated",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(status.auth_degrade_reason, None);
        assert_eq!(status.stats.attempts, 2);
        assert_eq!(status.stats.reconnects, 1);
        let status_debug = format!("{status:?}");
        for secret in [
            OLD_SESSDATA,
            NEW_SESSDATA,
            "FIXTURE-OLD-BUVID3-infoc",
            "FIXTURE-NEW-BUVID3-infoc",
            "account-token-old",
            "account-token-new",
        ] {
            assert!(
                !status_debug.contains(secret),
                "live status Debug leaked {secret}: {status_debug}"
            );
        }
        session.stop();
        let outcome = session.join();
        server_a.join().expect("mock server A thread");
        server_b.join().expect("mock server B thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.auth_degrade_reason, None);
        assert_eq!(outcome.stats.attempts, 2, "one re-lease per connection attempt");
        let outcome_debug = format!("{outcome:?}");
        for secret in [
            OLD_SESSDATA,
            NEW_SESSDATA,
            "account-token-old",
            "account-token-new",
        ] {
            assert!(
                !outcome_debug.contains(secret),
                "outcome Debug leaked {secret}: {outcome_debug}"
            );
        }
        assert_eq!(leases.load(Ordering::SeqCst), 2);
        let requests = http.requests();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 2, "every attempt fetches a fresh token");
        let first_cookie = danmu[0].header("Cookie").expect("first attempt cookie");
        assert!(
            first_cookie.contains(&format!("SESSDATA={OLD_SESSDATA}")),
            "{first_cookie}"
        );
        let second_cookie = danmu[1].header("Cookie").expect("second attempt cookie");
        assert!(
            second_cookie.contains(&format!("SESSDATA={NEW_SESSDATA}")),
            "the reconnect must use the refreshed cookie: {second_cookie}"
        );
        assert!(
            !second_cookie.contains(OLD_SESSDATA),
            "the old SESSDATA must not be reused after the refresh: {second_cookie}"
        );
        assert!(second_cookie.contains("DedeUserID=12345"), "{second_cookie}");
    }

    #[test]
    fn unavailable_refresher_degrades_without_consuming_a_retry_and_still_delivers_rows() {
        const OLD_SESSDATA: &str = "FIXTURE_UNAVAILABLE_OLD_SESSDATA_SECRET";
        let credentials = lease_credentials(OLD_SESSDATA, 12345, "FIXTURE-BUVID3-infoc");
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0, "an unavailable lease must never authenticate the account");
            assert_eq!(auth["key"], "anonymous-token-value");
            assert_eq!(auth["buvid"], "FIXTURE-BUVID3-infoc", "the session buvid is stable");
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("anonymous row", 7, 1_767_000_000_000));
            connection.wait_until_client_closes();
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else if request.header("Cookie").is_some() {
                test_token_body("stale-account-token", address)
            } else {
                test_token_body("anonymous-token-value", address)
            }
        });
        let calls = Arc::new(AtomicU32::new(0));
        let refresher_calls = Arc::clone(&calls);
        let refresher = LiveCredentialRefresher::new(move || {
            refresher_calls.fetch_add(1, Ordering::SeqCst);
            None
        });
        // max_retries = 0: the degradation retry must not need budget.
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_credential_refresher(refresher)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("anonymous row"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected && status.stats.events_delivered == 1
            },
            Duration::from_secs(15),
            "the anonymous fallback row is delivered without a retry budget",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            status.auth_degrade_reason,
            Some(LiveAuthDegradeReason::CredentialUnavailable)
        );
        assert_eq!(status.stats.attempts, 1);
        assert_eq!(status.stats.successful_connections, 1);
        assert!(status.last_error.is_none());
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            outcome.auth_degrade_reason,
            Some(LiveAuthDegradeReason::CredentialUnavailable)
        );
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the refresher is called once per attempt");
        let requests = http.requests();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 1, "the stale credentials must not fetch a token");
        assert!(
            danmu[0].header("Cookie").is_none(),
            "an unavailable lease must not send the old cookie"
        );
    }

    #[test]
    fn refresher_for_another_uid_is_unavailable_and_never_switches_accounts() {
        const ORIGINAL: &str = "FIXTURE_ORIGINAL_UID_SESSDATA_SECRET";
        const OTHER: &str = "FIXTURE_OTHER_UID_SESSDATA_SECRET";
        let credentials = lease_credentials(ORIGINAL, 12345, "FIXTURE-BUVID3-infoc");
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0, "a different uid must never be used mid-session");
            assert_eq!(auth["key"], "anonymous-token-value");
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json(
                "still the same session",
                7,
                1_767_000_000_000,
            ));
            connection.wait_until_client_closes();
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else if request.header("Cookie").is_some() {
                test_token_body("other-account-token", address)
            } else {
                test_token_body("anonymous-token-value", address)
            }
        });
        let calls = Arc::new(AtomicU32::new(0));
        let refresher_calls = Arc::clone(&calls);
        let other = lease_credentials(OTHER, 67890, "FIXTURE-OTHER-BUVID3-infoc");
        let refresher = LiveCredentialRefresher::new(move || {
            refresher_calls.fetch_add(1, Ordering::SeqCst);
            Some(other.clone())
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_credential_refresher(refresher)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("still the same session"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected && status.stats.events_delivered == 1
            },
            Duration::from_secs(15),
            "the rejected account switch still yields anonymous rows",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            status.auth_degrade_reason,
            Some(LiveAuthDegradeReason::CredentialUnavailable)
        );
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            outcome.auth_degrade_reason,
            Some(LiveAuthDegradeReason::CredentialUnavailable)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        for request in http.requests() {
            assert!(
                !request.head.contains(OTHER),
                "the other account's cookie must never be sent: {}",
                request.head
            );
            assert!(
                !request.head.contains("DedeUserID=67890"),
                "the other account's uid must never be sent: {}",
                request.head
            );
        }
    }

    #[test]
    fn refresher_is_not_called_for_a_caller_token_or_without_credentials() {
        let calls = Arc::new(AtomicU32::new(0));
        let refresher_calls = Arc::clone(&calls);
        let refresher = LiveCredentialRefresher::new(move || {
            refresher_calls.fetch_add(1, Ordering::SeqCst);
            None
        });

        // A caller-supplied token wins over both credentials and the refresher.
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], TEST_TOKEN);
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("caller token", 7, 1_767_000_000_000));
            connection.wait_until_client_closes();
        });
        let endpoint = ws_endpoint(address);
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints([endpoint])
            .with_identity(DanmakuIdentity::authenticated(12345, TEST_TOKEN))
            .with_credentials(lease_credentials(
                "FIXTURE_CALLER_TOKEN_IGNORED_SESSDATA",
                12345,
                "FIXTURE-CALLER-IGNORED-BUVID3-infoc",
            ))
            .with_credential_refresher(refresher.clone());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("caller token"));
        wait_until(
            || session.status().state == LiveSessionState::Connected,
            Duration::from_secs(15),
            "caller-token connection",
        );
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.auth_degrade_reason, None);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "caller token must skip the refresher");

        // Anonymous session with a refresher but no configured credentials.
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0);
            assert_eq!(auth["key"], TEST_TOKEN);
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json(
                "anonymous without credentials",
                7,
                1_767_000_000_000,
            ));
            connection.wait_until_client_closes();
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                test_token_body(TEST_TOKEN, address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credential_refresher(refresher)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("anonymous without credentials"));
        wait_until(
            || session.status().state == LiveSessionState::Connected,
            Duration::from_secs(15),
            "anonymous connection without credentials",
        );
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.auth_mode, LiveAuthMode::Anonymous);
        assert_eq!(outcome.auth_degrade_reason, None);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no credentials means nothing to re-lease"
        );
        assert!(
            http.requests()
                .iter()
                .all(|request| request.header("Cookie").is_none()),
            "anonymous requests never carry a Cookie"
        );
    }

    #[test]
    fn token_fetch_failure_records_its_reason_and_never_calls_the_refresher_after_degrading() {
        const OLD_SESSDATA: &str = "FIXTURE_TOKEN_FAIL_OLD_SESSDATA_SECRET";
        let credentials = lease_credentials(OLD_SESSDATA, 12345, "FIXTURE-BUVID3-infoc");
        let (address, server) = spawn_live_ws_server(2, |index, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0);
            assert_eq!(
                auth["key"],
                if index == 0 {
                    "anonymous-token-one"
                } else {
                    "anonymous-token-two"
                }
            );
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json(
                if index == 0 {
                    "after token failure"
                } else {
                    "degraded reconnect"
                },
                7 + index as u64,
                1_767_000_000_000,
            ));
            if index == 0 {
                // Pong barrier then a graceful close so the row is processed
                // before the reconnect attempt.
                connection.send_ping(b"one");
                connection.wait_for_pong(b"one");
                connection.send_close(1000);
            } else {
                connection.wait_until_client_closes();
            }
        });
        let mut anonymous_calls = 0u32;
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else if request.header("Cookie").is_some() {
                r#"{"code":-352,"message":"risk control","data":null}"#.to_string()
            } else {
                let token = if anonymous_calls == 0 {
                    "anonymous-token-one"
                } else {
                    "anonymous-token-two"
                };
                anonymous_calls = anonymous_calls.saturating_add(1);
                test_token_body(token, address)
            }
        });
        let calls = Arc::new(AtomicU32::new(0));
        let refresher_calls = Arc::clone(&calls);
        let fresh = credentials.clone();
        let refresher = LiveCredentialRefresher::new(move || {
            refresher_calls.fetch_add(1, Ordering::SeqCst);
            Some(fresh.clone())
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(2)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_credential_refresher(refresher)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let first = recv_event(&receiver, Duration::from_secs(15));
        let second = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(first.text(), Some("after token failure"));
        assert_eq!(second.text(), Some("degraded reconnect"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected
                    && status.stats.successful_connections == 2
                    && status.stats.events_delivered == 2
            },
            Duration::from_secs(15),
            "the degraded session reconnects anonymously",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            status.auth_degrade_reason,
            Some(LiveAuthDegradeReason::TokenFetchFailed)
        );
        assert_eq!(status.stats.attempts, 2);
        assert_eq!(status.stats.successful_connections, 2);
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            outcome.auth_degrade_reason,
            Some(LiveAuthDegradeReason::TokenFetchFailed)
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the refresher must not run again after the session degraded"
        );
        let requests = http.requests();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 3);
        assert!(danmu[0].header("Cookie").is_some());
        assert!(
            danmu[1].header("Cookie").is_none(),
            "after degradation the token request is anonymous"
        );
        assert!(
            danmu[2].header("Cookie").is_none(),
            "a reconnect after degradation must not re-lease credentials"
        );
    }

    #[test]
    fn unavailable_refresher_with_fallback_disabled_fails_closed_without_leaking_secrets() {
        const ORIGINAL: &str = "FIXTURE_FALLBACK_OFF_OLD_SESSDATA_SECRET";
        const OTHER: &str = "FIXTURE_FALLBACK_OFF_OTHER_SESSDATA_SECRET";
        let credentials = lease_credentials(ORIGINAL, 12345, "FIXTURE-OLD-BUVID3-infoc");
        let calls = Arc::new(AtomicU32::new(0));
        let refresher_calls = Arc::clone(&calls);
        let other = lease_credentials(OTHER, 67890, "FIXTURE-OTHER-BUVID3-infoc");
        let refresher = LiveCredentialRefresher::new(move || {
            refresher_calls.fetch_add(1, Ordering::SeqCst);
            Some(other.clone())
        });
        let http = spawn_http_server(|_| {
            r#"{"code":-500,"message":"unexpected token request","data":null}"#.to_string()
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(1)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_credential_refresher(refresher)
            .with_anonymous_fallback(false)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 2
            },
            Duration::from_secs(10),
            "both attempts fail closed without fallback",
        );
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(
            outcome.auth_mode,
            LiveAuthMode::Authenticated,
            "without fallback there is no degradation"
        );
        assert_eq!(outcome.auth_degrade_reason, None);
        assert_eq!(outcome.stats.attempts, 2);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(calls.load(Ordering::SeqCst), 2, "each attempt re-leases");
        match &outcome.last_error {
            Some(LiveDisconnectReason::Token(message)) => {
                assert_eq!(message, "account credential refresh unavailable for this attempt");
            }
            other => panic!("expected a token error, got {other:?}"),
        }
        let rendered = format!("{outcome:?}");
        for secret in [
            ORIGINAL,
            OTHER,
            "FIXTURE-OLD-BUVID3-infoc",
            "FIXTURE-OTHER-BUVID3-infoc",
        ] {
            assert!(
                !rendered.contains(secret),
                "outcome Debug leaked {secret}: {rendered}"
            );
        }
        assert!(
            http.requests().is_empty(),
            "unavailable credentials must never reach the token API"
        );
    }

    #[test]
    fn rejected_account_token_degrades_once_to_anonymous() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(2, |index, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["roomid"], 4242);
            if index == 0 {
                assert_eq!(auth["uid"], 12345);
                assert_eq!(auth["key"], "account-token-value");
                assert_eq!(auth["buvid"], "FIXTURE-BUVID3-infoc");
                connection.send_auth_reply(-101);
            } else {
                assert_eq!(auth["uid"], 0);
                assert_eq!(auth["key"], "anonymous-token-value");
                assert_eq!(auth["buvid"], "FIXTURE-BUVID3-infoc");
                connection.send_auth_reply(0);
                connection.send_notification(&chat_json(
                    "anonymous after rejection",
                    9,
                    1_767_000_002_000,
                ));
                connection.wait_until_client_closes();
            }
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else if request.header("Cookie").is_some() {
                test_token_body("account-token-value", address)
            } else {
                test_token_body("anonymous-token-value", address)
            }
        });
        // max_retries = 0: the one anonymous degradation retry must not consume
        // or require a retry budget.
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("anonymous after rejection"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected
                    && status.auth_mode == LiveAuthMode::Degraded
                    && status.stats.events_delivered == 1
            },
            Duration::from_secs(15),
            "degraded anonymous connection",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            status.auth_degrade_reason,
            Some(LiveAuthDegradeReason::AuthRejected)
        );
        assert_eq!(status.stats.attempts, 2);
        assert_eq!(status.stats.successful_connections, 1);
        assert_eq!(status.stats.reconnects, 0);
        assert_eq!(status.stats.transport_epoch, 1);
        assert_eq!(status.stats.events_delivered, 1);
        assert!(status.last_error.is_none(), "a recovered connection clears the error");
        session.stop();
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(
            outcome.auth_degrade_reason,
            Some(LiveAuthDegradeReason::AuthRejected)
        );
        assert!(outcome.last_error.is_none());
        server.join().expect("mock live server thread");

        let requests = http.requests();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 2);
        assert!(
            danmu[0].header("Cookie").is_some(),
            "the first attempt must use the account cookie"
        );
        assert!(
            danmu[1].header("Cookie").is_none(),
            "after degradation getDanmuInfo must be anonymous"
        );
    }

    #[derive(Clone, Copy)]
    enum PreReplyFailure {
        WsClose,
        BareEof,
        MalformedReply,
        ProtocolError,
        AuthTimeout,
    }

    /// Credentials are used for the first attempt, which then fails after the
    /// auth packet was sent but before any `AUTH_REPLY`. The session must
    /// degrade once and connect anonymously without needing a retry budget.
    fn credentials_pre_reply_failure_degrades_once(mode: PreReplyFailure) {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(2, move |index, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["roomid"], 4242);
            if index == 0 {
                assert_eq!(auth["uid"], 12345);
                assert_eq!(auth["key"], "account-token-value");
                assert_eq!(auth["buvid"], "FIXTURE-BUVID3-infoc");
                match mode {
                    PreReplyFailure::WsClose => connection.send_close(1000),
                    // Returning closes the TLS/TCP connection without sending
                    // any auth reply (and without a WebSocket close frame).
                    PreReplyFailure::BareEof => {}
                    PreReplyFailure::MalformedReply => connection.send_binary(
                        &protocol::encode_packet(protocol::OP_AUTH_REPLY, 0, b"not json"),
                    ),
                    PreReplyFailure::ProtocolError => connection.send_binary(b"not a packet"),
                    PreReplyFailure::AuthTimeout => connection.wait_until_client_closes(),
                }
            } else {
                assert_eq!(auth["uid"], 0);
                assert_eq!(auth["key"], "anonymous-token-value");
                assert_eq!(auth["buvid"], "FIXTURE-BUVID3-infoc");
                connection.send_auth_reply(0);
                connection.send_notification(&chat_json(
                    "anonymous after auth failure",
                    9,
                    1_767_000_003_000,
                ));
                connection.wait_until_client_closes();
            }
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else if request.header("Cookie").is_some() {
                test_token_body("account-token-value", address)
            } else {
                test_token_body("anonymous-token-value", address)
            }
        });
        let timeouts = match mode {
            PreReplyFailure::AuthTimeout => Timeouts {
                // Long enough that the anonymous retry's TLS handshake still
                // succeeds on a loaded machine; the first attempt deliberately
                // waits for this auth deadline.
                handshake: Duration::from_millis(1000),
                ..test_timeouts()
            },
            _ => test_timeouts(),
        };
        // max_retries = 0: the one anonymous degradation retry must not consume
        // or require a retry budget.
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(timeouts)
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("anonymous after auth failure"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Connected
                    && status.auth_mode == LiveAuthMode::Degraded
                    && status.stats.events_delivered == 1
            },
            Duration::from_secs(15),
            "degraded anonymous connection after an unconfirmed account auth",
        );
        let status = session.status();
        assert_eq!(status.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(status.stats.attempts, 2);
        assert_eq!(status.stats.successful_connections, 1);
        assert_eq!(status.stats.reconnects, 0);
        assert_eq!(status.stats.transport_epoch, 1);
        assert_eq!(status.stats.events_delivered, 1);
        assert!(
            status.last_error.is_none(),
            "a recovered connection clears the error"
        );
        session.stop();
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Degraded);
        assert!(outcome.last_error.is_none());
        assert_eq!(outcome.stats.attempts, 2);
        server.join().expect("mock live server thread");

        let requests = http.requests();
        let nav: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/nav"))
            .collect();
        let danmu: Vec<_> = requests
            .iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(nav.len(), 1, "the WBI key cache survives the degradation");
        assert_eq!(danmu.len(), 2);
        assert!(
            danmu[0].header("Cookie").is_some(),
            "the first attempt must use the account cookie"
        );
        assert!(
            danmu[1].header("Cookie").is_none(),
            "after degradation getDanmuInfo must be anonymous"
        );
    }

    #[test]
    fn credentials_ws_close_before_auth_reply_degrades_once_to_anonymous() {
        credentials_pre_reply_failure_degrades_once(PreReplyFailure::WsClose);
    }

    #[test]
    fn credentials_bare_eof_before_auth_reply_degrades_once_to_anonymous() {
        credentials_pre_reply_failure_degrades_once(PreReplyFailure::BareEof);
    }

    #[test]
    fn credentials_malformed_auth_reply_degrades_once_to_anonymous() {
        credentials_pre_reply_failure_degrades_once(PreReplyFailure::MalformedReply);
    }

    #[test]
    fn credentials_protocol_error_before_auth_reply_degrades_once_to_anonymous() {
        credentials_pre_reply_failure_degrades_once(PreReplyFailure::ProtocolError);
    }

    #[test]
    fn credentials_auth_timeout_degrades_once_to_anonymous() {
        credentials_pre_reply_failure_degrades_once(PreReplyFailure::AuthTimeout);
    }

    #[test]
    fn close_after_successful_auth_reply_does_not_degrade_authenticated_session() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], "account-token-value");
            connection.send_auth_reply(0);
            // Wait for the immediate heartbeat so the client has observed the
            // successful reply and entered the connected loop, then close.
            let _heartbeat = connection.read_event(Duration::from_secs(15));
            connection.send_close(1000);
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                test_token_body("account-token-value", address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 1
            },
            Duration::from_secs(15),
            "the post-auth close ends the session without degradation",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 1);
        assert_eq!(outcome.stats.heartbeats_sent, 1);
        assert_eq!(outcome.last_error, Some(LiveDisconnectReason::UpstreamClosed));
        let danmu: Vec<_> = http
            .requests()
            .into_iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(
            danmu.len(),
            1,
            "a post-auth drop must not fetch an anonymous token"
        );
        assert!(danmu[0].header("Cookie").is_some());
    }

    #[test]
    fn anonymous_close_before_auth_reply_is_not_treated_as_account_rejection() {
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 0);
            assert_eq!(auth["key"], "anonymous-token-value");
            connection.send_close(1000);
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                test_token_body("anonymous-token-value", address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 1
            },
            Duration::from_secs(15),
            "the anonymous close-before-reply attempt ends the session",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Anonymous);
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(outcome.last_error, Some(LiveDisconnectReason::UpstreamClosed));
        let danmu: Vec<_> = http
            .requests()
            .into_iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 1);
        assert!(danmu[0].header("Cookie").is_none());
    }

    #[test]
    fn caller_supplied_identity_close_before_auth_reply_does_not_degrade() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 777);
            assert_eq!(auth["key"], "caller-token-value");
            connection.send_close(1000);
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints([ws_endpoint(address)])
            .with_identity(DanmakuIdentity::authenticated(777, "caller-token-value"))
            .with_credentials(credentials)
            .with_api_urls("http://127.0.0.1:1/nav", "http://127.0.0.1:1/danmu");
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 1
            },
            Duration::from_secs(15),
            "the caller-identity close-before-reply attempt ends the session",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(outcome.last_error, Some(LiveDisconnectReason::UpstreamClosed));
    }

    #[test]
    fn close_before_auth_reply_with_fallback_disabled_stays_authenticated_failure() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], "account-token-value");
            connection.send_close(1000);
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                test_token_body("account-token-value", address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_anonymous_fallback(false)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 1
            },
            Duration::from_secs(15),
            "the unconfirmed account auth ends the session",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(outcome.last_error, Some(LiveDisconnectReason::UpstreamClosed));
        let danmu: Vec<_> = http
            .requests()
            .into_iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 1);
        assert!(danmu[0].header("Cookie").is_some());
    }

    #[test]
    fn rejected_account_token_with_fallback_disabled_is_an_explicit_failure() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["uid"], 12345);
            assert_eq!(auth["key"], "account-token-value");
            connection.send_auth_reply(-101);
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                test_token_body("account-token-value", address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_anonymous_fallback(false)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 1
            },
            Duration::from_secs(15),
            "the rejected attempt ends the session",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Authenticated);
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(outcome.stats.heartbeats_sent, 0);
        match outcome.last_error {
            Some(LiveDisconnectReason::AuthRejected { code }) => assert_eq!(code, -101),
            other => panic!("expected AuthRejected, got {other:?}"),
        }
        let danmu: Vec<_> = http
            .requests()
            .into_iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 1);
        assert!(danmu[0].header("Cookie").is_some());
    }

    #[test]
    fn stop_during_tls_connect_is_prompt() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind silent listener");
        let address = listener.local_addr().expect("silent address");
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            let (mut tcp, _) = listener.accept().expect("accept silent client");
            let _ = accepted_tx.send(());
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(30)));
            let mut buffer = [0u8; 4096];
            loop {
                match tcp.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => continue,
                }
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(2)))
            .with_timeouts(Timeouts {
                handshake: Duration::from_secs(5),
                ..test_timeouts()
            })
            .with_endpoints([ws_endpoint(address)])
            .with_identity(DanmakuIdentity::authenticated(0, TEST_TOKEN));
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        accepted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the client opened the TCP connection");
        assert_eq!(session.status().state, LiveSessionState::Connecting);
        thread::sleep(Duration::from_millis(50));
        let stopped_at = Instant::now();
        session.stop();
        let outcome = session.join();
        assert!(
            // The handshake timeout is 5 s, so a stop that does not interrupt
            // the TLS connect would take that long. Keep a margin for loaded CI
            // runners (2 s proved flaky under parallel workspace builds).
            stopped_at.elapsed() < Duration::from_secs(3),
            "stop during TLS connect took {:?}",
            stopped_at.elapsed()
        );
        server.join().expect("silent server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert!(outcome.last_error.is_none());
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(outcome.stats.heartbeats_sent, 0);
    }

    #[test]
    fn unreachable_endpoint_exhausts_the_retry_budget_with_an_explicit_error() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind temporary listener");
        let address = listener.local_addr().expect("temporary address");
        drop(listener);
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(RetryPolicy {
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(20),
                multiplier: 1.0,
                jitter: 0.0,
                max_retries: Some(2),
            })
            .with_timeouts(Timeouts {
                connect: Duration::from_secs(1),
                ..test_timeouts()
            })
            .with_endpoints([ws_endpoint(address)])
            .with_identity(DanmakuIdentity::authenticated(0, TEST_TOKEN));
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 3
            },
            Duration::from_secs(10),
            "three failed attempts",
        );
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Anonymous);
        assert_eq!(outcome.stats.attempts, 3);
        assert_eq!(outcome.stats.successful_connections, 0);
        assert_eq!(outcome.stats.reconnects, 0);
        assert_eq!(outcome.stats.heartbeats_sent, 0);
        match outcome.last_error {
            Some(LiveDisconnectReason::Connection(message)) => {
                assert!(message.contains("connect"), "{message}");
            }
            other => panic!("expected a connection error, got {other:?}"),
        }
    }

    #[test]
    fn token_fetch_failure_is_retried_and_reported_as_a_token_error() {
        let http = spawn_http_server(|request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                r#"{"code":-352,"message":"risk control","data":null}"#.to_string()
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(RetryPolicy {
                initial_backoff: Duration::from_millis(10),
                max_backoff: Duration::from_millis(20),
                multiplier: 1.0,
                jitter: 0.0,
                max_retries: Some(1),
            })
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 2
            },
            Duration::from_secs(10),
            "two token failures",
        );
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.stats.attempts, 2);
        assert_eq!(outcome.stats.successful_connections, 0);
        match outcome.last_error {
            Some(LiveDisconnectReason::Token(message)) => {
                assert!(message.contains("-352"), "{message}");
                assert!(message.contains("risk control"), "{message}");
            }
            other => panic!("expected a token error, got {other:?}"),
        }
        let requests = http.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path.starts_with("/nav"))
                .count(),
            1
        );
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.path.starts_with("/danmu"))
                .count(),
            2
        );
    }

    #[test]
    fn anonymous_rejection_after_degradation_does_not_retry_credentials() {
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let (address, server) = spawn_live_ws_server(2, |index, connection| {
            let auth = connection.expect_auth();
            if index == 0 {
                assert_eq!(auth["uid"], 12345);
                assert_eq!(auth["key"], "account-token-value");
            } else {
                assert_eq!(auth["uid"], 0);
                assert_eq!(auth["key"], "anonymous-token-value");
            }
            connection.send_auth_reply(-101);
        });
        let http = spawn_http_server(move |request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else if request.header("Cookie").is_some() {
                test_token_body("account-token-value", address)
            } else {
                test_token_body("anonymous-token-value", address)
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(test_timeouts())
            .with_endpoints(["wss://127.0.0.1:1/sub"])
            .with_credentials(credentials)
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 2
            },
            Duration::from_secs(15),
            "the degraded anonymous attempt also fails",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.auth_mode, LiveAuthMode::Degraded);
        assert_eq!(outcome.stats.attempts, 2);
        assert_eq!(outcome.stats.successful_connections, 0);
        match outcome.last_error {
            Some(LiveDisconnectReason::AuthRejected { code }) => assert_eq!(code, -101),
            other => panic!("expected AuthRejected, got {other:?}"),
        }
        let danmu: Vec<_> = http
            .requests()
            .into_iter()
            .filter(|request| request.path.starts_with("/danmu"))
            .collect();
        assert_eq!(danmu.len(), 2);
        assert!(danmu[0].header("Cookie").is_some());
        assert!(
            danmu[1].header("Cookie").is_none(),
            "credentials must not be retried after the one-time degradation"
        );
    }

    #[test]
    fn idle_timeout_is_reported_and_respects_the_reconnect_budget() {
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["key"], TEST_TOKEN);
            connection.send_auth_reply(0);
            // Stay silent after the auth reply: no notification arrives, only
            // the client's own heartbeats. The idle deadline must fire and the
            // retry budget (0) must turn that into an explicit failure.
            connection.wait_until_client_closes();
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(0)))
            .with_timeouts(Timeouts {
                heartbeat: Duration::from_millis(100),
                idle: Duration::from_millis(250),
                ..test_timeouts()
            })
            .with_endpoints([ws_endpoint(address)])
            .with_identity(DanmakuIdentity::authenticated(0, TEST_TOKEN));
        let session = DanmakuLiveSession::start_inner(config, |_| {}, test_client_config())
            .expect("live session starts");
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Stopped && status.stats.attempts == 1
            },
            Duration::from_secs(15),
            "the idle timeout ends the retry-budget-zero session",
        );
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::RetriesExhausted);
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 1);
        assert!(outcome.stats.heartbeats_sent >= 1);
        assert_eq!(outcome.last_error, Some(LiveDisconnectReason::IdleTimeout));
    }

    #[test]
    fn configured_endpoint_is_the_fallback_when_the_api_advertises_no_host() {
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["key"], "no-host-token");
            assert_eq!(auth["uid"], 0);
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("fallback endpoint", 1, 1_767_000_000_000));
            connection.wait_until_client_closes();
        });
        let http = spawn_http_server(|request| {
            if request.path.starts_with("/nav") {
                NAV_JSON.to_string()
            } else {
                r#"{"code":0,"message":"0","data":{"token":"no-host-token"}}"#.to_string()
            }
        });
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(test_retry(Some(1)))
            .with_timeouts(test_timeouts())
            .with_endpoints([ws_endpoint(address)])
            .with_api_urls(http.nav_url(), http.danmu_info_url());
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("fallback endpoint"));
        session.stop();
        let outcome = session.join();
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert_eq!(outcome.stats.successful_connections, 1);
        assert_eq!(outcome.stats.events_delivered, 1);
    }

    #[test]
    fn stop_during_reconnect_backoff_is_prompt() {
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["key"], TEST_TOKEN);
            connection.send_auth_reply(0);
            connection.send_notification(&chat_json("before drop", 1, 1_767_000_000_000));
            connection.send_ping(b"before-drop");
            connection.wait_for_pong(b"before-drop");
            connection.send_close(1000);
        });
        let retry = RetryPolicy {
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(2),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: None,
        };
        let config = LiveSessionConfig::new(test_capture_options(false))
            .with_retry(retry)
            .with_timeouts(test_timeouts())
            .with_endpoints([ws_endpoint(address)])
            .with_identity(DanmakuIdentity::authenticated(0, TEST_TOKEN));
        let (session, receiver) =
            DanmakuLiveSession::start_with_channel_inner(config, test_client_config())
                .expect("live session starts");
        let event = recv_event(&receiver, Duration::from_secs(15));
        assert_eq!(event.text(), Some("before drop"));
        wait_until(
            || {
                let status = session.status();
                status.state == LiveSessionState::Reconnecting
                    && status.last_error == Some(LiveDisconnectReason::UpstreamClosed)
            },
            Duration::from_secs(15),
            "the session enters reconnect backoff",
        );
        let status = session.status();
        assert_eq!(status.stats.attempts, 1);
        assert_eq!(status.stats.successful_connections, 1);
        assert!(status.last_error.is_some());
        let stopped_at = Instant::now();
        session.stop();
        let outcome = session.join();
        assert!(
            stopped_at.elapsed() < Duration::from_secs(1),
            "stop during the 2 s backoff took {:?}",
            stopped_at.elapsed()
        );
        server.join().expect("mock live server thread");
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        assert!(outcome.last_error.is_none());
        assert_eq!(outcome.stats.attempts, 1);
        assert_eq!(outcome.stats.successful_connections, 1);
    }

    #[test]
    fn live_events_bridge_into_the_segment_actor_and_xml() {
        let (address, server) = spawn_live_ws_server(1, |_, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["key"], TEST_TOKEN);
            connection.send_auth_reply(0);
            let events = [
                chat_json("bridge chat", 7, 1_767_000_000_000),
                gift_json("bridge-tid", 8, "辣条", 3, 1_767_000_005),
                interact_json(9, "carol", 1_767_000_009),
                r#"{"cmd":"PREPARING"}"#.to_string(),
            ];
            let refs: Vec<&str> = events.iter().map(String::as_str).collect();
            connection.send_compressed_notifications(&refs);
            connection.wait_until_client_closes();
        });
        let options = test_capture_options(true);
        let actor = Arc::new(DanmakuSegmentActor::spawn(options.clone()).expect("actor starts"));
        let directory = tempfile::tempdir().expect("temp dir");
        let opened = actor
            .open_segment(SegmentOpen::new(
                "live-bridge",
                1,
                0,
                directory.path().join("part.mp4"),
                host_tick_ms(),
                Utc::now().timestamp_millis(),
            ))
            .expect("segment opens");
        assert!(opened.temp_created);
        let config = LiveSessionConfig::new(options)
            .with_retry(test_retry(Some(1)))
            .with_timeouts(test_timeouts())
            .with_endpoints([ws_endpoint(address)])
            .with_identity(DanmakuIdentity::authenticated(0, TEST_TOKEN));
        let actor_for_sink = Arc::clone(&actor);
        let session = DanmakuLiveSession::start_inner(
            config,
            move |event| {
                // Fire-and-forget: the actor queue is the event ingress.
                let _ = actor_for_sink.enqueue_event(event);
            },
            test_client_config(),
        )
        .expect("live session starts");
        wait_until(
            || session.status().stats.events_delivered == 4,
            Duration::from_secs(15),
            "all bridged events are delivered",
        );
        actor.barrier().expect("actor barrier");
        let stats = actor.stats().expect("actor stats");
        assert_eq!(stats.events_received, 4);
        assert_eq!(stats.accepted, 2, "chat and gift are accepted recordable kinds");
        assert_eq!(
            stats.ignored_non_recordable, 2,
            "interact and room status are delivered to the actor and counted there"
        );
        assert_eq!(stats.pending_rows, 2);
        assert_eq!(stats.by_kind.chat, 1);
        assert_eq!(stats.by_kind.gift, 1);
        assert_eq!(stats.by_kind.interact, 0);
        assert_eq!(stats.raw_events_with_raw, 2);
        session.stop();
        let outcome = session.join();
        assert_eq!(outcome.stop_reason, LiveStopReason::Requested);
        server.join().expect("mock live server thread");

        actor
            .accept_segment(1, host_tick_ms(), SegmentMediaProbe::MediaPresent)
            .expect("accept");
        let records = actor.drain_records().expect("drain records");
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert!(record.is_sealed());
        assert_eq!(record.rows, 2);
        assert_eq!(record.by_kind.chat, 1);
        assert_eq!(record.by_kind.gift, 1);
        let xml = std::fs::read_to_string(&record.xml_path).expect("read sealed XML");
        assert!(xml.contains(" raw=\"1\""));
        assert!(xml.contains("<d "));
        assert!(xml.contains("<gift "));
        assert!(xml.contains("bridge chat"));
        assert!(xml.contains("辣条"));
        assert!(!xml.contains("<interact"));
        let summary = actor.session_end(host_tick_ms()).expect("session end");
        assert!(summary.succeeded);
        assert_eq!(summary.stats.sealed_segments, 1);
        assert_eq!(summary.stats.written_total, 2);
        assert_eq!(summary.stats.events_received, 4);
        assert!(actor.drain_records().expect("drain after end").is_empty());
        drop(actor);
    }

    #[test]
    fn invalid_configuration_is_rejected_before_a_worker_is_spawned() {
        let mut zero_room = test_capture_options(false);
        zero_room.room_id = 0;
        let error = LiveSessionConfig::new(zero_room)
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("room_id"), "{error}");

        let error = LiveSessionConfig::new(test_capture_options(false))
            .with_endpoints(Vec::<String>::new())
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("endpoints"), "{error}");

        let error = LiveSessionConfig::new(test_capture_options(false))
            .with_endpoints(["ws://example.com/sub"])
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("wss://"), "{error}");

        let error = LiveSessionConfig::new(test_capture_options(false))
            .with_identity(DanmakuIdentity::authenticated(42, ""))
            .validate()
            .unwrap_err()
            .to_string();
        assert!(error.contains("identity.token"), "{error}");

        let mut bad_retry = test_retry(None);
        bad_retry.initial_backoff = Duration::ZERO;
        assert!(LiveSessionConfig::new(test_capture_options(false))
            .with_retry(bad_retry)
            .validate()
            .is_err());

        let mut bad_timeouts = test_timeouts();
        bad_timeouts.heartbeat = Duration::from_secs(40);
        bad_timeouts.idle = Duration::from_secs(30);
        assert!(LiveSessionConfig::new(test_capture_options(false))
            .with_timeouts(bad_timeouts)
            .validate()
            .is_err());

        let result = DanmakuLiveSession::start(
            LiveSessionConfig::new(test_capture_options(false))
                .with_endpoints(Vec::<String>::new()),
            |_| {},
        );
        assert!(matches!(result, Err(LiveSessionError::Config(_))));
    }
}
