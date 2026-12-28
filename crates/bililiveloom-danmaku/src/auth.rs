// BiliLiveLoom danmaku engine — independent implementation.
//
// Cookie/uid/buvid handling follows the authenticated Bilibili live flow used
// by biliup's danmaku crate (MIT OR Apache-2.0), BililiveRecorder and
// rust-srec: account cookies are sent only to `getDanmuInfo`, the WebSocket auth
// body carries `uid` and `buvid`, and a `buvid3` cookie is included. No source
// code is copied verbatim. This file is part of BiliLiveLoom and is licensed
// GPL-3.0-or-later.

//! In-memory account credentials for authenticated danmaku token acquisition.
//!
//! **Storage rule.** [`DanmakuCredentials`] is an in-memory value only. It is
//! not serializable, is not read from the environment or a keychain by this
//! crate, and its `Debug` output never contains cookie values. The caller (a
//! future account/lease provider) is responsible for obtaining the cookie
//! legitimately and for not persisting it. The WebSocket handshake never
//! carries cookies; only the `getDanmuInfo` HTTP request built by
//! [`crate::TokenSource`] does.
//!
//! A cookie is accepted only when it contains both a non-empty `SESSDATA` and a
//! positive numeric `DedeUserID`; conflicting or invalid `DedeUserID` values
//! are rejected with an error that never echoes the cookie. `buvid3` is
//! extracted when present and otherwise generated locally for the request and
//! the WebSocket auth body (both reference implementations always send one).
//!
//! # Assumptions
//!
//! * `getDanmuInfo` is called with the same WBI-signed query as anonymous mode
//!   (`id`, `type`, `web_location`, `wts`, `w_rid`) and a `Cookie` header made
//!   of the account cookies plus a `buvid3`. That is what the current Bilibili
//!   web client and the reference recorders do; if the endpoint changes, the
//!   request builder is the single place to adapt.
//! * The token returned for a logged-in cookie must be used with the matching
//!   non-zero `uid` in the WebSocket auth packet. The crate enforces this by
//!   deriving the uid from `DedeUserID` and rejecting a cookie without one.
//! * The account lease itself (which account, refresh, revocation) belongs to
//!   the host. This module only turns a supplied cookie into a room token and
//!   an auth identity.

use crate::config::ConfigError;
use crate::md5::md5_hex;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Process-local counter that makes generated buvids distinct even when two
/// values are generated in the same clock tick.
static BUVID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Account cookie for authenticated danmaku token acquisition.
///
/// Construct with [`Self::from_cookie`]; the cookie is validated immediately.
/// The original string is retained only in memory so the token request can
/// forward the account cookies. `Debug` is redacted and there is deliberately
/// no `serde` implementation or accessor for the raw cookie.
#[derive(Clone)]
pub struct DanmakuCredentials {
    cookie: String,
    uid: u64,
    buvid3: Option<String>,
    /// Generated once at construction so the token-request `buvid3` cookie and
    /// the WebSocket auth body's `buvid` are always the same value for one
    /// attempt/credential object.
    fallback_buvid3: String,
}

impl PartialEq for DanmakuCredentials {
    fn eq(&self, other: &Self) -> bool {
        // uid/buvid3 are derived from the cookie. The generated fallback buvid
        // is intentionally not part of equality.
        self.cookie == other.cookie
    }
}

impl Eq for DanmakuCredentials {}

impl fmt::Debug for DanmakuCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DanmakuCredentials")
            .field("uid", &self.uid)
            .field("cookie", &"<redacted>")
            .field(
                "buvid3",
                &if self.buvid3.is_some() {
                    "<redacted>"
                } else {
                    "<generated>"
                },
            )
            .finish()
    }
}

impl DanmakuCredentials {
    /// Validate and wrap an account cookie string such as
    /// `"SESSDATA=...; DedeUserID=12345; buvid3=..."`.
    ///
    /// Errors contain only a fixed description; cookie values are never echoed.
    pub fn from_cookie(cookie: impl Into<String>) -> Result<Self, ConfigError> {
        let cookie = cookie.into();
        if cookie.trim().is_empty() {
            return Err(ConfigError::new("danmaku account cookie must not be empty"));
        }
        if cookie.chars().any(char::is_control) {
            return Err(ConfigError::new(
                "danmaku account cookie must not contain control characters",
            ));
        }

        let mut has_session = false;
        let mut uid: Option<u64> = None;
        let mut buvid3: Option<String> = None;
        for part in cookie.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((name, value)) = part.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            match name {
                "SESSDATA" => {
                    if value.is_empty() {
                        return Err(ConfigError::new(
                            "danmaku account cookie has an empty SESSDATA",
                        ));
                    }
                    has_session = true;
                }
                "DedeUserID" => {
                    let parsed = value
                        .parse::<u64>()
                        .ok()
                        .filter(|uid| *uid > 0)
                        .ok_or_else(|| {
                            ConfigError::new(
                                "danmaku account cookie has an invalid DedeUserID (value redacted)",
                            )
                        })?;
                    if uid.is_some_and(|previous| previous != parsed) {
                        return Err(ConfigError::new(
                            "danmaku account cookie has conflicting DedeUserID values (values redacted)",
                        ));
                    }
                    uid = Some(parsed);
                }
                "buvid3" => {
                    if !value.is_empty() && buvid3.is_none() {
                        buvid3 = Some(value.to_owned());
                    }
                }
                _ => {}
            }
        }

        if !has_session {
            return Err(ConfigError::new(
                "danmaku account cookie is missing SESSDATA",
            ));
        }
        let uid = uid.ok_or_else(|| {
            ConfigError::new(
                "danmaku account cookie is missing a valid DedeUserID (required with SESSDATA; value redacted)",
            )
        })?;
        Ok(Self {
            cookie,
            uid,
            buvid3,
            fallback_buvid3: generate_buvid3(),
        })
    }

    /// The non-zero account uid derived from `DedeUserID`.
    pub fn uid(&self) -> u64 {
        self.uid
    }

    /// The account's `buvid3` cookie value, when it supplied one.
    pub fn buvid3(&self) -> Option<&str> {
        self.buvid3.as_deref()
    }

    /// Build the `Cookie` header for `getDanmuInfo`: the account cookies
    /// without OAuth `refresh_token` entries, guaranteed to contain a
    /// `buvid3` (the account's, or `fallback_buvid3`).
    ///
    /// This is crate-visible on purpose: it contains a secret and must not be
    /// logged. It is only placed into the token HTTP request header.
    pub(crate) fn request_cookie(&self, fallback_buvid3: &str) -> String {
        let mut parts: Vec<String> = Vec::new();
        let mut has_buvid3 = false;
        for part in self.cookie.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let Some((name, value)) = part.split_once('=') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name == "refresh_token" || name == "bili_refresh_token" {
                continue;
            }
            if name == "buvid3" && !value.is_empty() {
                has_buvid3 = true;
            }
            parts.push(format!("{name}={value}"));
        }
        if !has_buvid3 {
            parts.insert(0, format!("buvid3={fallback_buvid3}"));
        }
        parts.join("; ")
    }

    /// The `buvid3` to use for auth/requests: the cookie's own value, or a
    /// freshly generated local one. Never empty.
    pub(crate) fn request_buvid3(&self) -> String {
        self.buvid3
            .clone()
            .unwrap_or_else(|| self.fallback_buvid3.clone())
    }
}

/// Generate a random-looking `buvid3` value locally.
///
/// Bilibili's web client sends a `buvid3` cookie and includes the same value
/// as `buvid` in the WebSocket auth packet; reference clients generate one
/// when the caller has none. This is not a tracked device id — it is derived
/// from the clock, process id and a counter through MD5 so it has the expected
/// shape (`8-4-4-4-12` uppercase hex followed by `infoc`) without adding a
/// dependency. It is not a credential and is safe to log.
pub fn generate_buvid3() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let counter = BUVID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let seed = format!("{nanos}-{}-{counter}", std::process::id());
    let hex = md5_hex(seed.as_bytes()).to_ascii_uppercase();
    format!(
        "{}-{}-{}-{}-{}infoc",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_COOKIE: &str =
        "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; bili_jct=FIXTURE_JCT; buvid3=FIXTURE-BUVID3-infoc; refresh_token=FIXTURE_REFRESH";

    #[test]
    fn parses_uid_and_buvid3_from_a_fixture_cookie() {
        let credentials = DanmakuCredentials::from_cookie(FIXTURE_COOKIE).unwrap();
        assert_eq!(credentials.uid(), 12345);
        assert_eq!(credentials.buvid3(), Some("FIXTURE-BUVID3-infoc"));
        assert_eq!(credentials, DanmakuCredentials::from_cookie(FIXTURE_COOKIE).unwrap());
    }

    #[test]
    fn invalid_and_incomplete_cookies_are_rejected_without_echoing_values() {
        for cookie in [
            "",
            "   ",
            "DedeUserID=12345; buvid3=x",
            "SESSDATA=; DedeUserID=12345",
            "SESSDATA=FIXTURE_SESSDATA_VALUE",
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=abc",
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=0",
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; DedeUserID=54321",
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345\r\nX-Injected: yes",
        ] {
            let error = DanmakuCredentials::from_cookie(cookie).unwrap_err().to_string();
            assert!(!error.is_empty());
            assert!(!error.contains("FIXTURE"), "error leaked a cookie value: {error}");
        }
        // The same-value duplicate is accepted.
        DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345; DedeUserID=12345",
        )
        .unwrap();
    }

    #[test]
    fn debug_output_redacts_cookie_and_buvid_values() {
        let credentials = DanmakuCredentials::from_cookie(FIXTURE_COOKIE).unwrap();
        let rendered = format!("{credentials:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("12345"));
        for secret in [
            "FIXTURE_SESSDATA_VALUE",
            "FIXTURE_JCT",
            "FIXTURE-BUVID3-infoc",
            "FIXTURE_REFRESH",
        ] {
            assert!(!rendered.contains(secret), "Debug leaked {secret}: {rendered}");
        }
    }

    #[test]
    fn request_cookie_strips_refresh_token_and_guarantees_buvid3() {
        let credentials = DanmakuCredentials::from_cookie(FIXTURE_COOKIE).unwrap();
        let header = credentials.request_cookie("GENERATED-FALLBACK-infoc");
        assert!(header.contains("SESSDATA=FIXTURE_SESSDATA_VALUE"));
        assert!(header.contains("DedeUserID=12345"));
        assert!(header.contains("bili_jct=FIXTURE_JCT"));
        assert!(header.contains("buvid3=FIXTURE-BUVID3-infoc"));
        assert!(!header.contains("refresh_token"));
        assert!(!header.contains("GENERATED-FALLBACK-infoc"));
        // Well-formed single header value: no line breaks.
        assert!(!header.contains('\r') && !header.contains('\n'));

        let without_buvid =
            DanmakuCredentials::from_cookie("SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345")
                .unwrap();
        let header = without_buvid.request_cookie("GENERATED-FALLBACK-infoc");
        assert!(header.starts_with("buvid3=GENERATED-FALLBACK-infoc; "));
        assert_eq!(without_buvid.request_buvid3().len(), 8 + 1 + 4 + 1 + 4 + 1 + 4 + 1 + 12 + 5);
    }

    #[test]
    fn missing_buvid3_uses_a_generated_value_with_the_reference_shape() {
        let credentials =
            DanmakuCredentials::from_cookie("SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345")
                .unwrap();
        let buvid = credentials.request_buvid3();
        // The fallback is generated once and reused, so the token-request
        // cookie and the auth body always carry the same buvid value.
        assert_eq!(buvid, credentials.request_buvid3());
        assert!(
            credentials
                .request_cookie(&buvid)
                .starts_with(&format!("buvid3={buvid}; "))
        );
        let parts: Vec<&str> = buvid.split('-').collect();
        assert_eq!(parts.len(), 5, "{buvid}");
        assert_eq!(parts[0].len(), 8);
        assert_eq!(parts[1].len(), 4);
        assert_eq!(parts[2].len(), 4);
        assert_eq!(parts[3].len(), 4);
        assert!(parts[4].ends_with("infoc"));
        assert_eq!(parts[4].len(), 12 + 5);
        assert!(buvid.chars().all(|character| character.is_ascii_hexdigit() || character == '-' || character.is_ascii_lowercase()));
    }

    #[test]
    fn generated_buvids_are_distinct_and_well_formed() {
        let first = generate_buvid3();
        let second = generate_buvid3();
        assert_ne!(first, second);
        assert!(first.ends_with("infoc"));
        assert_eq!(first.matches('-').count(), 4);
        assert!(first.split('-').all(|part| !part.is_empty()));
    }

    #[test]
    fn hidden_buvid_presence_is_reported_without_the_value() {
        let credentials = DanmakuCredentials::from_cookie(FIXTURE_COOKIE).unwrap();
        assert!(format!("{credentials:?}").contains("<redacted>"));
        let credentials =
            DanmakuCredentials::from_cookie("SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=12345")
                .unwrap();
        assert!(format!("{credentials:?}").contains("<generated>"));
    }
}
