// BiliLiveLoom danmaku engine — independent implementation.
//
// Bilibili connection lifecycle concepts follow biliup's danmaku crate
// (https://github.com/biliup/biliup), dual-licensed MIT OR Apache-2.0, and the
// XML capture conventions used by BiliLiveLoom. This file is part of
// BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Blocking recorder handle, worker thread and event model.
//!
//! The worker is deliberately small: one thread, one blocking TLS socket, one
//! XML writer. There is no event queue in memory; events are handed to the
//! caller's callback synchronously. Backoff waiting uses a condition variable
//! so stop requests wake it immediately. For the whole time a connection
//! attempt owns a socket, a stop request also shuts that socket down so blocked
//! TLS/WebSocket reads and writes return at once. WebSocket reads additionally
//! check the stop flag and their deadline before every read, so a peer that
//! trickles a partial frame cannot outlive a stop request, the auth deadline or
//! the idle timeout.
//!
//! Two blocking steps sit outside that wake-up mechanism: the operating
//! system's DNS lookup and an in-flight anonymous-token HTTP request. This
//! crate imposes **no deadline or cancellation on the OS DNS lookup** (the
//! standard library exposes none), so `stop()` returns immediately but
//! `join()`/`Drop` can wait for a resolver call to return; `timeouts.connect`
//! bounds each TCP connect after resolution, not the lookup itself. The token
//! HTTP request uses the configured request timeouts but is not interrupted by
//! a stop request; its DNS lookup is an OS lookup as well. See the README for
//! the same caveat.

use crate::auth::generate_buvid3;
use crate::backoff::ReconnectBackoff;
use crate::config::{ConfigError, RecorderConfig};
use crate::message::DanmakuMessage;
use crate::protocol::{self, DecodeLimits};
use crate::token::TokenSource;
use crate::ws::{self, Endpoint, WsError, WsEvent, WsLimits, WsStream};
use crate::xml::XmlWriter;
use chrono::Utc;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Socket read timeout while connected. Each wake-up lets the worker check the
/// stop flag, the heartbeat schedule and the idle deadline. Stop requests
/// normally wake a blocked read earlier via a socket shutdown; this interval is
/// only the upper bound on how long an idle worker sleeps between checks.
const READ_POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Why a connection attempt or an established connection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisconnectReason {
    /// DNS resolution, TCP connect, TLS handshake or WebSocket upgrade failed.
    Connection(String),
    /// Bilibili answered the auth packet with a non-zero code.
    AuthRejected {
        /// Numeric `code` from the auth reply.
        code: i64,
    },
    /// WebSocket or Bilibili packet framing/decoding failed. The connection is
    /// dropped so a desynchronised stream can never be interpreted further.
    Protocol(String),
    /// The peer closed the connection, either with a WebSocket close frame or
    /// by closing the transport.
    UpstreamClosed,
    /// No inbound message arrived within [`crate::Timeouts::idle`].
    IdleTimeout,
    /// The XML writer failed. This is fatal: the recorder stops and does not
    /// retry, because a new connection would write to the same broken capture.
    Writer(String),
}

impl DisconnectReason {
    /// `true` when reconnecting cannot help and the recorder must stop.
    pub fn is_fatal(&self) -> bool {
        matches!(self, Self::Writer(_))
    }
}

impl fmt::Display for DisconnectReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection(message) => write!(f, "connection error: {message}"),
            Self::AuthRejected { code } => write!(
                f,
                "Bilibili authentication was rejected with code {code}"
            ),
            Self::Protocol(message) => write!(f, "protocol error: {message}"),
            Self::UpstreamClosed => f.write_str("connection closed by the server"),
            Self::IdleTimeout => f.write_str("no data received before the idle timeout"),
            Self::Writer(message) => write!(f, "XML writer error: {message}"),
        }
    }
}

/// Why the recorder stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// [`Recorder::stop`] was called (or the handle was dropped).
    Requested,
    /// The configured retry budget was exhausted.
    RetriesExhausted,
    /// A fatal error (XML writer or finalization failure) ended the session.
    Fatal,
}

/// Final result of one recording session, returned by [`Recorder::join`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecorderOutcome {
    /// Room id from the configuration.
    pub room_id: u64,
    /// Display name from the configuration (unsanitized).
    pub room_name: String,
    /// Final, uniquely chosen XML path. The file is finalized and flushed.
    pub file_path: PathBuf,
    /// Session clock origin in Unix milliseconds, as persisted in the XML root
    /// attribute `recording_start_time_ms`.
    pub origin_unix_ms: i64,
    /// Number of `<d>` rows written across all connections of this session.
    pub messages_recorded: u64,
    /// Number of connection attempts made.
    pub attempts: u32,
    /// Why the session ended.
    pub stop_reason: StopReason,
    /// Last connection failure for `RetriesExhausted`/`Fatal` sessions; `None`
    /// for a requested stop and for recovered earlier failures.
    pub last_error: Option<String>,
    /// `true` when an authenticated token attempt failed and the recorder fell
    /// back to the anonymous token flow because `anonymous_fallback` was
    /// enabled. The session still connected anonymously; optional `ts_src` and
    /// content options are unaffected. Always `false` when no credentials were
    /// configured or the fallback was disabled.
    pub auth_degraded: bool,
}

/// Progress events delivered to the callback, in order, on the worker thread.
///
/// A session that is stopped while connected emits `Connecting`, `Connected`,
/// then `Stopped` (no `Disconnected` for the requested stop). A failed attempt
/// emits `Disconnected`; if another attempt follows it is preceded by a new
/// `Connecting`, and `Disconnected.retry_in` carries the delay to that attempt
/// (`None` when the retry budget is exhausted or the error is fatal). Every
/// session ends with exactly one `Stopped`, which repeats the final XML path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderEvent {
    /// A connection attempt is about to start. `attempt` starts at 1 and counts
    /// all attempts in the session.
    Connecting {
        room_id: u64,
        attempt: u32,
        endpoint: String,
    },
    /// TCP/TLS/WebSocket are up and Bilibili accepted the auth packet.
    Connected {
        room_id: u64,
        attempt: u32,
        endpoint: String,
        file_path: PathBuf,
        origin_unix_ms: i64,
    },
    /// An attempt or an established connection ended and the recorder is done
    /// with it. `retry_in` is `Some(delay)` when a retry is scheduled.
    Disconnected {
        room_id: u64,
        attempt: u32,
        reason: DisconnectReason,
        retry_in: Option<Duration>,
    },
    /// The session is over and the XML file has been finalized.
    Stopped {
        room_id: u64,
        file_path: PathBuf,
        origin_unix_ms: i64,
        messages: u64,
        reason: StopReason,
        attempts: u32,
        last_error: Option<String>,
    },
}

/// Failure to create a recorder (configuration, capture file or thread setup).
#[derive(Debug)]
pub enum Error {
    /// The configuration was rejected by [`RecorderConfig::validate`].
    Config(ConfigError),
    /// File-system or thread creation failed; `context` names the operation.
    Io {
        context: &'static str,
        source: io::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => write!(f, "invalid danmaku recorder configuration: {error}"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Io { source, .. } => Some(source),
        }
    }
}

impl From<ConfigError> for Error {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

type EventSink = Box<dyn Fn(RecorderEvent) + Send>;
type TlsStream = StreamOwned<ClientConnection, TcpStream>;
type SessionWs = WsStream<TlsStream>;

/// Shared state between the public handle and the worker thread.
struct SharedControl {
    stop: AtomicBool,
    wait_lock: Mutex<()>,
    wait_cv: Condvar,
    socket: Mutex<Option<TcpStream>>,
    connected: AtomicBool,
    auth_degraded: AtomicBool,
    messages: AtomicU64,
    attempts: AtomicU32,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl SharedControl {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            wait_lock: Mutex::new(()),
            wait_cv: Condvar::new(),
            socket: Mutex::new(None),
            connected: AtomicBool::new(false),
            auth_degraded: AtomicBool::new(false),
            messages: AtomicU64::new(0),
            attempts: AtomicU32::new(0),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Request a stop. Safe to call repeatedly and from any thread; never
    /// blocks on I/O. Wakes a worker waiting in backoff and shuts down the
    /// current socket so a blocked read/write/connect returns promptly.
    fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        {
            // Taking the lock closes the race with `wait` between its predicate
            // check and entering `wait_timeout_while`.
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
        // If the handle cannot be duplicated, the attempt still proceeds: the
        // stop flag is checked before every WebSocket read and the polled read
        // timeout bounds how long a read can block. A duplicate normally
        // exists, and then request_stop() interrupts reads/writes immediately.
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

/// RAII owner of the stop-path socket clone. It stays alive for the entire
/// authenticated connection attempt, so a stop request can interrupt reads and
/// writes for as long as the attempt owns the socket, not just during the
/// handshake. Dropping it detaches the clone when the attempt ends.
struct SocketRegistration {
    shared: Arc<SharedControl>,
}

impl Drop for SocketRegistration {
    fn drop(&mut self) {
        *lock(&self.shared.socket) = None;
    }
}

/// Handle to a running recorder. Dropping it stops and joins the worker, so
/// the XML file is finalized before the handle disappears. An in-progress OS
/// DNS lookup cannot be interrupted and may delay `join`/`Drop`; see the
/// module documentation.
pub struct Recorder {
    shared: Arc<SharedControl>,
    thread: Option<JoinHandle<RecorderOutcome>>,
    room_id: u64,
    room_name: String,
    file_path: PathBuf,
    origin_unix_ms: i64,
}

impl fmt::Debug for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recorder")
            .field("room_id", &self.room_id)
            .field("room_name", &self.room_name)
            .field("file_path", &self.file_path)
            .field("origin_unix_ms", &self.origin_unix_ms)
            .field("running", &self.is_running())
            .finish()
    }
}

impl Recorder {
    /// Start an anonymous public-room recorder with no callback. Progress can
    /// still be observed through the handle getters, `join`, and the XML file;
    /// use [`Self::start_with_callback`] to receive [`RecorderEvent`]s.
    pub fn start(config: RecorderConfig) -> Result<Self, Error> {
        Self::start_with_callback(config, |_| {})
    }

    /// Start a recorder and deliver [`RecorderEvent`]s to `on_event`.
    ///
    /// The callback runs synchronously on the recorder's worker thread. Keep it
    /// short and non-blocking; a panic is contained and the recording
    /// continues. Returning from this function means the unique capture file
    /// exists, its header and clock origin are flushed, and the worker thread
    /// is running.
    pub fn start_with_callback<F>(config: RecorderConfig, on_event: F) -> Result<Self, Error>
    where
        F: Fn(RecorderEvent) + Send + 'static,
    {
        Self::start_inner(config, on_event, default_tls_config())
    }

    fn start_inner<F>(
        config: RecorderConfig,
        on_event: F,
        tls: Arc<ClientConfig>,
    ) -> Result<Self, Error>
    where
        F: Fn(RecorderEvent) + Send + 'static,
    {
        config.validate()?;
        let origin_unix_ms = Utc::now().timestamp_millis();
        let writer =
            XmlWriter::create(&config.output, &config.room_name, config.room_id, origin_unix_ms)
                .map_err(|source| Error::Io {
                    context: "create danmaku capture file",
                    source,
                })?;
        let file_path = writer.file_path().to_path_buf();

        let shared = Arc::new(SharedControl::new());
        let worker_shared = Arc::clone(&shared);
        let room_id = config.room_id;
        let room_name = config.room_name.clone();
        let callback: EventSink = Box::new(on_event);
        let thread_name = format!("bililiveloom-danmaku-{room_id}");
        let handle = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                worker(
                    config,
                    worker_shared,
                    writer,
                    origin_unix_ms,
                    callback,
                    tls,
                )
            })
            .map_err(|source| Error::Io {
                context: "spawn danmaku recorder thread",
                source,
            })?;

        Ok(Self {
            shared,
            thread: Some(handle),
            room_id,
            room_name,
            file_path,
            origin_unix_ms,
        })
    }

    /// Ask the worker to stop. This is non-blocking: it only raises a flag,
    /// wakes a backoff wait, shuts down the current socket and is checked
    /// before every WebSocket read. The worker finalizes the XML and emits
    /// [`RecorderEvent::Stopped`]; call [`Self::join`] to wait for that. An
    /// in-progress OS DNS lookup or token HTTP request cannot be interrupted.
    pub fn stop(&self) {
        self.shared.request_stop();
    }

    /// Wait for the worker to finish and return the final outcome. This calls
    /// [`Self::stop`] first, so it is equivalent to "stop now and wait". The
    /// XML file is finalized and flushed before this returns. Completion may
    /// be delayed by an in-progress OS DNS lookup (see the module docs).
    pub fn join(mut self) -> RecorderOutcome {
        self.stop();
        match self.thread.take() {
            Some(handle) => self.finish(handle),
            // `join` consumes the handle, so this cannot normally happen.
            None => self.panic_outcome(),
        }
    }

    fn finish(&self, handle: JoinHandle<RecorderOutcome>) -> RecorderOutcome {
        match handle.join() {
            Ok(outcome) => outcome,
            // A panic in the worker is not expected (callbacks are caught and
            // the worker avoids panicking paths), but never propagate it from
            // join/Drop. XmlWriter::drop already made a best-effort `</i>`.
            Err(_) => self.panic_outcome(),
        }
    }

    fn panic_outcome(&self) -> RecorderOutcome {
        RecorderOutcome {
            room_id: self.room_id,
            room_name: self.room_name.clone(),
            file_path: self.file_path.clone(),
            origin_unix_ms: self.origin_unix_ms,
            messages_recorded: self.shared.messages.load(Ordering::SeqCst),
            attempts: self.shared.attempts.load(Ordering::SeqCst),
            stop_reason: StopReason::Fatal,
            last_error: Some("danmaku recorder thread panicked".into()),
            auth_degraded: self.shared.auth_degraded.load(Ordering::SeqCst),
        }
    }

    /// The unique XML path reserved for this session. Available immediately
    /// after `start`, even before the first connection succeeds.
    pub fn output_path(&self) -> &Path {
        &self.file_path
    }

    /// The session clock origin (Unix milliseconds) persisted in the XML root
    /// attribute `recording_start_time_ms`.
    pub fn origin_unix_ms(&self) -> i64 {
        self.origin_unix_ms
    }

    /// The configured room id.
    pub fn room_id(&self) -> u64 {
        self.room_id
    }

    /// The configured display name (not the sanitized file-name stem).
    pub fn room_name(&self) -> &str {
        &self.room_name
    }

    /// `true` while the worker thread has not finished.
    pub fn is_running(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    /// `true` after a successful authentication and before the connection ends.
    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::SeqCst)
    }

    /// `true` if at least one attempt fell back from authenticated token
    /// acquisition to the anonymous flow.
    pub fn auth_degraded(&self) -> bool {
        self.shared.auth_degraded.load(Ordering::SeqCst)
    }

    /// Whether a stop has been requested.
    pub fn is_stop_requested(&self) -> bool {
        self.shared.is_stopped()
    }

    /// Number of `<d>` rows written so far.
    pub fn messages_recorded(&self) -> u64 {
        self.shared.messages.load(Ordering::SeqCst)
    }

    /// Number of connection attempts started so far.
    pub fn attempts(&self) -> u32 {
        self.shared.attempts.load(Ordering::SeqCst)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
        if let Some(handle) = self.thread.take() {
            let _ = self.finish(handle);
        }
    }
}

/// Build the production TLS client configuration (webpki roots, no client
/// certificate). One instance is created per session and reused for every
/// reconnect.
#[allow(deprecated)]
fn default_tls_config() -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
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

fn emit(callback: &EventSink, event: RecorderEvent) {
    // A callback panic must not kill the recording thread and lose the XML
    // document, so it is contained like any other external failure.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(event)));
}

fn is_timeout_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn ws_reason(error: WsError) -> DisconnectReason {
    match error {
        WsError::Eof => DisconnectReason::UpstreamClosed,
        WsError::Io(error) => DisconnectReason::Connection(format!("connection I/O error: {error}")),
        WsError::Handshake(message) => {
            DisconnectReason::Connection(format!("WebSocket handshake failed: {message}"))
        }
        WsError::Protocol(message) => DisconnectReason::Protocol(message),
        WsError::TooLarge(message) => DisconnectReason::Protocol(message),
        WsError::InvalidUtf8 => {
            DisconnectReason::Protocol("text frame is not valid UTF-8".into())
        }
        WsError::Rng => DisconnectReason::Connection("secure random generator failed".into()),
        WsError::Stopped => {
            DisconnectReason::Connection("connection interrupted by a stop request".into())
        }
        WsError::TimedOut => DisconnectReason::Connection("WebSocket read deadline exceeded".into()),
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

enum AttemptEnd {
    Stopped,
    Failed(DisconnectReason),
}

enum ConnectFailure {
    Stopped,
    Failed(DisconnectReason),
}

impl From<DisconnectReason> for ConnectFailure {
    fn from(reason: DisconnectReason) -> Self {
        Self::Failed(reason)
    }
}

/// One worker session tied to one XML writer and one clock origin.
struct Session<'a> {
    config: &'a RecorderConfig,
    shared: &'a Arc<SharedControl>,
    writer: &'a mut XmlWriter,
    callback: &'a EventSink,
    tls: &'a Arc<ClientConfig>,
    decode_limits: &'a DecodeLimits,
    ws_limits: WsLimits,
    /// Identity for this attempt. An empty token means "fetch an anonymous
    /// token before connecting"; a caller-supplied token is used as-is.
    identity: crate::config::DanmakuIdentity,
    token_source: &'a mut TokenSource,
}

impl Session<'_> {
    /// Run one connection attempt and, if authenticated, keep recording until
    /// it fails or a stop is requested.
    fn run_attempt(
        &mut self,
        raw_endpoint: &str,
        endpoint: &Endpoint,
        attempt: u32,
        origin_unix_ms: i64,
        backoff: &mut ReconnectBackoff,
    ) -> AttemptEnd {
        let room_id = self.config.room_id;
        if self.identity.token.is_empty() {
            let fetched = if let Some(credentials) = self.config.credentials.as_ref() {
                match self
                    .token_source
                    .authenticated_danmu_token(room_id, credentials)
                {
                    Ok(token) => {
                        self.identity.uid = credentials.uid();
                        self.identity.buvid = credentials.request_buvid3();
                        Ok(token)
                    }
                    // Auth acquisition failed: public rooms may still be
                    // readable anonymously. This is recorded so the caller can
                    // distinguish an anonymous session caused by a
                    // rejected/expired account from a deliberate anonymous
                    // configuration. No cookie/token is included in either
                    // error message.
                    Err(error) if self.config.anonymous_fallback => {
                        self.shared.auth_degraded.store(true, Ordering::SeqCst);
                        self.token_source
                            .anonymous_danmu_token(room_id)
                            .map_err(|fallback_error| {
                                format!(
                                    "authenticated token acquisition failed ({error}); anonymous fallback failed ({fallback_error})"
                                )
                            })
                    }
                    Err(error) => Err(format!("fetch authenticated danmaku token: {error}")),
                }
            } else {
                self.token_source
                    .anonymous_danmu_token(room_id)
                    .map_err(|error| format!("fetch anonymous danmaku token: {error}"))
            };
            match fetched {
                Ok(token) => self.identity.token = token.token().to_owned(),
                Err(error) => return AttemptEnd::Failed(DisconnectReason::Connection(error)),
            }
        }
        // Reference clients include a `buvid` in the auth body; without one
        // some server edges stop delivering most notifications shortly after
        // the connection opens. Generate a local one when the caller/account
        // did not supply one.
        if self.identity.buvid.is_empty() {
            self.identity.buvid = generate_buvid3();
        }
        if self.shared.is_stopped() {
            return AttemptEnd::Stopped;
        }
        // The second tuple element keeps the stop-path socket clone registered
        // for the whole attempt; it detaches when this function returns.
        let (mut stream, _socket_registration) = match self.connect(endpoint) {
            Ok(connection) => connection,
            Err(ConnectFailure::Stopped) => return AttemptEnd::Stopped,
            Err(ConnectFailure::Failed(reason)) => return AttemptEnd::Failed(reason),
        };

        // Authentication is complete: the session is connected.
        self.shared.connected.store(true, Ordering::SeqCst);
        backoff.reset();
        emit(
            self.callback,
            RecorderEvent::Connected {
                room_id,
                attempt,
                endpoint: raw_endpoint.to_owned(),
                file_path: self.writer.file_path().to_path_buf(),
                origin_unix_ms,
            },
        );

        let heartbeat_interval = self.config.timeouts.heartbeat;
        // Prime the connection with an immediate heartbeat, as the reference
        // web client and BililiveRecorder do. Some server edges only start
        // delivering notifications after the first heartbeat has been seen.
        if let Err(error) = stream.send_binary(&protocol::heartbeat_packet()) {
            return AttemptEnd::Failed(ws_reason(error));
        }
        let mut next_heartbeat = Instant::now() + heartbeat_interval;
        let mut last_receive = Instant::now();
        loop {
            if self.shared.is_stopped() {
                let _ = stream.send_close(1000);
                return AttemptEnd::Stopped;
            }
            // Timer-driven flush: a row written just after the previous flush
            // is otherwise only flushed by the next row or by finalization.
            // Every poll tick (including idle read timeouts) reaches this
            // point, so buffered rows become visible within ~1 s.
            if let Err(error) = self.writer.flush_if_due() {
                return AttemptEnd::Failed(DisconnectReason::Writer(format!(
                    "flush danmaku XML: {error}"
                )));
            }
            let now = Instant::now();
            if now.saturating_duration_since(last_receive) >= self.config.timeouts.idle {
                return AttemptEnd::Failed(DisconnectReason::IdleTimeout);
            }
            if now >= next_heartbeat {
                if let Err(error) = stream.send_binary(&protocol::heartbeat_packet()) {
                    return AttemptEnd::Failed(ws_reason(error));
                }
                // Schedule from "now" instead of accumulating missed ticks, so
                // a slow write or a long poll can never cause a heartbeat burst.
                next_heartbeat = Instant::now() + heartbeat_interval;
            }

            // The WebSocket reader checks stop and this deadline before every
            // socket read. A peer that trickles a partial frame can therefore
            // neither postpone the idle timeout nor ignore a stop request.
            let idle_deadline = last_receive + self.config.timeouts.idle;
            match stream.next_event_until(idle_deadline, &self.shared.stop) {
                Ok(Some(WsEvent::Binary(payload))) => {
                    last_receive = Instant::now();
                    let received_at_ms = Utc::now().timestamp_millis();
                    let packets = match protocol::decode_message(&payload, self.decode_limits) {
                        Ok(packets) => packets,
                        Err(error) => {
                            // Malformed Bilibili framing is a WebSocket
                            // application-level protocol error: close with 1002.
                            let _ = stream.send_close(1002);
                            return AttemptEnd::Failed(DisconnectReason::Protocol(
                                error.to_string(),
                            ));
                        }
                    };
                    for packet in packets {
                        if packet.operation != protocol::OP_NOTIFICATION {
                            continue;
                        }
                        // Malformed notifications and non-chat commands are
                        // ignored; they do not end the connection. Only text
                        // DANMU_MSG produces XML rows.
                        let Some(message) =
                            DanmakuMessage::from_json_slice(&packet.body, received_at_ms)
                        else {
                            continue;
                        };
                        if let Err(error) = self.writer.write_danmaku(&message) {
                            return AttemptEnd::Failed(DisconnectReason::Writer(format!(
                                "write danmaku XML: {error}"
                            )));
                        }
                        self.shared
                            .messages
                            .store(self.writer.messages(), Ordering::Relaxed);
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
                    return AttemptEnd::Failed(DisconnectReason::UpstreamClosed);
                }
                Ok(None) => {}
                Err(WsError::Stopped) => {
                    let _ = stream.send_close(1000);
                    return AttemptEnd::Stopped;
                }
                Err(WsError::TimedOut) => {
                    return AttemptEnd::Failed(DisconnectReason::IdleTimeout);
                }
                Err(error) => {
                    // A stop request shuts the socket down, which surfaces as a
                    // read error. That is an orderly stop, not a disconnect.
                    if self.shared.is_stopped() {
                        return AttemptEnd::Stopped;
                    }
                    // Best-effort RFC 6455 close for protocol-level failures
                    // (1002 protocol error, 1007 invalid UTF-8, 1009 too big).
                    if let Some(code) = close_code_for(&error) {
                        let _ = stream.send_close(code);
                    }
                    return AttemptEnd::Failed(ws_reason(error));
                }
            }
        }
    }

    /// Resolve, connect, upgrade to TLS/WebSocket and authenticate. `Stopped`
    /// means a stop request interrupted the handshake.
    fn connect(
        &self,
        endpoint: &Endpoint,
    ) -> Result<(SessionWs, SocketRegistration), ConnectFailure> {
        if self.shared.is_stopped() {
            return Err(ConnectFailure::Stopped);
        }
        let addresses = (endpoint.host.as_str(), endpoint.port)
            .to_socket_addrs()
            .map_err(|error| {
                ConnectFailure::Failed(DisconnectReason::Connection(format!(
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
            return Err(ConnectFailure::Failed(DisconnectReason::Connection(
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
        let result = self.upgrade_and_authenticate(tcp, endpoint);
        if self.shared.is_stopped() {
            return Err(ConnectFailure::Stopped);
        }
        result.map(|stream| (stream, socket_registration))
    }

    /// Socket read timeout used while polling during authentication and the
    /// main loop. It is short enough to notice stop/deadlines without relying
    /// on socket shutdown, but never longer than the configured idle or auth
    /// budgets, so a silent peer cannot stretch either deadline by much.
    fn poll_interval(&self) -> Duration {
        READ_POLL_INTERVAL
            .min(self.config.timeouts.idle)
            .min(self.config.timeouts.handshake)
            .max(Duration::from_millis(10))
    }

    fn upgrade_and_authenticate(
        &self,
        tcp: TcpStream,
        endpoint: &Endpoint,
    ) -> Result<SessionWs, ConnectFailure> {
        let server_name = endpoint
            .server_name()
            .map_err(|error| ConnectFailure::Failed(DisconnectReason::Connection(error)))?;
        let connection = ClientConnection::new(self.tls.clone(), server_name).map_err(|error| {
            ConnectFailure::Failed(DisconnectReason::Connection(format!(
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
                return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                    "TLS handshake timed out".into(),
                )));
            }
            let remaining = (tls_deadline - now).max(Duration::from_millis(1));
            let _ = tls.sock.set_read_timeout(Some(remaining));
            let _ = tls.sock.set_write_timeout(Some(remaining));
            match tls.conn.complete_io(&mut tls.sock) {
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if is_timeout_error(&error) => {
                    return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                        "TLS handshake timed out".into(),
                    )));
                }
                Err(error) => {
                    return Err(ConnectFailure::Failed(DisconnectReason::Connection(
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
            return Err(ConnectFailure::Failed(DisconnectReason::Connection(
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
                return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                    "WebSocket upgrade response headers are too large".into(),
                )));
            }
            let now = Instant::now();
            if now >= upgrade_deadline {
                return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                    "timed out waiting for the WebSocket upgrade response".into(),
                )));
            }
            let remaining = (upgrade_deadline - now).max(Duration::from_millis(1));
            let _ = tls.sock.set_read_timeout(Some(remaining));
            match tls.read(&mut chunk) {
                Ok(0) => {
                    return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                        "connection closed during the WebSocket upgrade".into(),
                    )));
                }
                Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if is_timeout_error(&error) => {
                    return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                        "timed out waiting for the WebSocket upgrade response".into(),
                    )));
                }
                Err(error) => {
                    return Err(ConnectFailure::Failed(DisconnectReason::Connection(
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
        self.authenticate(&mut stream)?;
        Ok(stream)
    }

    /// Send the auth packet and wait for the `AUTH_REPLY`. Other inbound
    /// packets (heartbeat replies, early notifications) are ignored until the
    /// reply arrives; a rejection is reported with its non-zero code.
    fn authenticate(&self, stream: &mut SessionWs) -> Result<(), ConnectFailure> {
        let auth = protocol::auth_packet(self.config.room_id, &self.identity);
        stream
            .send_binary(&auth)
            .map_err(|error| ConnectFailure::Failed(ws_reason(error)))?;
        let deadline = Instant::now() + self.config.timeouts.handshake;
        loop {
            if self.shared.is_stopped() {
                return Err(ConnectFailure::Stopped);
            }
            if Instant::now() >= deadline {
                return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                    "timed out waiting for the Bilibili auth reply".into(),
                )));
            }
            // `next_event_until` checks stop and the auth deadline before every
            // socket read, so a peer trickling partial-frame bytes during auth
            // cannot keep the handshake alive past `timeouts.handshake`.
            match stream.next_event_until(deadline, &self.shared.stop) {
                Ok(Some(WsEvent::Binary(payload))) => {
                    let packets = match protocol::decode_message(&payload, self.decode_limits) {
                        Ok(packets) => packets,
                        Err(error) => {
                            let _ = stream.send_close(1002);
                            return Err(ConnectFailure::Failed(DisconnectReason::Protocol(
                                error.to_string(),
                            )));
                        }
                    };
                    for packet in packets {
                        if packet.operation != protocol::OP_AUTH_REPLY {
                            continue;
                        }
                        let Some(code) = auth_reply_code(&packet.body) else {
                            let _ = stream.send_close(1002);
                            return Err(ConnectFailure::Failed(DisconnectReason::Protocol(
                                "malformed Bilibili auth reply".into(),
                            )));
                        };
                        if code == 0 {
                            return Ok(());
                        }
                        return Err(ConnectFailure::Failed(DisconnectReason::AuthRejected {
                            code,
                        }));
                    }
                }
                Ok(Some(WsEvent::Ping(payload))) => {
                    stream
                        .send_pong(&payload)
                        .map_err(|error| ConnectFailure::Failed(ws_reason(error)))?;
                }
                Ok(Some(WsEvent::Close { .. })) => {
                    let _ = stream.send_close(1000);
                    return Err(ConnectFailure::Failed(DisconnectReason::UpstreamClosed));
                }
                Ok(Some(_) | None) => {}
                Err(WsError::Stopped) => return Err(ConnectFailure::Stopped),
                Err(WsError::TimedOut) => {
                    return Err(ConnectFailure::Failed(DisconnectReason::Connection(
                        "timed out waiting for the Bilibili auth reply".into(),
                    )));
                }
                Err(error) => {
                    if let Some(code) = close_code_for(&error) {
                        let _ = stream.send_close(code);
                    }
                    return Err(ConnectFailure::Failed(ws_reason(error)));
                }
            }
        }
    }
}

/// Worker entry point: one writer for the whole session, one connection loop
/// with bounded backoff, then finalize and report.
fn worker(
    config: RecorderConfig,
    shared: Arc<SharedControl>,
    writer: XmlWriter,
    origin_unix_ms: i64,
    on_event: EventSink,
    tls: Arc<ClientConfig>,
) -> RecorderOutcome {
    let room_id = config.room_id;
    let room_name = config.room_name.clone();
    let mut writer = writer;
    let decode_limits = DecodeLimits::default();
    let ws_limits = WsLimits::default();

    // start() validated the endpoints; parse defensively anyway so a future
    // caller cannot make the worker panic.
    let mut endpoints: Vec<(String, Endpoint)> = Vec::with_capacity(config.endpoints.len());
    let mut setup_error: Option<String> = None;
    for raw in &config.endpoints {
        match Endpoint::parse(raw) {
            Ok(endpoint) => endpoints.push((raw.clone(), endpoint)),
            Err(error) => {
                setup_error = Some(format!("invalid danmaku endpoint: {error}"));
                break;
            }
        }
    }
    if endpoints.is_empty() && setup_error.is_none() {
        setup_error = Some("no danmaku endpoints configured".into());
    }

    let mut attempts: u32 = 0;
    let mut stop_reason = StopReason::Requested;
    let mut last_error: Option<String> = None;

    if let Some(error) = setup_error {
        stop_reason = StopReason::Fatal;
        last_error = Some(error);
    } else {
        let mut backoff = ReconnectBackoff::new(config.retry.clone());
        let mut token_source = TokenSource::new(&config.timeouts);
        loop {
            if shared.is_stopped() {
                break;
            }
            attempts = attempts.saturating_add(1);
            shared.attempts.store(attempts, Ordering::Relaxed);
            let index = ((attempts - 1) as usize) % endpoints.len();
            let (raw_endpoint, endpoint) = &endpoints[index];
            emit(
                &on_event,
                RecorderEvent::Connecting {
                    room_id,
                    attempt: attempts,
                    endpoint: raw_endpoint.clone(),
                },
            );
            let end = {
                let mut session = Session {
                    config: &config,
                    shared: &shared,
                    writer: &mut writer,
                    callback: &on_event,
                    tls: &tls,
                    decode_limits: &decode_limits,
                    ws_limits,
                    identity: config.identity.clone(),
                    token_source: &mut token_source,
                };
                session.run_attempt(raw_endpoint, endpoint, attempts, origin_unix_ms, &mut backoff)
            };
            shared.connected.store(false, Ordering::SeqCst);

            match end {
                AttemptEnd::Stopped => break,
                AttemptEnd::Failed(reason) => {
                    // A stop request racing with a connection failure wins: no
                    // further retry and no Disconnected event for a requested
                    // shutdown.
                    if shared.is_stopped() {
                        break;
                    }
                    let reason_text = reason.to_string();
                    if reason.is_fatal() {
                        emit(
                            &on_event,
                            RecorderEvent::Disconnected {
                                room_id,
                                attempt: attempts,
                                reason,
                                retry_in: None,
                            },
                        );
                        stop_reason = StopReason::Fatal;
                        last_error = Some(reason_text);
                        break;
                    }
                    match backoff.next_delay() {
                        Some(delay) => {
                            emit(
                                &on_event,
                                RecorderEvent::Disconnected {
                                    room_id,
                                    attempt: attempts,
                                    reason,
                                    retry_in: Some(delay),
                                },
                            );
                            // Wakes immediately on stop(); otherwise waits the
                            // full bounded backoff before the next attempt.
                            if shared.wait(delay) {
                                break;
                            }
                        }
                        None => {
                            emit(
                                &on_event,
                                RecorderEvent::Disconnected {
                                    room_id,
                                    attempt: attempts,
                                    reason,
                                    retry_in: None,
                                },
                            );
                            stop_reason = StopReason::RetriesExhausted;
                            last_error = Some(reason_text);
                            break;
                        }
                    }
                }
            }
        }
    }

    finish_worker(
        &mut writer,
        &shared,
        &on_event,
        room_id,
        &room_name,
        origin_unix_ms,
        attempts,
        stop_reason,
        last_error,
    )
}

#[allow(clippy::too_many_arguments)]
fn finish_worker(
    writer: &mut XmlWriter,
    shared: &SharedControl,
    on_event: &EventSink,
    room_id: u64,
    room_name: &str,
    origin_unix_ms: i64,
    attempts: u32,
    mut stop_reason: StopReason,
    mut last_error: Option<String>,
) -> RecorderOutcome {
    if let Err(error) = writer.finalize() {
        let message = format!("failed to finalize danmaku XML: {error}");
        if stop_reason != StopReason::Fatal {
            stop_reason = StopReason::Fatal;
            last_error = Some(message);
        } else if last_error.is_none() {
            last_error = Some(message);
        }
    }
    let messages = writer.messages();
    shared.connected.store(false, Ordering::SeqCst);
    shared.messages.store(messages, Ordering::Relaxed);
    let outcome = RecorderOutcome {
        room_id,
        room_name: room_name.to_owned(),
        file_path: writer.file_path().to_path_buf(),
        origin_unix_ms,
        messages_recorded: messages,
        attempts,
        stop_reason,
        last_error: last_error.clone(),
        auth_degraded: shared.auth_degraded.load(Ordering::SeqCst),
    };
    emit(
        on_event,
        RecorderEvent::Stopped {
            room_id,
            file_path: outcome.file_path.clone(),
            origin_unix_ms,
            messages,
            reason: stop_reason,
            attempts,
            last_error,
        },
    );
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{DanmakuIdentity, RetryPolicy, Timeouts};
    use crate::ws::{FrameDecoder, WsRole};
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::net::{SocketAddr, TcpListener};
    use std::sync::mpsc::{self, Receiver};

    /// Self-signed loopback test fixture generated for this crate (see
    /// `tests/fixtures/README.md`). It covers `localhost`, `127.0.0.1` and
    /// `::1`, and is trusted only by `test_client_config`; production builds
    /// use the webpki root store.
    const TEST_CERT: &[u8] = include_bytes!("../tests/fixtures/localhost-cert.der");
    const TEST_KEY: &[u8] = include_bytes!("../tests/fixtures/localhost-key.der");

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

    fn test_retry() -> RetryPolicy {
        RetryPolicy {
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(50),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: Some(3),
        }
    }

    fn test_timeouts() -> Timeouts {
        Timeouts {
            connect: Duration::from_secs(2),
            handshake: Duration::from_secs(2),
            write: Duration::from_secs(2),
            heartbeat: Duration::from_secs(5),
            idle: Duration::from_secs(30),
        }
    }

    fn test_config(address: SocketAddr, directory: &Path, retry: RetryPolicy) -> RecorderConfig {
        test_config_with(address, directory, retry, test_timeouts())
    }

    fn test_config_with(
        address: SocketAddr,
        directory: &Path,
        retry: RetryPolicy,
        timeouts: Timeouts,
    ) -> RecorderConfig {
        RecorderConfig::new(4242, "测试/房间", directory.to_path_buf())
            .with_retry(retry)
            .with_timeouts(timeouts)
            // The mock certificate has an IP SAN for 127.0.0.1, so tests avoid
            // the IPv6 loopback attempt (and its connect-timeout delay).
            .with_endpoints([format!("wss://127.0.0.1:{}/sub", address.port())])
            // A caller-supplied token skips the real anonymous-token HTTP
            // fetch, keeping this end-to-end test fully offline.
            .with_identity(DanmakuIdentity::authenticated(0, "fixture-token"))
    }

    fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration, what: &str) {
        let deadline = Instant::now() + timeout;
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn recv_event(receiver: &Receiver<RecorderEvent>, timeout: Duration) -> RecorderEvent {
        receiver
            .recv_timeout(timeout)
            .unwrap_or_else(|error| panic!("timed out waiting for a recorder event: {error}"))
    }

    fn drain_events(receiver: &Receiver<RecorderEvent>) -> Vec<RecorderEvent> {
        receiver.try_iter().collect()
    }

    fn collect_events_until_stopped(
        receiver: &Receiver<RecorderEvent>,
        per_event_timeout: Duration,
    ) -> Vec<RecorderEvent> {
        let mut events = Vec::new();
        loop {
            let event = recv_event(receiver, per_event_timeout);
            let stopped = matches!(event, RecorderEvent::Stopped { .. });
            events.push(event);
            if stopped {
                return events;
            }
        }
    }

    /// A blocking TLS WebSocket server side for one accepted connection. It
    /// uses the same frame codec as the client (in the opposite role), so the
    /// tests also exercise masked client frames and unmasked server frames.
    struct MockConnection {
        stream: StreamOwned<rustls::ServerConnection, TcpStream>,
        decoder: FrameDecoder,
    }

    impl MockConnection {
        fn new(tcp: TcpStream, config: &Arc<rustls::ServerConfig>) -> Self {
            let _ = tcp.set_nonblocking(false);
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(10)));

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
            let mut saw_cookie = false;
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
                    saw_cookie = true;
                }
            }
            assert!(version_13, "client must send Sec-WebSocket-Version: 13");
            assert!(!saw_cookie, "the danmaku engine must never send cookies");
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
            // Keep poll timeouts short so wait helpers can enforce their own
            // deadlines without blocking on a silent socket.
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
            let event = self.read_event(Duration::from_secs(5));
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

        /// Write raw bytes, returning `false` once the client has closed the
        /// connection (expected when a stop or deadline ends a trickle test).
        fn try_write_raw(&mut self, bytes: &[u8]) -> bool {
            self.stream.write_all(bytes).is_ok() && self.stream.flush().is_ok()
        }

        /// Wait for a pong (ignoring client heartbeats). Because the client
        /// processes frames in order, a pong proves all earlier notifications
        /// were written to the XML writer.
        fn wait_for_pong(&mut self, expected: &[u8]) {
            let deadline = Instant::now() + Duration::from_secs(5);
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

        /// Consume client frames (heartbeats, the close handshake) until the
        /// client closes the connection or the deadline expires.
        fn wait_until_client_closes(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(15);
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

        /// Wait for the client's WebSocket Close frame and return its status
        /// code. Panics on a transport close before any close frame, so tests
        /// can assert that protocol errors get a best-effort close.
        fn wait_for_close_frame(&mut self, timeout: Duration) -> Option<u16> {
            let deadline = Instant::now() + timeout;
            loop {
                match self.poll_event() {
                    Ok(Some(WsEvent::Close { code, .. })) => return code,
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for the client's WebSocket Close frame"
                        );
                    }
                    Err(error) => {
                        panic!("connection ended before the client sent a Close frame: {error}")
                    }
                }
            }
        }
    }

    /// Send an incomplete WebSocket frame and then trickle payload bytes
    /// without ever completing it. The frame is an unmasked binary frame whose
    /// 16-bit length field declares 200 payload bytes; only one byte is written
    /// per interval, so the client's frame decoder always waits for more.
    /// Returns when a write fails (client stopped/timed out/closed) or after
    /// `duration`.
    fn trickle_partial_payload(connection: &mut MockConnection, duration: Duration, interval: Duration) {
        let header = [0x82u8, 126, 0x00, 200];
        if !connection.try_write_raw(&header) {
            return;
        }
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            thread::sleep(interval);
            if !connection.try_write_raw(&[0x5A]) {
                return;
            }
        }
    }

    /// Accept `connections` sequential TLS connections on a loopback port and
    /// run `handler` for each. The listener is non-blocking so a missing
    /// connection fails the server thread after 20 seconds instead of hanging
    /// the test process forever.
    fn spawn_server<F>(connections: usize, handler: F) -> (SocketAddr, JoinHandle<()>)
    where
        F: Fn(usize, &mut MockConnection) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind mock listener");
        listener
            .set_nonblocking(true)
            .expect("non-blocking mock listener");
        let address = listener.local_addr().expect("mock listener address");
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
                                "mock server timed out waiting for connection {}",
                                index + 1
                            );
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("mock accept failed: {error}"),
                    }
                };
                let mut connection = MockConnection::new(tcp, &config);
                handler(index, &mut connection);
            }
        });
        (address, handle)
    }

    #[test]
    fn records_across_reconnects_in_one_xml_and_stops_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(2, |index, connection| {
            let auth = connection.expect_auth();
            assert_eq!(auth["roomid"], 4242);
            assert_eq!(auth["uid"], 0);
            assert_eq!(auth["protover"], 2);
            assert_eq!(auth["platform"], "web");
            assert_eq!(auth["type"], 2);
            assert_eq!(auth["key"], "fixture-token");
            // The recorder supplies a locally generated buvid3 when the caller
            // did not; reference clients always send this field.
            assert!(
                auth["buvid"]
                    .as_str()
                    .is_some_and(|buvid| !buvid.is_empty() && buvid.ends_with("infoc")),
                "auth body must carry a buvid: {auth}"
            );
            connection.send_auth_reply(0);
            if index == 0 {
                connection.send_compressed_notifications(&[
                    r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1700000000100],"first & <one>",[111,"甲"]]}"#,
                    r#"{"cmd":"DANMU_MSG:4:0:2:2:2:0","info":[[0,4,18,255,1700000000200],"second \"quoted\"",[222,"乙"]]}"#,
                ]);
                // The pong is a barrier: the client processes the two
                // notifications before it answers the ping.
                connection.send_ping(b"sync");
                connection.wait_for_pong(b"sync");
                // Orderly server close: the client must see UpstreamClosed and
                // reconnect after the configured backoff.
                connection.send_close(1000);
            } else {
                connection.send_notification(
                    r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1700000000300],"third 😀",[333,"丙"]]}"#,
                );
                connection.wait_until_client_closes();
            }
        });

        let config = test_config(address, directory.path(), test_retry());
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            config,
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .expect("recorder starts");
        let file_path = recorder.output_path().to_path_buf();
        let origin_ms = recorder.origin_unix_ms();
        assert_eq!(recorder.room_id(), 4242);
        assert_eq!(recorder.room_name(), "测试/房间");
        assert!(
            file_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("测试_房间_"),
            "unexpected capture name {file_path:?}"
        );

        wait_until(
            || recorder.messages_recorded() == 3,
            Duration::from_secs(8),
            "three danmaku are recorded",
        );
        assert!(recorder.is_connected());
        assert_eq!(recorder.attempts(), 2);
        recorder.stop();
        let joined_at = Instant::now();
        let outcome = recorder.join();
        assert!(
            joined_at.elapsed() < Duration::from_secs(5),
            "stop/join took {:?}",
            joined_at.elapsed()
        );
        server.join().expect("mock server thread");

        assert_eq!(outcome.room_id, 4242);
        assert_eq!(outcome.room_name, "测试/房间");
        assert_eq!(outcome.file_path, file_path);
        assert_eq!(outcome.origin_unix_ms, origin_ms);
        assert_eq!(outcome.messages_recorded, 3);
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.stop_reason, StopReason::Requested);
        assert_eq!(outcome.last_error, None);

        let events = drain_events(&receiver);
        assert_eq!(events.len(), 6, "unexpected events: {events:#?}");
        assert!(matches!(
            &events[0],
            RecorderEvent::Connecting { room_id: 4242, attempt: 1, endpoint }
                if endpoint.contains(&address.port().to_string())
        ));
        assert!(matches!(
            &events[1],
            RecorderEvent::Connected { attempt: 1, file_path: path, origin_unix_ms, .. }
                if path == &file_path && *origin_unix_ms == origin_ms
        ));
        match &events[2] {
            RecorderEvent::Disconnected {
                attempt: 1,
                reason: DisconnectReason::UpstreamClosed,
                retry_in: Some(delay),
                ..
            } => assert_eq!(*delay, Duration::from_millis(20)),
            other => panic!("unexpected reconnect event: {other:?}"),
        }
        assert!(matches!(
            &events[3],
            RecorderEvent::Connecting { attempt: 2, .. }
        ));
        assert!(matches!(
            &events[4],
            RecorderEvent::Connected { attempt: 2, .. }
        ));
        match &events[5] {
            RecorderEvent::Stopped {
                room_id: 4242,
                file_path: path,
                origin_unix_ms,
                messages: 3,
                reason: StopReason::Requested,
                attempts: 2,
                last_error: None,
            } => {
                assert_eq!(path, &file_path);
                assert_eq!(*origin_unix_ms, origin_ms);
            }
            other => panic!("unexpected stop event: {other:?}"),
        }

        let xml = std::fs::read_to_string(&file_path).unwrap();
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\""));
        assert!(xml.contains(&format!("<i recording_start_time_ms=\"{origin_ms}\">")));
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("<d p=\"").count(), 3);
        assert!(xml.contains("first &amp; &lt;one&gt;</d>"));
        assert!(xml.contains("second \"quoted\"</d>"));
        assert!(xml.contains("third 😀</d>"));
        // One recording session (even with two connections) owns exactly one
        // capture file.
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn stop_while_connected_is_prompt_and_finalizes_the_document() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(1, |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            connection.wait_until_client_closes();
        });
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        let mut events = Vec::new();
        loop {
            let event = recv_event(&receiver, Duration::from_secs(8));
            let connected = matches!(event, RecorderEvent::Connected { .. });
            events.push(event);
            if connected {
                break;
            }
        }
        let file_path = recorder.output_path().to_path_buf();
        assert!(recorder.is_connected());
        let started = Instant::now();
        recorder.stop();
        let outcome = recorder.join();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "clean stop took {:?}",
            started.elapsed()
        );
        server.join().expect("mock server thread");

        assert_eq!(outcome.stop_reason, StopReason::Requested);
        assert_eq!(outcome.messages_recorded, 0);
        assert_eq!(outcome.attempts, 1);
        assert_eq!(outcome.file_path, file_path);
        assert_eq!(outcome.last_error, None);

        events.push(recv_event(&receiver, Duration::from_secs(1)));
        assert_eq!(events.len(), 3, "unexpected events: {events:#?}");
        assert!(matches!(
            &events[0],
            RecorderEvent::Connecting { attempt: 1, .. }
        ));
        assert!(matches!(
            &events[1],
            RecorderEvent::Connected { attempt: 1, .. }
        ));
        match &events[2] {
            RecorderEvent::Stopped {
                messages: 0,
                reason: StopReason::Requested,
                attempts: 1,
                last_error: None,
                ..
            } => {}
            other => panic!("unexpected final event: {other:?}"),
        }
        assert!(receiver.try_recv().is_err(), "unexpected extra events");

        let xml = std::fs::read_to_string(&file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("</i>").count(), 1);
        assert_eq!(xml.matches("<d ").count(), 0);
    }

    #[test]
    fn dropping_an_unjoined_recorder_stops_and_finalizes_the_xml() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(1, |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            connection.wait_until_client_closes();
        });
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            |_event| {},
            test_client_config(),
        )
        .unwrap();
        let file_path = recorder.output_path().to_path_buf();
        wait_until(
            || recorder.is_connected(),
            Duration::from_secs(8),
            "the recorder is connected",
        );
        let started = Instant::now();
        drop(recorder);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "drop took {:?}",
            started.elapsed()
        );
        server.join().expect("mock server thread");

        let xml = std::fs::read_to_string(&file_path).unwrap();
        assert!(xml.contains("<i recording_start_time_ms=\""));
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("</i>").count(), 1);
    }

    #[test]
    fn rejected_authentication_uses_the_retry_budget_then_stops() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(2, |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(-101);
            connection.wait_until_client_closes();
        });
        let retry = RetryPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: Some(1),
        };
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), retry),
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        let file_path = recorder.output_path().to_path_buf();
        let mut events = Vec::new();
        loop {
            let event = recv_event(&receiver, Duration::from_secs(8));
            let stopped = matches!(event, RecorderEvent::Stopped { .. });
            events.push(event);
            if stopped {
                break;
            }
        }
        // The session already ended on its own; join() only collects it.
        let outcome = recorder.join();
        server.join().expect("mock server thread");

        assert_eq!(outcome.stop_reason, StopReason::RetriesExhausted);
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.messages_recorded, 0);
        assert_eq!(outcome.file_path, file_path);
        let last_error = outcome.last_error.as_deref().unwrap_or("");
        assert!(last_error.contains("-101"), "unexpected error: {last_error}");

        assert_eq!(events.len(), 5, "unexpected events: {events:#?}");
        assert!(matches!(&events[0], RecorderEvent::Connecting { attempt: 1, .. }));
        match &events[1] {
            RecorderEvent::Disconnected {
                attempt: 1,
                reason: DisconnectReason::AuthRejected { code: -101 },
                retry_in: Some(delay),
                ..
            } => assert_eq!(*delay, Duration::from_millis(10)),
            other => panic!("unexpected first failure: {other:?}"),
        }
        assert!(matches!(&events[2], RecorderEvent::Connecting { attempt: 2, .. }));
        match &events[3] {
            RecorderEvent::Disconnected {
                attempt: 2,
                reason: DisconnectReason::AuthRejected { code: -101 },
                retry_in: None,
                ..
            } => {}
            other => panic!("unexpected final failure: {other:?}"),
        }
        match &events[4] {
            RecorderEvent::Stopped {
                reason: StopReason::RetriesExhausted,
                attempts: 2,
                messages: 0,
                last_error: Some(error),
                ..
            } => assert!(error.contains("-101")),
            other => panic!("unexpected stop event: {other:?}"),
        }

        let xml = std::fs::read_to_string(&file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("<d ").count(), 0);
    }

    #[test]
    fn unconnectable_endpoint_retries_then_reports_exhaustion() {
        let directory = tempfile::tempdir().unwrap();
        // Reserve a loopback port and close the listener: connections are
        // refused immediately for the duration of the test.
        let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);

        let retry = RetryPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: Some(2),
        };
        let config = RecorderConfig::new(4242, "房间", directory.path().to_path_buf())
            .with_retry(retry)
            .with_timeouts(test_timeouts())
            .with_endpoints([format!("wss://127.0.0.1:{port}/sub")]);
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            config,
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        let mut events = Vec::new();
        loop {
            let event = recv_event(&receiver, Duration::from_secs(8));
            let stopped = matches!(event, RecorderEvent::Stopped { .. });
            events.push(event);
            if stopped {
                break;
            }
        }
        let outcome = recorder.join();

        assert_eq!(outcome.stop_reason, StopReason::RetriesExhausted);
        assert_eq!(outcome.attempts, 3);
        assert_eq!(outcome.messages_recorded, 0);
        let last_error = outcome.last_error.as_deref().unwrap_or("");
        assert!(
            last_error.contains("connection error"),
            "unexpected error: {last_error}"
        );
        // Connecting, then (Disconnected, Connecting) twice, then the final
        // Disconnected with no retry, then Stopped.
        assert_eq!(events.len(), 7, "unexpected events: {events:#?}");
        let connect_attempts: Vec<u32> = events
            .iter()
            .filter_map(|event| match event {
                RecorderEvent::Connecting { attempt, .. } => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(connect_attempts, [1, 2, 3]);
        let retry_delays: Vec<Option<Duration>> = events
            .iter()
            .filter_map(|event| match event {
                RecorderEvent::Disconnected { reason, retry_in, .. } => {
                    assert!(matches!(reason, DisconnectReason::Connection(_)), "{reason:?}");
                    Some(*retry_in)
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            retry_delays,
            [
                Some(Duration::from_millis(10)),
                Some(Duration::from_millis(10)),
                None
            ]
        );
        assert!(matches!(
            events.last(),
            Some(RecorderEvent::Stopped {
                reason: StopReason::RetriesExhausted,
                attempts: 3,
                ..
            })
        ));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn malformed_packets_disconnect_and_reconnect_into_the_same_capture() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(2, |index, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            if index == 0 {
                // A valid WebSocket binary frame whose Bilibili payload is
                // truncated: the header declares 64 bytes but only 16 exist.
                let mut truncated = vec![0u8; 16];
                truncated[0..4].copy_from_slice(&64u32.to_be_bytes());
                truncated[4..6].copy_from_slice(&16u16.to_be_bytes());
                truncated[8..12].copy_from_slice(&protocol::OP_NOTIFICATION.to_be_bytes());
                connection.send_binary(&truncated);
                // Malformed Bilibili framing must be answered with RFC 6455
                // close code 1002 (protocol error) before the socket is dropped.
                assert_eq!(
                    connection.wait_for_close_frame(Duration::from_secs(3)),
                    Some(1002)
                );
            } else {
                connection.send_notification(
                    r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1700000000400],"after recovery",[444,"丁"]]}"#,
                );
                connection.wait_until_client_closes();
            }
        });
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        wait_until(
            || recorder.messages_recorded() == 1,
            Duration::from_secs(8),
            "the post-reconnect message is recorded",
        );
        recorder.stop();
        let outcome = recorder.join();
        server.join().expect("mock server thread");

        assert_eq!(outcome.stop_reason, StopReason::Requested);
        assert_eq!(outcome.attempts, 2);
        assert_eq!(outcome.messages_recorded, 1);

        let events = drain_events(&receiver);
        assert_eq!(events.len(), 6, "unexpected events: {events:#?}");
        match &events[2] {
            RecorderEvent::Disconnected {
                attempt: 1,
                reason: DisconnectReason::Protocol(message),
                retry_in: Some(delay),
                ..
            } => {
                assert!(message.contains("truncated"), "unexpected reason: {message}");
                assert_eq!(*delay, Duration::from_millis(20));
            }
            other => panic!("unexpected protocol failure event: {other:?}"),
        }
        assert!(matches!(&events[3], RecorderEvent::Connecting { attempt: 2, .. }));
        assert!(matches!(&events[4], RecorderEvent::Connected { attempt: 2, .. }));
        let xml = std::fs::read_to_string(&outcome.file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("<d p=\"").count(), 1);
        assert!(xml.contains("after recovery</d>"));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_panicking_callback_does_not_interrupt_recording() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(1, |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            connection.send_notification(
                r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1700000000500],"still recorded",[555,"戊"]]}"#,
            );
            connection.wait_until_client_closes();
        });
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            |_event| panic!("intentional callback panic"),
            test_client_config(),
        )
        .unwrap();
        wait_until(
            || recorder.messages_recorded() == 1,
            Duration::from_secs(8),
            "the message is recorded despite panicking callbacks",
        );
        let outcome = recorder.join();
        server.join().expect("mock server thread");

        assert_eq!(outcome.stop_reason, StopReason::Requested);
        assert_eq!(outcome.messages_recorded, 1);
        assert_eq!(outcome.attempts, 1);
        let xml = std::fs::read_to_string(&outcome.file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert!(xml.contains("still recorded</d>"));
    }

    #[test]
    fn stop_and_join_are_prompt_while_peer_trickles_a_partial_frame() {
        let directory = tempfile::tempdir().unwrap();
        let trickling = Arc::new(AtomicBool::new(false));
        let server_trickling = Arc::clone(&trickling);
        let (address, server) = spawn_server(1, move |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            server_trickling.store(true, Ordering::SeqCst);
            // An incomplete 200-byte binary frame, one payload byte per tick.
            trickle_partial_payload(connection, Duration::from_secs(3), Duration::from_millis(10));
        });
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        loop {
            match recv_event(&receiver, Duration::from_secs(8)) {
                RecorderEvent::Connecting { .. } => {}
                RecorderEvent::Connected { .. } => break,
                other => panic!("unexpected event before connection: {other:?}"),
            }
        }
        wait_until(
            || trickling.load(Ordering::SeqCst),
            Duration::from_secs(2),
            "the server starts trickling a partial frame",
        );
        // Let the client consume at least one trickled byte before stopping.
        thread::sleep(Duration::from_millis(60));
        assert!(recorder.is_connected());

        let started = Instant::now();
        recorder.stop();
        let outcome = recorder.join();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "stop+join took {elapsed:?} while a partial frame was trickling"
        );
        assert_eq!(outcome.stop_reason, StopReason::Requested);
        assert_eq!(outcome.attempts, 1);
        assert_eq!(outcome.messages_recorded, 0);
        server.join().expect("mock server thread");
        let xml = std::fs::read_to_string(&outcome.file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("</i>").count(), 1);
    }

    #[test]
    fn drop_is_prompt_and_finalizes_while_peer_trickles_a_partial_frame() {
        let directory = tempfile::tempdir().unwrap();
        let trickling = Arc::new(AtomicBool::new(false));
        let server_trickling = Arc::clone(&trickling);
        let (address, server) = spawn_server(1, move |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            server_trickling.store(true, Ordering::SeqCst);
            trickle_partial_payload(connection, Duration::from_secs(3), Duration::from_millis(10));
        });
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            |_event| {},
            test_client_config(),
        )
        .unwrap();
        let file_path = recorder.output_path().to_path_buf();
        wait_until(
            || recorder.is_connected(),
            Duration::from_secs(8),
            "the recorder is connected",
        );
        wait_until(
            || trickling.load(Ordering::SeqCst),
            Duration::from_secs(2),
            "the server starts trickling a partial frame",
        );
        thread::sleep(Duration::from_millis(60));

        let started = Instant::now();
        drop(recorder);
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "drop took {elapsed:?} while a partial frame was trickling"
        );
        server.join().expect("mock server thread");
        let xml = std::fs::read_to_string(&file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
        assert_eq!(xml.matches("</i>").count(), 1);
    }

    #[test]
    fn a_trickled_partial_frame_during_auth_cannot_extend_the_handshake_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(1, |_, connection| {
            let _auth = connection.expect_auth();
            // No AUTH_REPLY: only an incomplete frame trickles in.
            trickle_partial_payload(connection, Duration::from_secs(3), Duration::from_millis(10));
        });
        let retry = RetryPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: Some(0),
        };
        let timeouts = Timeouts {
            connect: Duration::from_secs(2),
            handshake: Duration::from_millis(300),
            write: Duration::from_secs(1),
            heartbeat: Duration::from_secs(5),
            idle: Duration::from_secs(30),
        };
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            test_config_with(address, directory.path(), retry, timeouts),
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        let started = Instant::now();
        let events = collect_events_until_stopped(&receiver, Duration::from_secs(4));
        let elapsed = started.elapsed();
        let outcome = recorder.join();
        server.join().expect("mock server thread");

        assert!(
            elapsed < Duration::from_secs(2),
            "auth deadline took {elapsed:?} while a partial frame was trickling"
        );
        assert_eq!(outcome.stop_reason, StopReason::RetriesExhausted);
        assert_eq!(outcome.attempts, 1);
        assert_eq!(events.len(), 3, "unexpected events: {events:#?}");
        match &events[1] {
            RecorderEvent::Disconnected {
                reason: DisconnectReason::Connection(message),
                retry_in: None,
                ..
            } => assert!(
                message.contains("timed out waiting for the Bilibili auth reply"),
                "unexpected reason: {message}"
            ),
            other => panic!("unexpected auth failure event: {other:?}"),
        }
    }

    #[test]
    fn a_trickled_partial_frame_after_auth_cannot_extend_the_idle_timeout() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(1, |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            // Authenticated, but the only further traffic is an incomplete frame.
            trickle_partial_payload(connection, Duration::from_secs(3), Duration::from_millis(10));
        });
        let retry = RetryPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: Some(0),
        };
        let timeouts = Timeouts {
            connect: Duration::from_secs(2),
            handshake: Duration::from_secs(2),
            write: Duration::from_secs(1),
            heartbeat: Duration::from_millis(100),
            idle: Duration::from_millis(400),
        };
        let (sender, receiver) = mpsc::channel();
        let recorder = Recorder::start_inner(
            test_config_with(address, directory.path(), retry, timeouts),
            move |event| {
                let _ = sender.send(event);
            },
            test_client_config(),
        )
        .unwrap();
        let started = Instant::now();
        let events = collect_events_until_stopped(&receiver, Duration::from_secs(4));
        let elapsed = started.elapsed();
        let outcome = recorder.join();
        server.join().expect("mock server thread");

        assert!(
            elapsed < Duration::from_secs(2),
            "idle timeout took {elapsed:?} while a partial frame was trickling"
        );
        assert_eq!(outcome.stop_reason, StopReason::RetriesExhausted);
        assert_eq!(outcome.attempts, 1);
        assert_eq!(outcome.messages_recorded, 0);
        assert_eq!(events.len(), 4, "unexpected events: {events:#?}");
        assert!(matches!(&events[1], RecorderEvent::Connected { .. }));
        match &events[2] {
            RecorderEvent::Disconnected {
                reason: DisconnectReason::IdleTimeout,
                retry_in: None,
                ..
            } => {}
            other => panic!("unexpected idle failure event: {other:?}"),
        }
    }

    #[test]
    fn a_row_is_flushed_to_disk_within_about_a_second_while_connected() {
        let directory = tempfile::tempdir().unwrap();
        let (address, server) = spawn_server(1, |_, connection| {
            let _auth = connection.expect_auth();
            connection.send_auth_reply(0);
            connection.send_notification(
                r#"{"cmd":"DANMU_MSG","info":[[0,1,25,16777215,1700000000100],"flushed while connected",[111,"甲"]]}"#,
            );
            connection.wait_until_client_closes();
        });
        let recorder = Recorder::start_inner(
            test_config(address, directory.path(), test_retry()),
            |_event| {},
            test_client_config(),
        )
        .unwrap();
        wait_until(
            || recorder.messages_recorded() == 1,
            Duration::from_secs(8),
            "the row is recorded",
        );
        let file_path = recorder.output_path().to_path_buf();
        let flush_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let visible = std::fs::read_to_string(&file_path)
                .map(|xml| xml.contains("flushed while connected</d>"))
                .unwrap_or(false);
            if visible {
                break;
            }
            assert!(
                Instant::now() < flush_deadline,
                "the row was not flushed to disk within 3 s while the session stayed open"
            );
            thread::sleep(Duration::from_millis(20));
        }
        // The session is still open and the XML is not finalized: visibility
        // came from the periodic flush, not from stop/finalize.
        assert!(recorder.is_connected());
        let while_open = std::fs::read_to_string(&file_path).unwrap();
        assert!(!while_open.contains("</i>"));
        let outcome = recorder.join();
        server.join().expect("mock server thread");
        assert_eq!(outcome.stop_reason, StopReason::Requested);
        assert_eq!(outcome.messages_recorded, 1);
        let xml = std::fs::read_to_string(&outcome.file_path).unwrap();
        assert!(xml.ends_with("</i>\n"));
    }

    #[test]
    fn production_roots_reject_the_self_signed_mock_certificate() {
        let directory = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let server_config = test_server_config();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            let tcp = loop {
                match listener.accept() {
                    Ok((tcp, _)) => break tcp,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "mock TLS server timed out waiting for a connection"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("mock TLS accept failed: {error}"),
                }
            };
            let _ = tcp.set_nonblocking(false);
            let _ = tcp.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(5)));
            let connection =
                rustls::ServerConnection::new(server_config).expect("build mock TLS server");
            let mut stream = StreamOwned::new(connection, tcp);
            let result = loop {
                match stream.conn.complete_io(&mut stream.sock) {
                    Ok(_) if stream.conn.is_handshaking() => continue,
                    other => break other,
                }
            };
            assert!(
                result.is_err(),
                "the production root store unexpectedly trusted the self-signed test certificate"
            );
        });

        let retry = RetryPolicy {
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
            multiplier: 1.0,
            jitter: 0.0,
            max_retries: Some(0),
        };
        let timeouts = Timeouts {
            connect: Duration::from_secs(2),
            handshake: Duration::from_secs(2),
            write: Duration::from_secs(1),
            heartbeat: Duration::from_secs(5),
            idle: Duration::from_secs(30),
        };
        let (sender, receiver) = mpsc::channel();
        // Deliberately the public constructor: it uses the production
        // webpki-roots store, unlike the other mock tests which inject
        // `test_client_config()`.
        let recorder = Recorder::start_with_callback(
            test_config_with(address, directory.path(), retry, timeouts),
            move |event| {
                let _ = sender.send(event);
            },
        )
        .unwrap();
        let events = collect_events_until_stopped(&receiver, Duration::from_secs(5));
        let outcome = recorder.join();
        server.join().expect("mock TLS server thread");

        assert_eq!(outcome.stop_reason, StopReason::RetriesExhausted);
        assert_eq!(outcome.attempts, 1);
        assert_eq!(outcome.messages_recorded, 0);
        assert_eq!(events.len(), 3, "unexpected events: {events:#?}");
        match &events[1] {
            RecorderEvent::Disconnected {
                reason: DisconnectReason::Connection(message),
                retry_in: None,
                ..
            } => assert!(
                message.contains("TLS handshake failed"),
                "unexpected TLS failure reason: {message}"
            ),
            other => panic!("unexpected TLS failure event: {other:?}"),
        }
    }
}
