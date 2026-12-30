//! Recording failure classification and retry scheduling.
//!
//! Pure logic only: no I/O and no clock reads. The supervisor feeds evidence
//! from a reaped runtime and the latest room poll into [`classify_engine_exit`]
//! (or a failed start into [`classify_start_error`]), stores the resulting
//! [`RoomRetryState`] per room, and uses [`retry_delay`] to decide when the
//! next automatic attempt is due. The desktop shows the failure kind, retry
//! count and next retry time from that state.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use std::time::Duration;

/// Stable classification of why a recording attempt stopped or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FailureKind {
    /// The room is no longer live (normal end of a stream).
    Offline,
    /// The play URL / CDN address expired or was rejected and must be re-fetched.
    StreamExpired,
    /// Credentials or tokens were rejected (login expired, permission denied).
    Auth,
    /// Connection, DNS, TLS or timeout failures while the room is still live.
    Network,
    /// The recorder engine itself exited, crashed or produced no media.
    Engine,
    /// The attempt could not be started (arguments, local path, play-info shape).
    StartFailed,
    #[default]
    Unknown,
}

impl FailureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::StreamExpired => "stream_expired",
            Self::Auth => "auth",
            Self::Network => "network",
            Self::Engine => "engine",
            Self::StartFailed => "start_failed",
            Self::Unknown => "unknown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Offline => "主播下播",
            Self::StreamExpired => "直播地址过期",
            Self::Auth => "鉴权失效",
            Self::Network => "网络异常",
            Self::Engine => "引擎故障",
            Self::StartFailed => "启动失败",
            Self::Unknown => "未知原因",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim() {
            "offline" => Some(Self::Offline),
            "stream_expired" => Some(Self::StreamExpired),
            "auth" => Some(Self::Auth),
            "network" => Some(Self::Network),
            "engine" => Some(Self::Engine),
            "start_failed" => Some(Self::StartFailed),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// Whether the supervisor should schedule another automatic attempt while
    /// the room is still live. Only a confirmed offline room stops retrying.
    pub fn retryable(self) -> bool {
        !matches!(self, Self::Offline)
    }
}

// Substring signals are matched against lower-cased evidence (runtime error
// text plus the tail of the engine log). Order matters: a CDN 403/404 is an
// expired address first, an API 401 is an auth failure first.
const EXPIRED_SIGNALS: &[&str] = &[
    "http error 403",
    "403 forbidden",
    "http error 404",
    "404 not found",
    "http error 410",
    "410 gone",
    "stream not found",
    "stream not exist",
    "no such stream",
    "stream is not found",
    "url expired",
    "address expired",
    "link expired",
    "stream expired",
    "expired url",
    "地址过期",
    "链接已过期",
    "直播流不存在",
    "取流地址",
];

const AUTH_SIGNALS: &[&str] = &[
    "401 unauthorized",
    "http error 401",
    "unauthorized",
    "invalid credential",
    "authentication failed",
    "authorization failed",
    "auth failed",
    "invalid token",
    "token expired",
    "access token",
    "登录失效",
    "账号未登录",
    "未登录",
    "鉴权失败",
    "鉴权失效",
    "凭证失效",
    "b 站接口错误 -101",
    "b 站接口错误 -403",
];

const NETWORK_SIGNALS: &[&str] = &[
    "connection refused",
    "connection reset",
    "connection timed out",
    "connection failed",
    "connection to tcp://",
    // Windows FFmpeg reports socket failures as numeric errno values:
    // ECONNREFUSED prints "Error number -138 occurred".
    "error number -138",
    "error number -10061",
    "timed out",
    "timeout",
    "network error",
    "failed to resolve",
    "could not resolve",
    "temporary failure in name resolution",
    "name or service not known",
    "network is unreachable",
    "no route to host",
    "broken pipe",
    "unexpected eof",
    "input/output error",
    "unable to acquire security credentials",
    "tls",
    "ssl",
    "handshake",
    "请求 b 站接口失败",
    "无效 json",
    "bad status",
    "网络",
    "连接超时",
    "连接失败",
    "连接被重置",
];

const OFFLINE_SIGNALS: &[&str] = &[
    "未返回直播流",
    "未开播",
    "已下播",
    "直播已结束",
    "not live",
    "stream ended",
    "live has ended",
];

fn contains_any(text: &str, patterns: &[&str]) -> bool {
    patterns.iter().any(|pattern| text.contains(pattern))
}

/// Classify why a reaped attempt ended.
///
/// `still_live` comes from the latest successful room poll. When the room is
/// already known offline the attempt is a normal stream end regardless of the
/// engine's exit text. Otherwise engine output (stderr/stdout tail), the
/// runtime error text and the exit status are consulted in that order.
pub fn classify_engine_exit(
    still_live: bool,
    output_bytes: u64,
    exit_success: bool,
    message: &str,
    log_tail: &str,
) -> FailureKind {
    if !still_live {
        return FailureKind::Offline;
    }
    let mut evidence = String::with_capacity(message.len() + log_tail.len() + 2);
    evidence.push_str(message);
    evidence.push('\n');
    evidence.push_str(log_tail);
    let evidence = evidence.to_lowercase();
    if contains_any(&evidence, EXPIRED_SIGNALS) {
        return FailureKind::StreamExpired;
    }
    if contains_any(&evidence, AUTH_SIGNALS) {
        return FailureKind::Auth;
    }
    if contains_any(&evidence, NETWORK_SIGNALS) {
        return FailureKind::Network;
    }
    if !exit_success || output_bytes == 0 {
        return FailureKind::Engine;
    }
    FailureKind::Unknown
}

/// Classify a failed attempt start from its user-facing error message.
pub fn classify_start_error(message: &str) -> FailureKind {
    let text = message.to_lowercase();
    if contains_any(&text, OFFLINE_SIGNALS) {
        return FailureKind::Offline;
    }
    if contains_any(&text, EXPIRED_SIGNALS) {
        return FailureKind::StreamExpired;
    }
    if contains_any(&text, AUTH_SIGNALS) {
        return FailureKind::Auth;
    }
    if contains_any(&text, NETWORK_SIGNALS) {
        return FailureKind::Network;
    }
    FailureKind::StartFailed
}

/// Failures that are not the room's fault and must not consume its retry
/// schedule (concurrency limit, cancelled preparation).
pub fn is_shared_or_cancelled_start_error(message: &str) -> bool {
    let text = message.to_lowercase();
    text.contains("并发录制上限") || text.contains("已取消")
}

/// Delay before the next automatic attempt.
///
/// * `offline` never retries (the auto-start loop gates on live status anyway).
/// * When the user enabled "retry immediately", the first retry is immediate.
///   Later retries back off so a fast crash loop cannot hammer the platform.
/// * Network and expired-address failures recover quickly (5 s doubling to
///   60 s); auth failures back off slowly (60 s doubling to 15 min); engine and
///   start failures sit in between.
pub fn retry_delay(kind: FailureKind, attempts: u32, immediate: bool) -> Option<Duration> {
    if !kind.retryable() {
        return None;
    }
    if attempts == 0 || (immediate && attempts == 1) {
        return Some(Duration::ZERO);
    }
    let (base, cap) = match kind {
        FailureKind::Network | FailureKind::StreamExpired => (5u64, 60u64),
        FailureKind::Auth => (60, 900),
        FailureKind::Engine => (10, 300),
        FailureKind::StartFailed | FailureKind::Unknown => (15, 300),
        FailureKind::Offline => return None,
    };
    let exponent = attempts.saturating_sub(1).min(12);
    let seconds = base.saturating_mul(1u64 << exponent).min(cap);
    Some(Duration::from_secs(seconds))
}

pub fn delay_to_chrono(delay: Duration) -> ChronoDuration {
    ChronoDuration::from_std(delay).unwrap_or_else(|_| ChronoDuration::zero())
}

/// Runtime retry state for one room: how many consecutive automatic attempts
/// failed, what the last failure was and when the next attempt is due.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoomRetryState {
    pub attempts: u32,
    pub next_retry_at: Option<DateTime<Utc>>,
    pub failure_kind: Option<FailureKind>,
    pub message: String,
    pub failed_at: Option<DateTime<Utc>>,
}

impl RoomRetryState {
    /// Record a failure and schedule the next attempt. Returns `false` when
    /// the failure kind is not retryable (offline) and the state should be
    /// cleared instead.
    pub fn register_failure(
        &mut self,
        kind: FailureKind,
        message: impl Into<String>,
        immediate: bool,
        now: DateTime<Utc>,
    ) -> bool {
        let Some(delay) = retry_delay(kind, self.attempts.saturating_add(1), immediate) else {
            return false;
        };
        self.attempts = self.attempts.saturating_add(1);
        self.failure_kind = Some(kind);
        self.message = message.into();
        self.failed_at = Some(now);
        self.next_retry_at = Some(now + delay_to_chrono(delay));
        true
    }

    pub fn is_due(&self, now: DateTime<Utc>) -> bool {
        self.next_retry_at.is_none_or(|at| at <= now)
    }

    /// The scheduled attempt is starting now.
    pub fn begin_attempt(&mut self) {
        self.next_retry_at = None;
    }

    pub fn has_failures(&self) -> bool {
        self.attempts > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, second).unwrap()
    }

    #[test]
    fn offline_room_is_classified_as_offline_regardless_of_log_noise() {
        let kind = classify_engine_exit(
            false,
            1024,
            false,
            "录制进程退出",
            "HTTP error 403 Forbidden; connection reset by peer",
        );
        assert_eq!(kind, FailureKind::Offline);
        assert!(!kind.retryable());
        assert_eq!(retry_delay(kind, 1, true), None);
    }

    #[test]
    fn expired_address_and_cdn_status_codes_are_stream_expired() {
        for log in [
            "http://cdn.example/live.flv: Server returned 403 Forbidden (access denied)",
            "Server returned 404 Not Found",
            "HTTP error 410 Gone",
            "stream not found",
            "address expired",
        ] {
            assert_eq!(
                classify_engine_exit(true, 0, false, "", log),
                FailureKind::StreamExpired,
                "{log}"
            );
        }
    }

    #[test]
    fn credential_and_permission_failures_are_auth() {
        for log in [
            "401 Unauthorized",
            "authentication failed",
            "b 站接口错误 -101：账号未登录",
            "token expired",
            "登录失效，请重新登录",
        ] {
            assert_eq!(
                classify_engine_exit(true, 0, false, "", log),
                FailureKind::Auth,
                "{log}"
            );
        }
    }

    #[test]
    fn connection_and_tls_failures_are_network() {
        for log in [
            "Connection reset by peer",
            "Connection timed out",
            "failed to resolve host name",
            "Unable to acquire security credentials",
            "TLS handshake failed",
            "请求 B 站接口失败：Network Error",
            // Actual Windows FFmpeg stderr for a refused local connection.
            "Connection to tcp://127.0.0.1:61590 failed: Error number -138 occurred",
        ] {
            assert_eq!(
                classify_engine_exit(true, 0, false, "", log),
                FailureKind::Network,
                "{log}"
            );
        }
    }

    #[test]
    fn engine_crash_or_no_media_is_engine_failure() {
        assert_eq!(
            classify_engine_exit(true, 0, false, "访问冲突", ""),
            FailureKind::Engine
        );
        assert_eq!(
            classify_engine_exit(true, 0, true, "", ""),
            FailureKind::Engine
        );
        assert_eq!(
            classify_engine_exit(true, 4096, false, "exit code 1", ""),
            FailureKind::Engine
        );
        // A clean exit with usable output while the room is still live has no
        // failure signal at all.
        assert_eq!(
            classify_engine_exit(true, 4096, true, "", ""),
            FailureKind::Unknown
        );
    }

    #[test]
    fn start_errors_are_classified_from_the_message() {
        assert_eq!(
            classify_start_error("stream_unavailable: B 站未返回直播流（可能未开播、付费/权限直播或接口受限）"),
            FailureKind::Offline
        );
        assert_eq!(
            classify_start_error("请求 B 站接口失败：Connection Failed"),
            FailureKind::Network
        );
        assert_eq!(
            classify_start_error("B 站接口错误 -101：账号未登录"),
            FailureKind::Auth
        );
        assert_eq!(
            classify_start_error("无法创建录制子目录：拒绝访问"),
            FailureKind::StartFailed
        );
        assert!(is_shared_or_cancelled_start_error("已达到并发录制上限 3"));
        assert!(is_shared_or_cancelled_start_error("录制启动已取消"));
        assert!(!is_shared_or_cancelled_start_error("stream_unavailable: 未开播"));
    }

    #[test]
    fn retry_delay_backs_off_per_kind_and_respects_immediate_first_retry() {
        assert_eq!(retry_delay(FailureKind::Network, 1, true), Some(Duration::ZERO));
        assert_eq!(retry_delay(FailureKind::Network, 1, false), Some(Duration::from_secs(5)));
        assert_eq!(retry_delay(FailureKind::Network, 2, true), Some(Duration::from_secs(10)));
        assert_eq!(retry_delay(FailureKind::Network, 3, true), Some(Duration::from_secs(20)));
        assert_eq!(retry_delay(FailureKind::Network, 9, true), Some(Duration::from_secs(60)));
        assert_eq!(retry_delay(FailureKind::StreamExpired, 2, false), Some(Duration::from_secs(10)));
        assert_eq!(retry_delay(FailureKind::Auth, 1, false), Some(Duration::from_secs(60)));
        assert_eq!(retry_delay(FailureKind::Auth, 2, false), Some(Duration::from_secs(120)));
        assert_eq!(retry_delay(FailureKind::Auth, 20, true), Some(Duration::from_secs(900)));
        assert_eq!(retry_delay(FailureKind::Engine, 1, true), Some(Duration::ZERO));
        assert_eq!(retry_delay(FailureKind::Engine, 2, true), Some(Duration::from_secs(20)));
        assert_eq!(retry_delay(FailureKind::Engine, 10, true), Some(Duration::from_secs(300)));
        assert_eq!(retry_delay(FailureKind::StartFailed, 1, false), Some(Duration::from_secs(15)));
        assert_eq!(retry_delay(FailureKind::Unknown, 5, false), Some(Duration::from_secs(240)));
        assert_eq!(retry_delay(FailureKind::Offline, 1, false), None);
    }

    #[test]
    fn room_retry_state_tracks_attempts_and_due_time() {
        let mut state = RoomRetryState::default();
        assert!(state.is_due(at(0)), "fresh state is always due");
        assert!(!state.has_failures());

        assert!(state.register_failure(FailureKind::Network, "connection reset", true, at(0)));
        assert_eq!(state.attempts, 1);
        assert_eq!(state.failure_kind, Some(FailureKind::Network));
        assert_eq!(state.next_retry_at, Some(at(0)), "immediate first retry");
        assert!(state.is_due(at(0)));

        state.begin_attempt();
        assert_eq!(state.next_retry_at, None);
        assert_eq!(state.attempts, 1, "count survives the running attempt");

        // Second failure backs off and is not due before its scheduled time.
        assert!(state.register_failure(FailureKind::Network, "connection reset", true, at(10)));
        assert_eq!(state.attempts, 2);
        assert_eq!(state.next_retry_at, Some(at(20)));
        assert!(!state.is_due(at(19)));
        assert!(state.is_due(at(20)));

        // Offline is not retryable: the caller clears the state instead.
        let mut offline = RoomRetryState::default();
        assert!(!offline.register_failure(FailureKind::Offline, "stream ended", true, at(0)));
        assert!(!offline.has_failures());
        assert_eq!(offline.next_retry_at, None);
    }

    #[test]
    fn failure_kind_codes_round_trip() {
        for kind in [
            FailureKind::Offline,
            FailureKind::StreamExpired,
            FailureKind::Auth,
            FailureKind::Network,
            FailureKind::Engine,
            FailureKind::StartFailed,
            FailureKind::Unknown,
        ] {
            assert_eq!(FailureKind::from_code(kind.as_str()), Some(kind));
            assert!(!kind.label().is_empty());
        }
        assert_eq!(FailureKind::from_code("interrupted"), None);
        assert_eq!(FailureKind::from_code("nonsense"), None);
    }
}
