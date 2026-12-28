// BiliLiveLoom danmaku engine — independent implementation.
//
// Protocol, message and XML concepts are derived from biliup's danmaku crate
// (https://github.com/biliup/biliup), dual-licensed MIT OR Apache-2.0.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Shared configuration types for the live transport and segment capture.
//!
//! [`DanmakuIdentity`], [`RetryPolicy`], [`Timeouts`] and
//! [`DanmakuCaptureOptions`] are used by [`crate::DanmakuLiveSession`] and the
//! segment coordinator. There is no file-oriented recorder configuration any
//! more: output paths are chosen by the core per video segment.

use crate::event::{DEFAULT_RAW_MAX_BYTES, RawRetention};
use std::fmt;
use std::time::Duration;

/// The public, unauthenticated Bilibili live danmaku WebSocket endpoint.
pub const DEFAULT_WS_ENDPOINT: &str = "wss://broadcastlv.chat.bilibili.com/sub";

/// A configuration problem detected before any file or thread is created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    message: String,
}

impl ConfigError {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Identity used in the Bilibili `AUTH` packet.
///
/// The default is anonymous public-room mode: `uid = 0` and an empty token.
/// The crate never reads cookies or other browser credentials. An empty token
/// makes the recorder fetch an anonymous token from Bilibili's public
/// `getDanmuInfo` endpoint before each connection attempt. A caller may bypass
/// that fetch by supplying an already obtained token with
/// [`Self::authenticated`]. The token is redacted from `Debug` formatting.
#[derive(Clone, PartialEq, Eq)]
pub struct DanmakuIdentity {
    /// Authenticated user id; `0` means anonymous.
    pub uid: u64,
    /// WebSocket auth token (`AUTH` body field `key`); empty when anonymous.
    pub token: String,
    /// Optional `buvid3` value sent as the WebSocket auth body's `buvid` field
    /// and as the `buvid3` cookie on the token request. Reference clients always
    /// send one (without it some server edges stop delivering notifications);
    /// the recorder generates a local one for the attempt when this is empty.
    pub buvid: String,
}

impl Default for DanmakuIdentity {
    fn default() -> Self {
        Self {
            uid: 0,
            token: String::new(),
            buvid: String::new(),
        }
    }
}

impl fmt::Debug for DanmakuIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token = if self.token.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        let buvid = if self.buvid.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("DanmakuIdentity")
            .field("uid", &self.uid)
            .field("token", &token)
            .field("buvid", &buvid)
            .finish()
    }
}

impl DanmakuIdentity {
    /// Anonymous identity (`uid = 0`, empty token).
    pub fn anonymous() -> Self {
        Self::default()
    }

    /// Supply a token obtained outside the recorder and skip the automatic
    /// anonymous-token fetch. `uid = 0` with a token means a pre-fetched
    /// anonymous token; a non-zero `uid` is the extension point for a future,
    /// explicitly authorized login flow. The caller is responsible for
    /// obtaining `token` legitimately; this crate never reads cookies or
    /// credentials from the environment.
    pub fn authenticated(uid: u64, token: impl Into<String>) -> Self {
        Self {
            uid,
            token: token.into(),
            buvid: String::new(),
        }
    }

    /// Attach a `buvid3` value for the auth packet and token request. The
    /// value is a device id, not an auth token, but it is still redacted from
    /// `Debug` output to keep all credential-like values out of logs.
    pub fn with_buvid(mut self, buvid: impl Into<String>) -> Self {
        self.buvid = buvid.into();
        self
    }
}

/// Retry and exponential-backoff policy for reconnects.
///
/// After a failed connection attempt the worker waits
/// `min(max_backoff, initial_backoff * multiplier^(failures - 1))`, optionally
/// extended by up to `jitter * base` (uniform), and always capped at
/// `max_backoff`. A successfully authenticated connection resets the failure
/// counter.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryPolicy {
    /// Delay after the first failed attempt. Must be greater than zero.
    pub initial_backoff: Duration,
    /// Hard upper bound for any single retry delay.
    pub max_backoff: Duration,
    /// Exponential growth factor; finite and at least `1.0`.
    pub multiplier: f64,
    /// Fraction of the base delay added as random jitter, in `0.0..=1.0`.
    /// `0.0` makes reconnects deterministic.
    pub jitter: f64,
    /// Maximum number of consecutive retries after failed attempts before the
    /// transport gives up. `None` retries until stopped. `Some(0)` means no
    /// retry at all. The budget resets after a successfully authenticated
    /// connection.
    pub max_retries: Option<u32>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            multiplier: 2.0,
            jitter: 0.2,
            max_retries: None,
        }
    }
}

impl RetryPolicy {
    /// Validate the policy without performing any I/O.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.initial_backoff.is_zero() {
            return Err(ConfigError::new(
                "retry.initial_backoff must be greater than zero",
            ));
        }
        if self.max_backoff < self.initial_backoff {
            return Err(ConfigError::new(
                "retry.max_backoff must be greater than or equal to retry.initial_backoff",
            ));
        }
        if !self.multiplier.is_finite() || self.multiplier < 1.0 {
            return Err(ConfigError::new(
                "retry.multiplier must be a finite number greater than or equal to 1.0",
            ));
        }
        if !self.jitter.is_finite() || !(0.0..=1.0).contains(&self.jitter) {
            return Err(ConfigError::new(
                "retry.jitter must be a finite number within 0.0..=1.0",
            ));
        }
        Ok(())
    }
}

/// Network timeouts and heartbeat timing.
///
/// WebSocket reads use a short polling timeout and check their deadline and the
/// stop flag before every read, so the worker can send heartbeats, flush the
/// XML, notice idle connections and react to stop requests promptly even when
/// a peer trickles a partial frame.
///
/// These values do **not** bound the operating system's DNS lookup
/// (`ToSocketAddrs`, used for WebSocket hosts and inside the token HTTP
/// client). The standard library exposes no cancellation or deadline hook for
/// that call: `stop()` returns immediately, but `join()`/`Drop` may wait for
/// DNS resolution to return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timeouts {
    /// TCP connect timeout per resolved address. It starts after DNS
    /// resolution and does not bound the OS lookup itself.
    pub connect: Duration,
    /// Budget for the TLS handshake, the WebSocket upgrade response and the
    /// Bilibili auth reply (each stage uses this budget). Also the overall
    /// request timeout passed to each anonymous-token HTTP call; an OS DNS
    /// lookup inside that call is not separately bounded by this crate.
    pub handshake: Duration,
    /// Socket write timeout.
    pub write: Duration,
    /// Interval between Bilibili heartbeat packets.
    pub heartbeat: Duration,
    /// Reconnect when no inbound WebSocket message has arrived for this long.
    /// Must be at least `heartbeat`.
    pub idle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(8),
            handshake: Duration::from_secs(8),
            write: Duration::from_secs(10),
            heartbeat: Duration::from_secs(30),
            idle: Duration::from_secs(90),
        }
    }
}

impl Timeouts {
    /// Validate the timeouts without performing any I/O.
    pub fn validate(&self) -> Result<(), ConfigError> {
        for (name, value) in [
            ("connect", self.connect),
            ("handshake", self.handshake),
            ("write", self.write),
            ("heartbeat", self.heartbeat),
            ("idle", self.idle),
        ] {
            if value.is_zero() {
                return Err(ConfigError::new(format!(
                    "timeouts.{name} must be greater than zero"
                )));
            }
        }
        if self.idle < self.heartbeat {
            return Err(ConfigError::new(
                "timeouts.idle must be greater than or equal to timeouts.heartbeat",
            ));
        }
        Ok(())
    }
}

/// Danmaku content options resolved once for a live session.
///
/// This is the crate-side structure a future session binding (the core
/// `DanmakuCaptureOptions` in `docs/phase0-danmaku-binding.md`) can pass. It is
/// intentionally independent of the settings/serde types in the backend: the
/// backend maps its `recorder_danmaku*` switches onto it once per live session,
/// and it is not wired to settings here.
///
/// Mapping from the existing settings:
///
/// | Field | Current setting | Default |
/// |---|---|---|
/// | master enabled | `recorder_danmaku` / room `danmaku_enabled` (checked by the caller) | false |
/// | `gift` | `recorder_danmaku_gift` | false |
/// | `super_chat` | `recorder_danmaku_superchat` | true |
/// | `guard` | `recorder_danmaku_guard` | true |
/// | `room_changes` | new setting | true |
/// | `server_timestamp` | new setting | true |
/// | `raw` | `recorder_danmaku_raw` | false |
///
/// A disabled kind is meant to be filtered *before* XML/stat reporting and
/// counted as "filtered disabled kind", not as a dropped/failed row. Use
/// [`Self::records`] (available as an inherent method from the XML row module)
/// and [`Self::raw_retention`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DanmakuCaptureOptions {
    /// Record `SEND_GIFT` rows.
    pub gift: bool,
    /// Record `SUPER_CHAT_MESSAGE` rows.
    pub super_chat: bool,
    /// Record `GUARD_BUY` rows.
    pub guard: bool,
    /// Record `ROOM_CHANGE` rows.
    pub room_changes: bool,
    /// Put validated platform timestamps into `p[4]`/`server_ts` and mark rows
    /// with `ts_src="server"`. When false, rows use host receive time and
    /// `ts_src="host"`.
    pub server_timestamp: bool,
    /// Attach bounded raw JSON attributes to rows and keep raw JSON on parsed
    /// events/notifications.
    pub raw: bool,
}

impl Default for DanmakuCaptureOptions {
    fn default() -> Self {
        Self {
            gift: false,
            super_chat: true,
            guard: true,
            room_changes: true,
            server_timestamp: true,
            raw: false,
        }
    }
}

impl DanmakuCaptureOptions {
    /// Raw retention to pass to [`crate::parse_notification`]. The row raw and
    /// the full notification raw are each bounded by
    /// [`DEFAULT_RAW_MAX_BYTES`] when enabled; disabled means nothing is kept.
    pub fn raw_retention(&self) -> RawRetention {
        if self.raw {
            RawRetention::bounded(DEFAULT_RAW_MAX_BYTES)
        } else {
            RawRetention::off()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retry_without_jitter() -> RetryPolicy {
        RetryPolicy {
            jitter: 0.0,
            ..RetryPolicy::default()
        }
    }

    #[test]
    fn invalid_retry_policies_are_rejected() {
        let base = retry_without_jitter();
        let too_small_max = RetryPolicy {
            max_backoff: Duration::from_millis(500),
            ..base.clone()
        };
        let zero_initial = RetryPolicy {
            initial_backoff: Duration::ZERO,
            ..base.clone()
        };
        let slow_growth = RetryPolicy {
            multiplier: 0.5,
            ..base.clone()
        };
        let nan_growth = RetryPolicy {
            multiplier: f64::NAN,
            ..base.clone()
        };
        let negative_jitter = RetryPolicy {
            jitter: -0.1,
            ..base.clone()
        };
        let huge_jitter = RetryPolicy {
            jitter: 1.01,
            ..base
        };
        for policy in [
            too_small_max,
            zero_initial,
            slow_growth,
            nan_growth,
            negative_jitter,
            huge_jitter,
        ] {
            assert!(policy.validate().is_err(), "policy should be invalid: {policy:?}");
        }
    }

    #[test]
    fn zero_timeouts_and_idle_below_heartbeat_are_rejected() {
        let base = Timeouts::default();
        for timeouts in [
            Timeouts {
                connect: Duration::ZERO,
                ..base.clone()
            },
            Timeouts {
                handshake: Duration::ZERO,
                ..base.clone()
            },
            Timeouts {
                write: Duration::ZERO,
                ..base.clone()
            },
            Timeouts {
                heartbeat: Duration::ZERO,
                ..base.clone()
            },
            Timeouts {
                idle: Duration::ZERO,
                ..base.clone()
            },
            Timeouts {
                heartbeat: Duration::from_secs(40),
                idle: Duration::from_secs(30),
                ..base.clone()
            },
        ] {
            assert!(timeouts.validate().is_err(), "timeouts should be invalid: {timeouts:?}");
        }
        let minimum_valid = Timeouts {
            heartbeat: Duration::from_secs(5),
            idle: Duration::from_secs(5),
            ..base
        };
        minimum_valid.validate().unwrap();
    }

    #[test]
    fn identity_debug_redacts_the_token() {
        let identity = DanmakuIdentity::authenticated(12345, "super-secret-token");
        let rendered = format!("{identity:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("12345"));
        let anonymous = format!("{:?}", DanmakuIdentity::anonymous());
        assert!(anonymous.contains("<empty>"));
    }

    #[test]
    fn capture_options_default_to_full_content_with_raw_off() {
        let options = DanmakuCaptureOptions::default();
        assert!(!options.gift);
        assert!(options.super_chat);
        assert!(options.guard);
        assert!(options.room_changes);
        assert!(options.server_timestamp);
        assert!(!options.raw);
        assert_eq!(options.raw_retention(), RawRetention::off());
        let raw = DanmakuCaptureOptions {
            raw: true,
            ..DanmakuCaptureOptions::default()
        };
        assert_eq!(raw.raw_retention(), RawRetention::bounded(DEFAULT_RAW_MAX_BYTES));
    }

    #[test]
    fn default_policy_values_match_documentation() {
        let policy = RetryPolicy::default();
        assert_eq!(policy.initial_backoff, Duration::from_secs(1));
        assert_eq!(policy.max_backoff, Duration::from_secs(30));
        assert_eq!(policy.multiplier, 2.0);
        assert_eq!(policy.jitter, 0.2);
        assert_eq!(policy.max_retries, None);

        let timeouts = Timeouts::default();
        assert_eq!(timeouts.connect, Duration::from_secs(8));
        assert_eq!(timeouts.handshake, Duration::from_secs(8));
        assert_eq!(timeouts.write, Duration::from_secs(10));
        assert_eq!(timeouts.heartbeat, Duration::from_secs(30));
        assert_eq!(timeouts.idle, Duration::from_secs(90));
    }
}
