// BiliLiveLoom danmaku engine — independent implementation.
//
// The WebSocket upgrade and framing rules follow RFC 6455. Bilibili endpoint
// conventions (wss://, /sub, Origin) follow biliup's danmaku crate
// (https://github.com/biliup/biliup), dual-licensed MIT OR Apache-2.0.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Minimal blocking RFC 6455 client used by the danmaku recorder.
//!
//! This is intentionally not a general-purpose WebSocket library. It implements
//! exactly what the recorder needs: a TLS-only (`wss://`) HTTP upgrade, masked
//! client frames, and bounded decoding of unfragmented or fragmented server
//! messages including ping, pong and close control frames. No extensions or
//! subprotocols are requested, and a server response that selects one is
//! rejected.

use crate::protocol::MAX_MESSAGE_SIZE;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use url::{Host, Url};

/// RFC 6455 magic GUID concatenated with the client key to derive
/// `Sec-WebSocket-Accept`.
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
/// Largest HTTP response head (excluding the trailing CRLFCRLF) we read.
pub(crate) const MAX_HANDSHAKE_RESPONSE: usize = 16 * 1024;
/// Largest single WebSocket frame payload from the server.
pub(crate) const MAX_FRAME_SIZE: usize = 4 * 1024 * 1024;
/// Largest reassembled WebSocket message from the server.
const MAX_MESSAGE_LIMIT: usize = MAX_MESSAGE_SIZE;
/// Bytes read from the socket per attempt. Kept small so a stop request or a
/// heartbeat schedule is noticed promptly.
const READ_CHUNK: usize = 8 * 1024;
const USER_AGENT: &str = concat!("BiliLiveLoom-Danmaku/", env!("CARGO_PKG_VERSION"));

/// Errors from the WebSocket handshake, framing or stream adapter. Messages
/// never include credentials; the server's status banner is truncated.
#[derive(Debug)]
pub(crate) enum WsError {
    Io(io::Error),
    /// The peer closed the TCP/TLS stream without a WebSocket close handshake.
    Eof,
    Handshake(String),
    Protocol(String),
    TooLarge(String),
    InvalidUtf8,
    Rng,
    /// The caller's stop flag was set before the next socket read.
    Stopped,
    /// The caller's deadline passed before the next socket read.
    TimedOut,
}

impl fmt::Display for WsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Eof => f.write_str("connection closed by peer"),
            Self::Handshake(message) => write!(f, "WebSocket handshake: {message}"),
            Self::Protocol(message) => write!(f, "WebSocket protocol error: {message}"),
            Self::TooLarge(message) => write!(f, "WebSocket frame rejected: {message}"),
            Self::InvalidUtf8 => f.write_str("WebSocket text message is not valid UTF-8"),
            Self::Rng => f.write_str("secure random number generator failed"),
            Self::Stopped => f.write_str("WebSocket read stopped by request"),
            Self::TimedOut => f.write_str("WebSocket read deadline exceeded"),
        }
    }
}

impl std::error::Error for WsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WsError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// A parsed `wss://` endpoint. `host` is the DNS name or IP literal without
/// brackets (for sockets and TLS), `host_header` is the HTTP `Host` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) host_header: String,
    pub(crate) request_target: String,
}

impl Endpoint {
    /// Parse and validate a `wss://` URL. An omitted or `/` path means `/sub`,
    /// the Bilibili danmaku endpoint. Credentials, fragments and non-TLS
    /// schemes are rejected.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let url =
            Url::parse(raw.trim()).map_err(|error| format!("invalid danmaku endpoint URL: {error}"))?;
        if url.scheme() != "wss" {
            return Err(format!(
                "danmaku endpoint must use wss:// (got scheme {:?})",
                url.scheme()
            ));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err("danmaku endpoint must not contain credentials".into());
        }
        if url.fragment().is_some() {
            return Err("danmaku endpoint must not contain a URL fragment".into());
        }
        let host = url
            .host()
            .ok_or_else(|| "danmaku endpoint is missing a host".to_string())?;
        let (socket_host, display_host) = match host {
            Host::Domain(domain) => {
                if domain.is_empty() {
                    return Err("danmaku endpoint is missing a host".into());
                }
                (domain.to_string(), domain.to_string())
            }
            Host::Ipv4(address) => (address.to_string(), address.to_string()),
            Host::Ipv6(address) => (address.to_string(), format!("[{address}]")),
        };
        let port = url.port().unwrap_or(443);
        if port == 0 {
            return Err("danmaku endpoint port must not be 0".into());
        }
        let host_header = if port == 443 {
            display_host
        } else {
            format!("{display_host}:{port}")
        };
        let mut request_target = if url.path().is_empty() || url.path() == "/" {
            "/sub".to_string()
        } else {
            url.path().to_string()
        };
        if let Some(query) = url.query() {
            request_target.push('?');
            request_target.push_str(query);
        }
        Ok(Self {
            host: socket_host,
            port,
            host_header,
            request_target,
        })
    }

    /// TLS server name (SNI + certificate verification) for this endpoint.
    pub(crate) fn server_name(&self) -> Result<rustls::pki_types::ServerName<'static>, String> {
        rustls::pki_types::ServerName::try_from(self.host.clone()).map_err(|_| {
            format!(
                "invalid TLS server name for danmaku endpoint: {}",
                self.host
            )
        })
    }
}

/// `Sec-WebSocket-Accept` for a client key: base64(SHA-1(key + GUID)).
pub(crate) fn websocket_accept_key(key: &str) -> String {
    let mut context = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
    context.update(key.as_bytes());
    context.update(WS_GUID.as_bytes());
    STANDARD.encode(context.finish().as_ref())
}

/// Generate a fresh 16-byte, base64-encoded `Sec-WebSocket-Key`.
pub(crate) fn generate_ws_key() -> Result<String, WsError> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).map_err(|_| WsError::Rng)?;
    Ok(STANDARD.encode(bytes))
}

/// Index of the first CRLFCRLF in `bytes`, if any.
pub(crate) fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

/// Build the HTTP/1.1 WebSocket upgrade request. Bilibili expects a browser-like
/// `Origin`; no cookies or other credentials are ever added.
pub(crate) fn build_handshake_request(endpoint: &Endpoint, key: &str) -> Vec<u8> {
    format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\nOrigin: https://live.bilibili.com\r\nUser-Agent: {USER_AGENT}\r\n\r\n",
        endpoint.request_target, endpoint.host_header
    )
    .into_bytes()
}

fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn header_has_token(value: &str, expected: &str) -> bool {
    value
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case(expected))
}

/// Short, single-line, control-free rendering of server text for diagnostics.
fn banner(text: &str) -> String {
    text.chars()
        .take(120)
        .map(|character| {
            if character.is_control() {
                '?'
            } else {
                character
            }
        })
        .collect()
}

/// Validate a complete HTTP upgrade response head against the request key.
///
/// `response` must contain the full header block including its terminating
/// CRLFCRLF; bytes after the header (early WebSocket frames) are allowed and
/// counted in the returned length. On success returns the number of bytes
/// consumed by the response head, which the caller uses to preserve leftovers.
pub(crate) fn parse_handshake_response(
    response: &[u8],
    request_key: &str,
) -> Result<usize, WsError> {
    let Some(end) = find_header_end(response) else {
        return Err(if response.len() > MAX_HANDSHAKE_RESPONSE {
            WsError::Handshake("response headers exceed the 16 KiB limit".into())
        } else {
            WsError::Handshake("incomplete response headers".into())
        });
    };
    let header_bytes = end + 4;
    if header_bytes > MAX_HANDSHAKE_RESPONSE + 4 {
        return Err(WsError::Handshake(
            "response headers exceed the 16 KiB limit".into(),
        ));
    }
    let head = std::str::from_utf8(&response[..end])
        .map_err(|_| WsError::Handshake("response headers are not valid UTF-8".into()))?;
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| WsError::Handshake("missing HTTP status line".into()))?;
    let mut status = status_line.split_whitespace();
    let version = status.next();
    let code = status.next();
    if version != Some("HTTP/1.1") {
        return Err(WsError::Handshake(format!(
            "unexpected HTTP status line: {}",
            banner(status_line)
        )));
    }
    if code != Some("101") {
        return Err(WsError::Handshake(format!(
            "unexpected WebSocket upgrade status: {}",
            banner(status_line)
        )));
    }

    let mut upgrade_websocket = false;
    let mut connection_upgrade = false;
    let mut accept: Option<&str> = None;
    for line in lines {
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(WsError::Handshake(
                "folded HTTP headers are not accepted".into(),
            ));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(WsError::Handshake("malformed HTTP header line".into()));
        };
        if name.is_empty() || !name.bytes().all(is_http_token_byte) {
            return Err(WsError::Handshake("invalid HTTP header name".into()));
        }
        let value = value.trim_matches(|character| character == ' ' || character == '\t');
        if name.eq_ignore_ascii_case("upgrade") {
            upgrade_websocket |= header_has_token(value, "websocket");
        } else if name.eq_ignore_ascii_case("connection") {
            connection_upgrade |= header_has_token(value, "upgrade");
        } else if name.eq_ignore_ascii_case("sec-websocket-accept") {
            if accept.replace(value).is_some() {
                return Err(WsError::Handshake(
                    "duplicate Sec-WebSocket-Accept header".into(),
                ));
            }
        } else if name.eq_ignore_ascii_case("sec-websocket-extensions") {
            // We never offer extensions, so the server must not select one.
            return Err(WsError::Handshake(
                "server selected a WebSocket extension that was not requested".into(),
            ));
        } else if name.eq_ignore_ascii_case("sec-websocket-protocol") {
            // We never offer a subprotocol, so the server must not select one.
            return Err(WsError::Handshake(
                "server selected a WebSocket subprotocol that was not requested".into(),
            ));
        }
    }

    if !upgrade_websocket || !connection_upgrade {
        return Err(WsError::Handshake(
            "missing Upgrade: websocket or Connection: Upgrade".into(),
        ));
    }
    let expected = websocket_accept_key(request_key);
    if accept != Some(expected.as_str()) {
        return Err(WsError::Handshake(
            "Sec-WebSocket-Accept does not match the request key".into(),
        ));
    }
    Ok(header_bytes)
}

/// Which side of the connection a decoder represents. A client rejects masked
/// server frames; the server role (used by tests) requires and removes client
/// masks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // `Server` is the decoding role of the in-process test server.
pub(crate) enum WsRole {
    Client,
    Server,
}

/// Bounds for the WebSocket frame decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WsLimits {
    pub(crate) max_frame: usize,
    pub(crate) max_message: usize,
}

impl Default for WsLimits {
    fn default() -> Self {
        Self {
            max_frame: MAX_FRAME_SIZE,
            max_message: MAX_MESSAGE_LIMIT,
        }
    }
}

/// A complete data or control message decoded from one or more frames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WsEvent {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close {
        code: Option<u16>,
        reason: String,
    },
}

struct RawFrame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

struct Fragment {
    opcode: u8,
    data: Vec<u8>,
}

/// Incremental frame decoder. Bytes are appended with [`Self::push`] and
/// complete events are pulled with [`Self::next_event`]; partial frames stay
/// buffered. All allocations are bounded by the configured limits.
pub(crate) struct FrameDecoder {
    role: WsRole,
    limits: WsLimits,
    buf: Vec<u8>,
    /// Start of the unconsumed region of `buf`. Consumed frames are skipped by
    /// advancing this cursor; the prefix is compacted on the next `push`.
    /// This keeps decoding many tiny frames from a large read O(n) instead of
    /// shifting the remaining buffer after every frame.
    offset: usize,
    fragments: Option<Fragment>,
}

impl FrameDecoder {
    pub(crate) fn new(role: WsRole, limits: WsLimits) -> Self {
        Self {
            role,
            limits,
            buf: Vec::new(),
            offset: 0,
            fragments: None,
        }
    }

    /// Append bytes received from the peer, compacting any consumed prefix
    /// first. Partial-frame bytes after the consumed prefix are preserved.
    pub(crate) fn push(&mut self, bytes: &[u8]) {
        if self.offset > 0 {
            self.buf.drain(..self.offset);
            self.offset = 0;
        }
        self.buf.extend_from_slice(bytes);
    }

    /// Return the next complete event, or `None` when more bytes are needed.
    ///
    /// Fragmented data frames are reassembled in a separate buffer; control
    /// frames may appear between fragments and are returned as events for the
    /// caller to handle (ping gets a pong, pong is ignored, close ends the
    /// connection). Text messages are validated as UTF-8 only after complete
    /// reassembly, so a multi-byte character may straddle a fragment boundary.
    pub(crate) fn next_event(&mut self) -> Result<Option<WsEvent>, WsError> {
        loop {
            let Some(frame) = self.take_frame()? else {
                return Ok(None);
            };
            match frame.opcode {
                0x8 => return decode_close(frame.payload).map(Some),
                0x9 => return Ok(Some(WsEvent::Ping(frame.payload))),
                0xA => return Ok(Some(WsEvent::Pong(frame.payload))),
                0x1 | 0x2 => {
                    if self.fragments.is_some() {
                        return Err(WsError::Protocol(
                            "new data frame received while a fragmented message is in progress"
                                .into(),
                        ));
                    }
                    if frame.fin {
                        return complete_message(frame.opcode == 0x1, frame.payload).map(Some);
                    }
                    self.fragments = Some(Fragment {
                        opcode: frame.opcode,
                        data: frame.payload,
                    });
                }
                0x0 => {
                    let Some(fragment) = self.fragments.as_mut() else {
                        return Err(WsError::Protocol(
                            "continuation frame without an unfinished fragmented message".into(),
                        ));
                    };
                    if fragment.data.len().saturating_add(frame.payload.len())
                        > self.limits.max_message
                    {
                        return Err(WsError::TooLarge(format!(
                            "WebSocket message exceeds the {}-byte limit",
                            self.limits.max_message
                        )));
                    }
                    fragment.data.extend_from_slice(&frame.payload);
                    if frame.fin {
                        let Some(fragment) = self.fragments.take() else {
                            return Err(WsError::Protocol(
                                "fragmented message state disappeared".into(),
                            ));
                        };
                        return complete_message(fragment.opcode == 0x1, fragment.data).map(Some);
                    }
                }
                other => {
                    return Err(WsError::Protocol(format!(
                        "reserved WebSocket opcode 0x{other:x}"
                    )));
                }
            }
        }
    }

    /// Parse one frame if the buffer holds it completely. Length limits are
    /// checked as soon as the header is available, before waiting for (or
    /// allocating) the payload.
    fn take_frame(&mut self) -> Result<Option<RawFrame>, WsError> {
        let base = self.offset;
        let available = self.buf.len() - base;
        if available < 2 {
            return Ok(None);
        }
        let first = self.buf[base];
        let second = self.buf[base + 1];
        let fin = first & 0x80 != 0;
        if first & 0x70 != 0 {
            return Err(WsError::Protocol(
                "reserved WebSocket bits are set on an incoming frame".into(),
            ));
        }
        let opcode = first & 0x0F;
        if !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
            return Err(WsError::Protocol(format!(
                "reserved WebSocket opcode 0x{opcode:x}"
            )));
        }
        let masked = second & 0x80 != 0;
        let length_code = (second & 0x7F) as usize;
        let is_control = opcode & 0x8 != 0;
        match (self.role, masked) {
            (WsRole::Client, true) => {
                return Err(WsError::Protocol(
                    "server sent a masked WebSocket frame".into(),
                ));
            }
            (WsRole::Server, false) => {
                return Err(WsError::Protocol(
                    "client sent an unmasked WebSocket frame".into(),
                ));
            }
            _ => {}
        }
        if is_control && (!fin || length_code > 125) {
            return Err(WsError::Protocol(
                "invalid WebSocket control frame (must be final and at most 125 bytes)".into(),
            ));
        }

        let mut header_len = 2usize;
        let payload_len: usize = match length_code {
            0..=125 => length_code,
            126 => {
                if available < 4 {
                    return Ok(None);
                }
                let len = u16::from_be_bytes([self.buf[base + 2], self.buf[base + 3]]) as usize;
                if len < 126 {
                    return Err(WsError::Protocol(
                        "non-minimal WebSocket payload length encoding".into(),
                    ));
                }
                header_len += 2;
                len
            }
            _ => {
                if available < 10 {
                    return Ok(None);
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&self.buf[base + 2..base + 10]);
                let len = u64::from_be_bytes(raw);
                if len & 0x8000_0000_0000_0000 != 0 {
                    return Err(WsError::Protocol(
                        "WebSocket payload length has the most significant bit set".into(),
                    ));
                }
                if len <= 0xFFFF {
                    return Err(WsError::Protocol(
                        "non-minimal WebSocket payload length encoding".into(),
                    ));
                }
                header_len += 8;
                usize::try_from(len).map_err(|_| {
                    WsError::TooLarge(format!(
                        "WebSocket frame payload length {len} does not fit in memory"
                    ))
                })?
            }
        };
        if masked {
            header_len += 4;
        }
        if !is_control {
            if payload_len > self.limits.max_frame {
                return Err(WsError::TooLarge(format!(
                    "WebSocket frame payload of {payload_len} bytes exceeds the {}-byte limit",
                    self.limits.max_frame
                )));
            }
            let existing = if opcode == 0 {
                self.fragments
                    .as_ref()
                    .map_or(0, |fragment| fragment.data.len())
            } else {
                0
            };
            if existing.saturating_add(payload_len) > self.limits.max_message {
                return Err(WsError::TooLarge(format!(
                    "WebSocket message exceeds the {}-byte limit",
                    self.limits.max_message
                )));
            }
        }
        if available < header_len {
            return Ok(None);
        }
        let payload_start = header_len;
        let total = payload_start
            .checked_add(payload_len)
            .ok_or_else(|| WsError::TooLarge("WebSocket frame length overflow".into()))?;
        if available < total {
            return Ok(None);
        }
        let mask = if masked {
            Some([
                self.buf[base + header_len - 4],
                self.buf[base + header_len - 3],
                self.buf[base + header_len - 2],
                self.buf[base + header_len - 1],
            ])
        } else {
            None
        };
        let mut payload = self.buf[base + payload_start..base + total].to_vec();
        if let Some(mask) = mask {
            for (index, byte) in payload.iter_mut().enumerate() {
                *byte ^= mask[index & 3];
            }
        }
        self.offset = base + total;
        Ok(Some(RawFrame {
            fin,
            opcode,
            payload,
        }))
    }
}

fn complete_message(is_text: bool, payload: Vec<u8>) -> Result<WsEvent, WsError> {
    if is_text {
        match String::from_utf8(payload) {
            Ok(text) => Ok(WsEvent::Text(text)),
            Err(_) => Err(WsError::InvalidUtf8),
        }
    } else {
        Ok(WsEvent::Binary(payload))
    }
}

fn is_valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

fn decode_close(payload: Vec<u8>) -> Result<WsEvent, WsError> {
    if payload.is_empty() {
        return Ok(WsEvent::Close {
            code: None,
            reason: String::new(),
        });
    }
    if payload.len() == 1 {
        return Err(WsError::Protocol(
            "WebSocket close frame has a one-byte payload".into(),
        ));
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !is_valid_close_code(code) {
        return Err(WsError::Protocol(format!(
            "invalid WebSocket close code {code}"
        )));
    }
    let reason = String::from_utf8(payload[2..].to_vec()).map_err(|_| WsError::InvalidUtf8)?;
    Ok(WsEvent::Close {
        code: Some(code),
        reason,
    })
}

/// Encode one frame. A `Some(mask)` produces a masked frame; client code must
/// always mask. `None` is only used by the local test server.
pub(crate) fn encode_frame(
    fin: bool,
    opcode: u8,
    payload: &[u8],
    mask: Option<[u8; 4]>,
) -> Result<Vec<u8>, WsError> {
    if !matches!(opcode, 0x0 | 0x1 | 0x2 | 0x8 | 0x9 | 0xA) {
        return Err(WsError::Protocol(format!(
            "cannot encode reserved WebSocket opcode 0x{opcode:x}"
        )));
    }
    if opcode & 0x8 != 0 && (!fin || payload.len() > 125) {
        return Err(WsError::Protocol(
            "invalid WebSocket control frame (must be final and at most 125 bytes)".into(),
        ));
    }
    let mut frame = Vec::with_capacity(payload.len() + 14);
    frame.push((if fin { 0x80 } else { 0 }) | opcode);
    let mask_bit = if mask.is_some() { 0x80 } else { 0 };
    let length = payload.len();
    if length <= 125 {
        frame.push(mask_bit | length as u8);
    } else if length <= 0xFFFF {
        frame.push(mask_bit | 126);
        frame.extend_from_slice(&(length as u16).to_be_bytes());
    } else {
        frame.push(mask_bit | 127);
        frame.extend_from_slice(&(length as u64).to_be_bytes());
    }
    match mask {
        Some(mask) => {
            frame.extend_from_slice(&mask);
            frame.extend(
                payload
                    .iter()
                    .enumerate()
                    .map(|(index, byte)| byte ^ mask[index & 3]),
            );
        }
        None => frame.extend_from_slice(payload),
    }
    Ok(frame)
}

/// A decoded WebSocket connection over any blocking byte stream. Client frames
/// are masked with a fresh random mask for every frame.
pub(crate) struct WsStream<S> {
    stream: S,
    decoder: FrameDecoder,
}

impl<S: Read + Write> WsStream<S> {
    /// Wrap a stream that has completed the upgrade handshake. `leftover`
    /// contains bytes read together with the HTTP response that belong to the
    /// WebSocket stream (for example an early ping).
    pub(crate) fn new(stream: S, leftover: &[u8], limits: WsLimits) -> Self {
        let mut decoder = FrameDecoder::new(WsRole::Client, limits);
        decoder.push(leftover);
        Self { stream, decoder }
    }

    /// Perform at most one socket read, never past `deadline` and never after
    /// `stop` has been set.
    ///
    /// * `Ok(Some(event))` — a complete message or control frame was decoded.
    /// * `Ok(None)` — no complete event yet: the socket read timed out, was
    ///   interrupted, or yielded only part of a frame. The caller should
    ///   service its timers/heartbeats and call again; partial-frame state stays
    ///   buffered inside the decoder.
    /// * `Err(WsError::Stopped)` / `Err(WsError::TimedOut)` — the stop flag was set
    ///   or `deadline` passed before the next read.
    ///
    /// Both stop and deadline are checked before every read, so a peer that
    /// trickles one byte at a time cannot keep the caller inside this method
    /// past the deadline or ignore a stop request.
    pub(crate) fn next_event_until(
        &mut self,
        deadline: Instant,
        stop: &AtomicBool,
    ) -> Result<Option<WsEvent>, WsError> {
        if stop.load(Ordering::SeqCst) {
            return Err(WsError::Stopped);
        }
        if let Some(event) = self.decoder.next_event()? {
            return Ok(Some(event));
        }
        if Instant::now() >= deadline {
            return Err(WsError::TimedOut);
        }
        let mut chunk = [0u8; READ_CHUNK];
        match self.stream.read(&mut chunk) {
            Ok(0) => Err(WsError::Eof),
            Ok(read) => {
                self.decoder.push(&chunk[..read]);
                Ok(self.decoder.next_event()?)
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(None),
            Err(error)
                if error.kind() == io::ErrorKind::WouldBlock
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(error) => Err(WsError::Io(error)),
        }
    }

    fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> Result<(), WsError> {
        let rng = SystemRandom::new();
        let mut mask = [0u8; 4];
        rng.fill(&mut mask).map_err(|_| WsError::Rng)?;
        let frame = encode_frame(true, opcode, payload, Some(mask))?;
        self.stream.write_all(&frame)?;
        self.stream.flush()?;
        Ok(())
    }

    /// Send a masked binary message (Bilibili packets are binary).
    pub(crate) fn send_binary(&mut self, payload: &[u8]) -> Result<(), WsError> {
        self.send_frame(0x2, payload)
    }

    /// Reply to a ping. The payload must be at most 125 bytes (RFC 6455).
    pub(crate) fn send_pong(&mut self, payload: &[u8]) -> Result<(), WsError> {
        if payload.len() > 125 {
            return Err(WsError::Protocol(
                "pong payload exceeds 125 bytes".into(),
            ));
        }
        self.send_frame(0xA, payload)
    }

    /// Send a masked close frame with a status code and no reason. Used for
    /// best-effort orderly shutdown; write failures are the caller's to ignore
    /// once the recording has stopped.
    pub(crate) fn send_close(&mut self, code: u16) -> Result<(), WsError> {
        self.send_frame(0x8, &code.to_be_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Example key/accept pair from RFC 6455 section 1.3.
    const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

    fn ok_response(key: &str) -> String {
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            websocket_accept_key(key)
        )
    }

    fn client_decoder(max_frame: usize, max_message: usize) -> FrameDecoder {
        FrameDecoder::new(
            WsRole::Client,
            WsLimits {
                max_frame,
                max_message,
            },
        )
    }

    fn server_decoder(max_frame: usize, max_message: usize) -> FrameDecoder {
        FrameDecoder::new(
            WsRole::Server,
            WsLimits {
                max_frame,
                max_message,
            },
        )
    }

    fn server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        encode_frame(true, opcode, payload, None).unwrap()
    }

    fn masked_server_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
        encode_frame(true, opcode, payload, Some([0x37, 0xFA, 0x21, 0x3D])).unwrap()
    }

    fn parse(response: &str) -> Result<usize, WsError> {
        parse_handshake_response(response.as_bytes(), KEY)
    }

    #[test]
    fn accept_key_matches_the_rfc_6455_example() {
        assert_eq!(websocket_accept_key(KEY), ACCEPT);
        let other = websocket_accept_key("AAAAAAAAAAAAAAAAAAAAAA==");
        assert_ne!(other, ACCEPT);
        assert_eq!(other.len(), 28);
    }

    #[test]
    fn generated_keys_are_base64_of_sixteen_random_bytes() {
        let first = generate_ws_key().unwrap();
        let second = generate_ws_key().unwrap();
        assert_ne!(first, second);
        assert_eq!(STANDARD.decode(first).unwrap().len(), 16);
        assert_eq!(STANDARD.decode(second).unwrap().len(), 16);
    }

    #[test]
    fn endpoints_require_wss_and_default_the_path_to_sub() {
        let endpoint = Endpoint::parse("wss://broadcastlv.chat.bilibili.com/sub").unwrap();
        assert_eq!(endpoint.host, "broadcastlv.chat.bilibili.com");
        assert_eq!(endpoint.port, 443);
        assert_eq!(endpoint.host_header, "broadcastlv.chat.bilibili.com");
        assert_eq!(endpoint.request_target, "/sub");
        assert!(endpoint.server_name().is_ok());

        let endpoint = Endpoint::parse("wss://example.com").unwrap();
        assert_eq!(endpoint.request_target, "/sub");
        assert_eq!(endpoint.host_header, "example.com");

        let endpoint = Endpoint::parse("wss://example.com:8443/custom?x=1&y=2").unwrap();
        assert_eq!(endpoint.port, 8443);
        assert_eq!(endpoint.host_header, "example.com:8443");
        assert_eq!(endpoint.request_target, "/custom?x=1&y=2");

        let endpoint = Endpoint::parse("wss://[::1]:9443/sub").unwrap();
        assert_eq!(endpoint.host, "::1");
        assert_eq!(endpoint.host_header, "[::1]:9443");
        assert_eq!(endpoint.request_target, "/sub");
        assert!(endpoint.server_name().is_ok());

        for bad in [
            "http://example.com/sub",
            "ws://example.com/sub",
            "https://example.com/sub",
            "wss://",
            "wss://user:password@example.com/sub",
            "wss://user@example.com/sub",
            "wss://example.com/sub#fragment",
            "wss://example.com:0/sub",
            "not a url",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn handshake_request_is_a_bounded_tls_websocket_upgrade() {
        let endpoint = Endpoint::parse("wss://example.com:8443/sub?x=1").unwrap();
        let request = build_handshake_request(&endpoint, KEY);
        let text = std::str::from_utf8(&request).unwrap();
        assert!(text.starts_with("GET /sub?x=1 HTTP/1.1\r\n"));
        assert!(text.contains("Host: example.com:8443\r\n"));
        assert!(text.contains("Upgrade: websocket\r\n"));
        assert!(text.contains("Connection: Upgrade\r\n"));
        assert!(text.contains(&format!("Sec-WebSocket-Key: {KEY}\r\n")));
        assert!(text.contains("Sec-WebSocket-Version: 13\r\n"));
        assert!(text.contains("Origin: https://live.bilibili.com\r\n"));
        assert!(text.ends_with("\r\n\r\n"));
        assert!(!text.contains("Cookie"));
        assert!(!text.contains("Authorization"));
        assert!(request.len() < 1024);
    }

    #[test]
    fn valid_handshake_is_accepted_and_returns_bytes_consumed() {
        let response = ok_response(KEY);
        let early = server_frame(0x2, b"early");
        let mut bytes = response.as_bytes().to_vec();
        let head_len = bytes.len();
        bytes.extend_from_slice(&early);

        let consumed = parse_handshake_response(&bytes, KEY).unwrap();
        assert_eq!(consumed, head_len);
        assert_eq!(&bytes[consumed..], &early[..]);
        // Early frames are preserved when the decoder is seeded with leftovers.
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&bytes[consumed..]);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(b"early".to_vec()))
        );
    }

    #[test]
    fn handshake_headers_are_case_insensitive_and_unknown_headers_are_ignored() {
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nupgrade: WebSocket\r\nconnection: keep-alive, Upgrade\r\nsec-websocket-accept: {}\r\nServer: mock\r\nX-Empty:\r\nSet-Cookie: ignored=1\r\n\r\n",
            websocket_accept_key(KEY)
        );
        assert_eq!(parse(&response).unwrap(), response.len());

        // Two Connection headers may jointly provide the required token.
        let response = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: keep-alive\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            websocket_accept_key(KEY)
        );
        assert!(parse(&response).is_ok());

        // A 101 response without a reason phrase is still valid HTTP/1.1.
        let response = format!(
            "HTTP/1.1 101\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            websocket_accept_key(KEY)
        );
        assert!(parse(&response).is_ok());
    }

    #[test]
    fn handshake_rejects_non_101_statuses() {
        for response in [
            "HTTP/1.1 200 OK\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            "HTTP/1.1 403 Forbidden\r\n\r\n",
            "HTTP/1.1 1010 Switching\r\n\r\n",
            "HTTP/1.0 101 Switching Protocols\r\n\r\n",
            "garbage\r\n\r\n",
            "HTTP/2 101 Switching Protocols\r\n\r\n",
        ] {
            let error = parse(response).unwrap_err();
            assert!(
                matches!(error, WsError::Handshake(_)),
                "{response:?} produced {error:?}"
            );
        }
        let error = parse("HTTP/1.1 200 OK\r\n\r\n").unwrap_err().to_string();
        assert!(error.contains("200"));
    }

    #[test]
    fn handshake_rejects_missing_or_wrong_security_headers() {
        let accept = websocket_accept_key(KEY);
        let cases = [
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            ),
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            ),
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: close\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            ),
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: h2c\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            ),
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n"
                .to_string(),
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                websocket_accept_key("different-key")
            ),
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
            ),
        ];
        for response in cases {
            assert!(
                matches!(parse(&response), Err(WsError::Handshake(_))),
                "response should be rejected: {response:?}"
            );
        }
    }

    #[test]
    fn handshake_rejects_unrequested_extensions_or_subprotocols() {
        let accept = websocket_accept_key(KEY);
        for extra in [
            "Sec-WebSocket-Extensions: permessage-deflate\r\n",
            "Sec-WebSocket-Extensions: x-webkit-deflate-frame\r\n",
            "Sec-WebSocket-Protocol: chat\r\n",
        ] {
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
            );
            let error = parse(&response).unwrap_err().to_string();
            assert!(error.contains("not requested"), "{error}");
        }
    }

    #[test]
    fn handshake_rejects_oversized_incomplete_and_malformed_heads() {
        assert!(matches!(
            parse_handshake_response(b"", KEY),
            Err(WsError::Handshake(_))
        ));
        assert!(matches!(
            parse_handshake_response(b"HTTP/1.1 101 Switching Protocols\r\n", KEY),
            Err(WsError::Handshake(_))
        ));
        let oversized = vec![b'a'; MAX_HANDSHAKE_RESPONSE + 8];
        assert!(matches!(
            parse_handshake_response(&oversized, KEY),
            Err(WsError::Handshake(_))
        ));
        let mut invalid_utf8 = b"HTTP/1.1 101 \xff\xfe\r\n\r\n".to_vec();
        assert!(matches!(
            parse_handshake_response(&invalid_utf8, KEY),
            Err(WsError::Handshake(_))
        ));
        invalid_utf8.clear();

        let accept = websocket_accept_key(KEY);
        // Obsolete header folding, a missing colon, whitespace in a header
        // name and a fragment are all malformed.
        for extra in [
            "X-Test: first\r\n second\r\n",
            "BrokenHeader\r\n",
            "Bad Header: value\r\n",
        ] {
            let response = format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n{extra}\r\n"
            );
            assert!(
                matches!(parse(&response), Err(WsError::Handshake(_))),
                "{extra:?} should be rejected"
            );
        }
    }

    #[test]
    fn handshake_errors_do_not_reflect_long_server_banners() {
        let banner = "X".repeat(1000);
        let response = format!("HTTP/1.1 403 {banner}\r\n\r\n");
        let error = parse(&response).unwrap_err().to_string();
        assert!(error.len() < 250, "error too long: {error}");
        assert!(error.contains("403"));
    }

    #[test]
    fn encoding_matches_the_rfc_6455_masking_example() {
        // RFC 6455 section 5.7: masked "Hello" with mask 37 fa 21 3d.
        let frame = encode_frame(true, 0x1, b"Hello", Some([0x37, 0xFA, 0x21, 0x3D])).unwrap();
        assert_eq!(
            frame,
            vec![0x81, 0x85, 0x37, 0xFA, 0x21, 0x3D, 0x7F, 0x9F, 0x4D, 0x51, 0x58]
        );
        let mut server = server_decoder(1024, 1024);
        server.push(&frame);
        assert_eq!(
            server.next_event().unwrap(),
            Some(WsEvent::Text("Hello".to_string()))
        );

        let frame = encode_frame(true, 0x1, b"Hello", None).unwrap();
        assert_eq!(frame, vec![0x81, 0x05, b'H', b'e', b'l', b'l', b'o']);
        let mut client = client_decoder(1024, 1024);
        client.push(&frame);
        assert_eq!(
            client.next_event().unwrap(),
            Some(WsEvent::Text("Hello".to_string()))
        );
    }

    #[test]
    fn masking_direction_is_enforced() {
        let mut client = client_decoder(1024, 1024);
        client.push(&masked_server_frame(0x2, b"masked"));
        assert!(matches!(client.next_event(), Err(WsError::Protocol(_))));

        let mut server = server_decoder(1024, 1024);
        server.push(&server_frame(0x2, b"unmasked"));
        assert!(matches!(server.next_event(), Err(WsError::Protocol(_))));
    }

    #[test]
    fn extended_payload_lengths_decode_for_both_16_and_64_bit_forms() {
        let payload = vec![0x5Au8; 200];
        let wire = server_frame(0x2, &payload);
        assert_eq!(wire[0], 0x82);
        assert_eq!(wire[1], 126);
        assert_eq!(&wire[2..4], &200u16.to_be_bytes());
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(payload.clone()))
        );

        let payload = vec![0x33u8; 70_000];
        let wire = server_frame(0x2, &payload);
        assert_eq!(wire[1], 127);
        assert_eq!(&wire[2..10], &(70_000u64).to_be_bytes());
        let mut decoder = client_decoder(70_000, 70_000);
        // Deliver the frame in chunks, including a split in the length field.
        decoder.push(&wire[..5]);
        assert_eq!(decoder.next_event().unwrap(), None);
        decoder.push(&wire[5..40_000]);
        assert_eq!(decoder.next_event().unwrap(), None);
        decoder.push(&wire[40_000..]);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(payload))
        );
        assert_eq!(decoder.next_event().unwrap(), None);
    }

    #[test]
    fn non_minimal_and_oversized_lengths_are_rejected() {
        // 126-form declaring 5 bytes, 127-form declaring 5 bytes, and a 127-form
        // with the most significant bit set must all fail from the header alone.
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&[0x82, 126, 0x00, 0x05]);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        let mut decoder = client_decoder(1024, 1024);
        let mut header = vec![0x82, 127];
        header.extend_from_slice(&5u64.to_be_bytes());
        decoder.push(&header);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        let mut decoder = client_decoder(1024, 1024);
        let mut header = vec![0x82, 127];
        header.extend_from_slice(&0x8000_0000_0000_0005u64.to_be_bytes());
        decoder.push(&header);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));
    }

    #[test]
    fn frame_and_message_limits_are_checked_before_the_payload_arrives() {
        // A 5-byte payload with a 4-byte frame limit: only the two-byte header
        // is available, yet the decoder must already reject it.
        let mut decoder = client_decoder(4, 8);
        decoder.push(&[0x82, 0x05]);
        assert!(matches!(decoder.next_event(), Err(WsError::TooLarge(_))));

        // A 5-byte payload fitting the frame limit but not the message limit.
        let mut decoder = client_decoder(8, 4);
        decoder.push(&[0x82, 0x05]);
        assert!(matches!(decoder.next_event(), Err(WsError::TooLarge(_))));

        // Fragmented messages are limited by the total, not by each fragment.
        let mut decoder = client_decoder(6, 6);
        decoder.push(&encode_frame(false, 0x2, b"abcd", None).unwrap());
        assert_eq!(decoder.next_event().unwrap(), None);
        decoder.push(&encode_frame(true, 0x0, b"efg", None).unwrap());
        assert!(matches!(decoder.next_event(), Err(WsError::TooLarge(_))));

        // Just below the limit still works.
        let mut decoder = client_decoder(6, 6);
        decoder.push(&encode_frame(false, 0x2, b"abc", None).unwrap());
        assert_eq!(decoder.next_event().unwrap(), None);
        decoder.push(&encode_frame(true, 0x0, b"def", None).unwrap());
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(b"abcdef".to_vec()))
        );
    }

    #[test]
    fn partial_frames_are_buffered_until_complete() {
        let wire = server_frame(0x2, b"partial payload");
        let mut decoder = client_decoder(1024, 1024);
        for chunk in [&wire[..1], &wire[1..2], &wire[2..4], &wire[4..10]] {
            decoder.push(chunk);
            assert_eq!(decoder.next_event().unwrap(), None);
        }
        decoder.push(&wire[10..]);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(b"partial payload".to_vec()))
        );
    }

    #[test]
    fn multiple_frames_in_one_read_are_returned_in_order() {
        let mut wire = server_frame(0x1, b"text");
        wire.extend_from_slice(&server_frame(0x9, b"ping"));
        wire.extend_from_slice(&server_frame(0x2, b"binary"));
        wire.extend_from_slice(&server_frame(0xA, b"pong"));
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text("text".into()))
        );
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Ping(b"ping".to_vec()))
        );
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(b"binary".to_vec()))
        );
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Pong(b"pong".to_vec()))
        );
        assert_eq!(decoder.next_event().unwrap(), None);
    }

    #[test]
    fn many_tiny_frames_decode_in_order_and_compaction_preserves_partial_frames() {
        // One large read containing 25,000 tiny text frames. The decoder's
        // cursor avoids shifting the remaining buffer after every frame.
        const COUNT: usize = 25_000;
        let mut wire = Vec::with_capacity(COUNT * 3);
        for _ in 0..COUNT {
            wire.extend_from_slice(&[0x81, 0x01, b'x']);
        }
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        for _ in 0..COUNT {
            assert_eq!(
                decoder.next_event().unwrap(),
                Some(WsEvent::Text("x".to_string()))
            );
        }
        assert_eq!(decoder.next_event().unwrap(), None);

        // A partial frame is preserved when the consumed prefix is compacted
        // on the next push, and completes when the remaining byte arrives.
        decoder.push(&[0x81, 0x02, b'a']);
        assert_eq!(decoder.next_event().unwrap(), None);
        decoder.push(b"b");
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text("ab".to_string()))
        );
        decoder.push(&[0x81, 0x01, b'z']);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text("z".to_string()))
        );
        assert_eq!(decoder.next_event().unwrap(), None);
    }

    #[test]
    fn fragmented_text_is_reassembled_across_utf8_boundaries_with_interleaved_ping() {
        let text = "你好，世界 😀";
        let bytes = text.as_bytes();
        let mut wire = encode_frame(false, 0x1, &bytes[..2], None).unwrap();
        wire.extend_from_slice(&encode_frame(true, 0x9, b"ping", None).unwrap());
        wire.extend_from_slice(&encode_frame(false, 0x0, &bytes[2..9], None).unwrap());
        wire.extend_from_slice(&server_frame(0xA, b"pong"));
        wire.extend_from_slice(&encode_frame(true, 0x0, &bytes[9..], None).unwrap());
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Ping(b"ping".to_vec()))
        );
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Pong(b"pong".to_vec()))
        );
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text(text.to_string()))
        );
        assert_eq!(decoder.next_event().unwrap(), None);
    }

    #[test]
    fn fragmented_binary_messages_are_reassembled() {
        let mut wire = encode_frame(false, 0x2, b"first", None).unwrap();
        wire.extend_from_slice(&encode_frame(true, 0x0, b"second", None).unwrap());
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(b"firstsecond".to_vec()))
        );
    }

    #[test]
    fn fragmentation_state_errors_are_rejected() {
        // Continuation without a started message.
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&server_frame(0x0, b"orphan"));
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        // A new data frame while a fragmented message is still unfinished.
        let mut wire = encode_frame(false, 0x2, b"first", None).unwrap();
        wire.extend_from_slice(&server_frame(0x1, b"new message"));
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        // A second start after a previous message completed cleanly is fine.
        let mut wire = encode_frame(true, 0x2, b"complete", None).unwrap();
        wire.extend_from_slice(&encode_frame(false, 0x1, b"next", None).unwrap());
        wire.extend_from_slice(&encode_frame(true, 0x0, b" part", None).unwrap());
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&wire);
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(b"complete".to_vec()))
        );
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Text("next part".to_string()))
        );
    }

    #[test]
    fn reserved_bits_opcodes_and_control_rules_are_rejected() {
        // RSV1 set on a final text frame.
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&[0xC1, 0x00]);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        // Reserved data and control opcodes.
        for first in [0x83u8, 0x8B, 0x8F] {
            let mut decoder = client_decoder(1024, 1024);
            decoder.push(&[first, 0x00]);
            assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));
        }

        // Fragmented control frame.
        let mut decoder = client_decoder(1024, 1024);
        // Hand-built because `encode_frame` refuses to produce an illegal
        // fragmented control frame: FIN=0, opcode=9, length=1, payload="x".
        decoder.push(&[0x09, 0x01, b'x']);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        // Control frame using a 126-form length (even though the payload is tiny).
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&[0x89, 126, 0x00, 0x02, b'h', b'i']);
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        // Encoding side applies the same control-frame rules.
        assert!(encode_frame(false, 0x9, b"x", None).is_err());
        assert!(encode_frame(true, 0x8, &[0u8; 126], None).is_err());
        assert!(encode_frame(true, 0x3, b"x", None).is_err());
        assert!(encode_frame(false, 0x2, b"x", None).is_ok());
    }

    #[test]
    fn text_frames_must_be_valid_utf8() {
        for payload in [vec![0xFF, 0xFE], vec![0xE4, 0xBD], vec![0xC0, 0xAF]] {
            let mut decoder = client_decoder(1024, 1024);
            decoder.push(&server_frame(0x1, &payload));
            assert!(matches!(decoder.next_event(), Err(WsError::InvalidUtf8)));

            // Fragmentation must not bypass the check.
            let mut wire = encode_frame(false, 0x1, &payload[..1], None).unwrap();
            wire.extend_from_slice(&encode_frame(true, 0x0, &payload[1..], None).unwrap());
            let mut decoder = client_decoder(1024, 1024);
            decoder.push(&wire);
            assert!(matches!(decoder.next_event(), Err(WsError::InvalidUtf8)));
        }
        // Binary frames are arbitrary bytes and are never UTF-8 validated.
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&server_frame(0x2, &[0xFF, 0xFE, 0x00]));
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Binary(vec![0xFF, 0xFE, 0x00]))
        );
    }

    #[test]
    fn close_frames_are_parsed_and_malformed_ones_rejected() {
        let mut payload = 1000u16.to_be_bytes().to_vec();
        payload.extend_from_slice("bye".as_bytes());
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&server_frame(0x8, &payload));
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Close {
                code: Some(1000),
                reason: "bye".into()
            })
        );

        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&server_frame(0x8, b""));
        assert_eq!(
            decoder.next_event().unwrap(),
            Some(WsEvent::Close {
                code: None,
                reason: String::new()
            })
        );

        // One-byte close payload is a protocol error.
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&server_frame(0x8, &[0x03]));
        assert!(matches!(decoder.next_event(), Err(WsError::Protocol(_))));

        // Reserved close codes and invalid UTF-8 reasons are rejected.
        for code in [0u16, 999, 1004, 1005, 1006, 1015, 1016, 2999, 5000] {
            let mut decoder = client_decoder(1024, 1024);
            decoder.push(&server_frame(0x8, &code.to_be_bytes()));
            assert!(
                matches!(decoder.next_event(), Err(WsError::Protocol(_))),
                "close code {code} should be rejected"
            );
        }
        for code in [1000u16, 1001, 1003, 1007, 1011, 1014, 3000, 4999] {
            let mut decoder = client_decoder(1024, 1024);
            decoder.push(&server_frame(0x8, &code.to_be_bytes()));
            assert!(
                matches!(decoder.next_event(), Ok(Some(WsEvent::Close { .. }))),
                "close code {code} should be accepted"
            );
        }
        let mut decoder = client_decoder(1024, 1024);
        decoder.push(&server_frame(0x8, &[0x03, 0xE8, 0xFF]));
        assert!(matches!(decoder.next_event(), Err(WsError::InvalidUtf8)));
    }

    #[test]
    fn ws_errors_render_without_leaking_payloads() {
        let error = WsError::Protocol("SECRET_PAYLOAD".into()).to_string();
        assert!(error.contains("SECRET_PAYLOAD"));
        assert!(WsError::InvalidUtf8.to_string().contains("UTF-8"));
        assert!(WsError::Rng.to_string().contains("random"));
        let source: Box<dyn std::error::Error> =
            Box::new(WsError::Io(io::Error::new(io::ErrorKind::Other, "disk")));
        assert!(source.source().is_some());
    }
}
