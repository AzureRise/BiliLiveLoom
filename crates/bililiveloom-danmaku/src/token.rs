// BiliLiveLoom danmaku engine — independent implementation.
//
// Anonymous token acquisition follows the public getDanmuInfo flow used by
// biliup's danmaku crate (https://github.com/biliup/biliup, WBI signing and
// getDanmuInfo) and BililiveRecorder's Wbi implementation, both licensed
// MIT/Apache-2.0 / GPL-3.0 respectively. No source code is copied verbatim
// and no user cookies or credentials are used. This file is part of
// BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Anonymous Bilibili danmaku token acquisition.
//!
//! Current Bilibili servers reject a WebSocket auth packet with an empty
//! `key` (the connection is closed before an auth reply). To stay anonymous
//! while still connecting, the recorder fetches an *anonymous* token from the
//! public `getDanmuInfo` endpoint using WBI request signing:
//!
//! 1. `GET https://api.bilibili.com/x/web-interface/nav` returns two WBI key
//!    URLs (even when the API reports "not logged in", `code: -101`); their
//!    file stems are mixed with the standard 64-entry permutation table.
//! 2. `id`, `type`, `web_location` and `wts` are sorted, percent-encoded, and
//!    signed with `w_rid = md5(query + mixin_key)`.
//! 3. `GET .../getDanmuInfo?...&w_rid=...` returns the token placed in the
//!    auth packet's `key` field.
//!
//! Only the public API is contacted. No `Cookie`, `Authorization` or browser
//! data is read or sent; the probe/fixture tests verify that requests contain
//! no cookie header. A caller that already has a token (for example from a
//! future authenticated flow, or a pre-fetched anonymous token) can supply it
//! through `DanmakuIdentity`, in which case this module is not used.

use crate::config::Timeouts;
use crate::md5::md5_hex;
use chrono::Utc;
use serde_json::Value;
use std::fmt;
use std::io::Read;
use std::time::{Duration, Instant};

const NAV_URL: &str = "https://api.bilibili.com/x/web-interface/nav";
const DANMU_INFO_URL: &str = "https://api.live.bilibili.com/xlive/web-room/v1/index/getDanmuInfo";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0.0.0 Safari/537.36";
const REFERER: &str = "https://live.bilibili.com/";
/// Upper bound for either JSON API response we parse.
const MAX_API_RESPONSE_BYTES: u64 = 256 * 1024;
/// WBI key rotation period used by the reference clients.
const WBI_KEY_TTL: Duration = Duration::from_secs(2 * 60 * 60);

/// WBI mixin permutation from Bilibili's web client.
const KEY_MAP: [usize; 64] = [
    46, 47, 18, 2, 53, 8, 23, 32, 15, 50, 10, 31, 58, 3, 45, 35, 27, 43, 5, 49, 33, 9, 42, 19, 29,
    28, 14, 39, 12, 38, 41, 13, 37, 48, 7, 16, 24, 55, 40, 61, 26, 17, 0, 1, 60, 51, 30, 4, 22, 25,
    54, 21, 56, 59, 6, 63, 57, 62, 11, 36, 20, 34, 44, 52,
];

/// An anonymous token returned by `getDanmuInfo`. `Debug` redacts it.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AnonymousToken {
    pub(crate) token: String,
}

impl fmt::Debug for AnonymousToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token = if self.token.is_empty() {
            "<empty>"
        } else {
            "<redacted>"
        };
        f.debug_struct("AnonymousToken")
            .field("token", &token)
            .finish()
    }
}

/// Percent-encode like JavaScript's `encodeURIComponent` for the characters
/// WBI values can contain (alphanumerics and `- _ . ~` stay literal).
pub(crate) fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0F) as usize] as char);
        }
    }
    out
}

/// Extract the WBI key stem from a URL such as
/// `https://i0.hdslb.com/bfs/wbi/<key>.png`.
pub(crate) fn extract_wbi_key(url: &str) -> Option<String> {
    let file = url.rsplit('/').next()?;
    let stem = file.split('.').next()?.trim();
    (!stem.is_empty()).then(|| stem.to_string())
}

/// Build the 32-character WBI mixin key from the image and sub keys.
pub(crate) fn mixin_key(img_key: &str, sub_key: &str) -> Option<String> {
    let full: Vec<char> = format!("{img_key}{sub_key}").chars().collect();
    let key: String = KEY_MAP
        .iter()
        .take(32)
        .filter_map(|index| full.get(*index).copied())
        .collect();
    (key.chars().count() == 32).then_some(key)
}

/// Build the signed WBI query string for `params` at timestamp `wts`.
///
/// Values are stripped of `!'()*`, parameters are sorted by key, `wts` is
/// appended, everything is percent-encoded, and `w_rid` is appended last.
pub(crate) fn wbi_signed_query(params: &[(&str, String)], mixin_key: &str, wts: u64) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(key, value)| {
            let filtered: String = value
                .chars()
                .filter(|character| !matches!(character, '!' | '\'' | '(' | ')' | '*'))
                .collect();
            ((*key).to_string(), filtered)
        })
        .collect();
    pairs.push(("wts".to_string(), wts.to_string()));
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let query = pairs
        .iter()
        .map(|(key, value)| format!("{}={}", percent_encode(key), percent_encode(value)))
        .collect::<Vec<_>>()
        .join("&");
    let signature = md5_hex(format!("{query}{mixin_key}").as_bytes());
    format!("{query}&w_rid={signature}")
}

/// Parse the anonymous `nav` response and derive the WBI mixin key. The API
/// reports `code: -101` ("not logged in") for anonymous callers but still
/// returns `data.wbi_img`; only the key URLs are required here.
pub(crate) fn mixin_key_from_nav(json: &str) -> Result<String, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|error| format!("invalid Bilibili nav JSON: {error}"))?;
    let image_url = value
        .pointer("/data/wbi_img/img_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "Bilibili nav response has no data.wbi_img.img_url".to_string())?;
    let sub_url = value
        .pointer("/data/wbi_img/sub_url")
        .and_then(Value::as_str)
        .ok_or_else(|| "Bilibili nav response has no data.wbi_img.sub_url".to_string())?;
    let image_key =
        extract_wbi_key(image_url).ok_or_else(|| "Bilibili nav img_url has no key".to_string())?;
    let sub_key =
        extract_wbi_key(sub_url).ok_or_else(|| "Bilibili nav sub_url has no key".to_string())?;
    mixin_key(&image_key, &sub_key)
        .ok_or_else(|| "Bilibili WBI keys are too short to build a mixin key".to_string())
}

/// Parse a `getDanmuInfo` response. Only the token is used this round. Error
/// messages include the API code and message but never a token.
pub(crate) fn parse_danmu_info(json: &str) -> Result<AnonymousToken, String> {
    let value: Value = serde_json::from_str(json)
        .map_err(|error| format!("invalid Bilibili getDanmuInfo JSON: {error}"))?;
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let message = value
            .get("message")
            .or_else(|| value.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(format!(
            "Bilibili getDanmuInfo returned code {code}: {message}"
        ));
    }
    let token = value
        .pointer("/data/token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "Bilibili getDanmuInfo response has no token".to_string())?;
    Ok(AnonymousToken {
        token: token.to_string(),
    })
}

/// Blocking anonymous token source with a per-session WBI key cache.
pub(crate) struct TokenSource {
    agent: ureq::Agent,
    nav_url: String,
    danmu_info_url: String,
    cached_mixin: Option<(String, Instant)>,
}

impl TokenSource {
    /// Create a source for the production Bilibili endpoints. No network I/O
    /// happens until [`Self::anonymous_danmu_token`] is called.
    pub(crate) fn new(timeouts: &Timeouts) -> Self {
        Self::with_urls(timeouts, NAV_URL, DANMU_INFO_URL)
    }

    fn with_urls(timeouts: &Timeouts, nav_url: &str, danmu_info_url: &str) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeouts.connect)
            .timeout(timeouts.handshake)
            .user_agent(USER_AGENT)
            .build();
        Self {
            agent,
            nav_url: nav_url.to_string(),
            danmu_info_url: danmu_info_url.to_string(),
            cached_mixin: None,
        }
    }

    /// Fetch a fresh anonymous token for `room_id`. The WBI mixin key is
    /// cached for two hours; the token itself is fetched for every connection
    /// attempt so an expired token cannot wedge reconnects.
    pub(crate) fn anonymous_danmu_token(&mut self, room_id: u64) -> Result<AnonymousToken, String> {
        let mixin = self.mixin_key()?;
        let wts = Utc::now().timestamp().max(0) as u64;
        let query = wbi_signed_query(
            &[
                ("id", room_id.to_string()),
                ("type", "0".to_string()),
                ("web_location", "444.8".to_string()),
            ],
            &mixin,
            wts,
        );
        let url = format!("{}?{query}", self.danmu_info_url);
        let body = self.get_text(&url)?;
        parse_danmu_info(&body)
    }

    fn mixin_key(&mut self) -> Result<String, String> {
        if let Some((key, fetched_at)) = &self.cached_mixin {
            if fetched_at.elapsed() < WBI_KEY_TTL {
                return Ok(key.clone());
            }
        }
        let url = self.nav_url.clone();
        let body = self.get_text(&url)?;
        let key = mixin_key_from_nav(&body)?;
        self.cached_mixin = Some((key.clone(), Instant::now()));
        Ok(key)
    }

    fn get_text(&self, url: &str) -> Result<String, String> {
        let response = self
            .agent
            .get(url)
            .set("Referer", REFERER)
            .set("Origin", "https://live.bilibili.com")
            .set("Accept", "application/json, text/plain, */*")
            .set("Accept-Language", "zh-CN,zh;q=0.9")
            .call()
            .map_err(|error| match error {
                ureq::Error::Status(code, _) => format!("Bilibili API returned HTTP {code}"),
                ureq::Error::Transport(transport) => {
                    format!("Bilibili API request failed: {transport}")
                }
            })?;
        let mut body = String::new();
        response
            .into_reader()
            .take(MAX_API_RESPONSE_BYTES + 1)
            .read_to_string(&mut body)
            .map_err(|error| format!("read Bilibili API response: {error}"))?;
        if body.len() as u64 > MAX_API_RESPONSE_BYTES {
            return Err(format!(
                "Bilibili API response exceeds {MAX_API_RESPONSE_BYTES} bytes"
            ));
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAV_FIXTURE: &str = r#"{
        "code": -101,
        "message": "账号未登录",
        "data": {
            "wbi_img": {
                "img_url": "https://i0.hdslb.com/bfs/wbi/0123456789abcdef0123456789abcdef.png",
                "sub_url": "https://i0.hdslb.com/bfs/wbi/fedcba9876543210fedcba9876543210.png"
            }
        }
    }"#;

    #[test]
    fn wbi_keys_are_extracted_from_urls() {
        assert_eq!(
            extract_wbi_key("https://i0.hdslb.com/bfs/wbi/abc123.png"),
            Some("abc123".to_string())
        );
        assert_eq!(
            extract_wbi_key("https://i0.hdslb.com/bfs/wbi/abc123.png?x=1"),
            Some("abc123".to_string())
        );
        assert_eq!(extract_wbi_key(""), None);
        assert_eq!(extract_wbi_key("https://i0.hdslb.com/bfs/wbi/.png"), None);
    }

    #[test]
    fn mixin_key_matches_an_independent_reference_value() {
        // Independently computed with .NET MD5/permutation for these keys.
        assert_eq!(
            mixin_key(
                "0123456789abcdef0123456789abcdef",
                "fedcba9876543210fedcba9876543210"
            )
            .as_deref(),
            Some("1022a87ffdaf532cb45ee953dce8c96d")
        );
        assert_eq!(mixin_key("short", "keys"), None);
    }

    #[test]
    fn signed_query_matches_an_independent_reference_value() {
        let query = wbi_signed_query(
            &[
                ("id", "22490788".to_string()),
                ("type", "0".to_string()),
                ("web_location", "444.8".to_string()),
            ],
            "1022a87ffdaf532cb45ee953dce8c96d",
            1_700_000_000,
        );
        assert_eq!(
            query,
            "id=22490788&type=0&web_location=444.8&wts=1700000000&w_rid=f426851852bd2847491be89c7912aa09"
        );
    }

    #[test]
    fn signing_sorts_filters_and_percent_encodes_values() {
        let query = wbi_signed_query(
            &[
                ("z", "last".to_string()),
                ("a", "x!'()* y/中文".to_string()),
            ],
            "mixin",
            123,
        );
        let expected_query = "a=x%20y%2F%E4%B8%AD%E6%96%87&wts=123&z=last";
        let expected_signature = md5_hex(format!("{expected_query}mixin").as_bytes());
        assert_eq!(query, format!("{expected_query}&w_rid={expected_signature}"));
        assert!(!query.contains('!'));
        assert!(!query.contains('\''));
        assert!(!query.contains('('));
        assert!(!query.contains(')'));
        assert!(!query.contains('*'));
    }

    #[test]
    fn percent_encoding_matches_javascript_rules_for_relevant_characters() {
        assert_eq!(percent_encode("AZaz09-_.~"), "AZaz09-_.~");
        assert_eq!(percent_encode("a b/c?d=e&f"), "a%20b%2Fc%3Fd%3De%26f");
        assert_eq!(percent_encode("中文"), "%E4%B8%AD%E6%96%87");
        assert_eq!(percent_encode("!"), "%21");
    }

    #[test]
    fn nav_fixture_yields_the_mixin_key_even_when_not_logged_in() {
        assert_eq!(
            mixin_key_from_nav(NAV_FIXTURE).unwrap(),
            "1022a87ffdaf532cb45ee953dce8c96d"
        );
    }

    #[test]
    fn nav_errors_do_not_include_a_token_or_panic() {
        let cases = [
            "not json",
            r#"{"code":-352,"message":"risk control","data":null}"#,
            r#"{"code":0,"data":{"wbi_img":{}}}"#,
            r#"{"code":0,"data":{"wbi_img":{"img_url":"short.png"}}}"#,
            r#"{"code":0,"data":{"wbi_img":{"img_url":"https://x/only.png","sub_url":"https://x/.png"}}}"#,
        ];
        for case in cases {
            let error = mixin_key_from_nav(case).unwrap_err();
            assert!(!error.is_empty());
        }
    }

    #[test]
    fn get_danmu_info_success_returns_the_token() {
        let body = r#"{"code":0,"message":"0","data":{"token":"fixture-token-value","host_list":[{"host":"a.example","wss_port":443}]}}"#;
        let token = parse_danmu_info(body).unwrap();
        assert_eq!(token.token, "fixture-token-value");
        let rendered = format!("{token:?}");
        assert!(!rendered.contains("fixture-token-value"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn get_danmu_info_errors_are_actionable_and_never_echo_the_token() {
        let cases = [
            ("not json", "invalid"),
            (r#"{"code":-352,"message":"risk control","data":null}"#, "-352"),
            (r#"{"code":-101,"message":"not logged in"}"#, "-101"),
            (r#"{"code":0,"data":{}}"#, "no token"),
            (r#"{"code":0,"data":{"token":""}}"#, "no token"),
            (r#"{"code":0,"data":{"token":123}}"#, "no token"),
        ];
        for (body, expected) in cases {
            let error = parse_danmu_info(body).unwrap_err();
            assert!(
                error.contains(expected),
                "expected {expected:?} in error {error:?}"
            );
            assert!(!error.contains("fixture-token-value"));
        }
    }

    // The HTTP layer is exercised by the live smoke test; these unit tests
    // cover each pure transformation it relies on (MD5, WBI mix/sign, URL
    // extraction, nav and getDanmuInfo JSON handling).
}
