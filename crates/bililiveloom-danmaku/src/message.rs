// BiliLiveLoom danmaku engine — independent implementation.
//
// `DANMU_MSG` parsing follows biliup's danmaku crate
// (https://github.com/biliup/biliup, crates/danmaku/src/protocols/bilibili.rs),
// dual-licensed MIT OR Apache-2.0. This file is part of BiliLiveLoom and is
// licensed GPL-3.0-or-later.

//! Normalized live chat messages.

use serde_json::Value;

/// The command prefix of a Bilibili live notification (the part before `:`).
///
/// `DANMU_MSG` can arrive with suffixes such as `DANMU_MSG:4:0:2:2:2:0`; only
/// the base command identifies the message kind.
pub fn command_base(command: &str) -> &str {
    command.split(':').next().unwrap_or(command)
}

/// One normalized text chat message decoded from a `DANMU_MSG` notification.
///
/// This legacy parser is used by the standalone [`crate::Recorder`], which
/// still records only text chat. The additive full-content parser
/// ([`crate::parse_notification`] / [`crate::DanmakuEvent`]) normalizes gifts,
/// guards, SuperChats, room changes and supporting signals as well. Field
/// ranges are clamped to sane defaults so hostile input cannot produce
/// nonsense XML numeric fields:
///
/// * `mode` is `1..=9` (default `1`);
/// * `font_size` is `1..=1000` (default `25`);
/// * `color` is `0..=0xFFFFFF` (default white `0xFFFFFF`);
/// * `sent_at_ms` is accepted only in the millisecond epoch range
///   `1_000_000_000_000..10_000_000_000_000`, otherwise `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanmakuMessage {
    /// Chat text exactly as sent by the server (no XML escaping applied).
    pub text: String,
    /// Sender uid (`info[2][0]`), or `0` when absent.
    pub uid: u64,
    /// Sender display name (`info[2][1]`), or an empty string when absent.
    pub username: String,
    /// Text color as `0xRRGGBB`.
    pub color: u32,
    /// Display mode (`1..=9`); scrolling chat is typically `1`.
    pub mode: u8,
    /// Font size in pixels (`1..=1000`); the Bilibili default is `25`.
    pub font_size: u32,
    /// Server send time in Unix milliseconds when present and plausible.
    pub sent_at_ms: Option<i64>,
    /// Local receive time in Unix milliseconds, stamped by the caller/recorder.
    pub received_at_ms: i64,
}

impl DanmakuMessage {
    /// Parse a decoded notification JSON value into a normalized text chat
    /// message. Returns `None` for anything that is not a text `DANMU_MSG`
    /// (other commands, malformed structures, non-string chat text).
    pub fn from_notification(value: &Value, received_at_ms: i64) -> Option<Self> {
        let command = value.get("cmd")?.as_str()?;
        if command_base(command) != "DANMU_MSG" {
            return None;
        }
        let info = value.get("info")?.as_array()?;
        let text = info.get(1)?.as_str()?.to_owned();
        let meta = info.first().and_then(Value::as_array);
        let user = info.get(2).and_then(Value::as_array);

        let mode = meta
            .and_then(|meta| meta.get(1))
            .and_then(Value::as_u64)
            .filter(|mode| (1..=9).contains(mode))
            .unwrap_or(1) as u8;
        let font_size = meta
            .and_then(|meta| meta.get(2))
            .and_then(Value::as_u64)
            .filter(|size| (1..=1000).contains(size))
            .unwrap_or(25) as u32;
        let color = meta
            .and_then(|meta| meta.get(3))
            .and_then(Value::as_u64)
            .filter(|color| *color <= 0xFF_FFFF)
            .map(|color| color as u32)
            .unwrap_or(0xFF_FFFF);
        let sent_at_ms = meta
            .and_then(|meta| meta.get(4))
            .and_then(Value::as_i64)
            .filter(|sent| (1_000_000_000_000..10_000_000_000_000).contains(sent));
        let uid = user
            .and_then(|user| user.first())
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let username = user
            .and_then(|user| user.get(1))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        Some(Self {
            text,
            uid,
            username,
            color,
            mode,
            font_size,
            sent_at_ms,
            received_at_ms,
        })
    }

    /// Parse raw notification JSON text into a normalized text chat message.
    /// Invalid JSON and non-`DANMU_MSG` notifications return `None`.
    pub fn from_json_str(json: &str, received_at_ms: i64) -> Option<Self> {
        let value: Value = serde_json::from_str(json).ok()?;
        Self::from_notification(&value, received_at_ms)
    }

    /// Parse raw notification JSON bytes into a normalized text chat message.
    /// This is what the recorder uses for every decoded `NOTIFICATION` packet.
    pub fn from_json_slice(json: &[u8], received_at_ms: i64) -> Option<Self> {
        let value: Value = serde_json::from_slice(json).ok()?;
        Self::from_notification(&value, received_at_ms)
    }

    /// Timestamp written to `p[4]`: the server send time when plausible,
    /// otherwise the local receive time.
    pub fn xml_timestamp_ms(&self) -> i64 {
        self.sent_at_ms.unwrap_or(self.received_at_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn full_message() -> Value {
        json!({
            "cmd": "DANMU_MSG:4:0:2:2:2:0",
            "info": [
                [0, 4, 18, 0x123456, 1_700_000_000_123i64, 0, 0, "ignored"],
                "A & B <second> \"line\"",
                [12345, "测试用户", 1, 0, 0, 0, 0, ""],
                [10, 20],
                ["ignored", "ignored"]
            ]
        })
    }

    #[test]
    fn parses_text_danmu_msg_with_cmd_suffix() {
        let message = DanmakuMessage::from_notification(&full_message(), 1_700_000_000_999).unwrap();
        assert_eq!(message.text, "A & B <second> \"line\"");
        assert_eq!(message.uid, 12345);
        assert_eq!(message.username, "测试用户");
        assert_eq!(message.color, 0x123456);
        assert_eq!(message.mode, 4);
        assert_eq!(message.font_size, 18);
        assert_eq!(message.sent_at_ms, Some(1_700_000_000_123));
        assert_eq!(message.received_at_ms, 1_700_000_000_999);
        assert_eq!(message.xml_timestamp_ms(), 1_700_000_000_123);
    }

    #[test]
    fn missing_or_out_of_range_fields_fall_back_to_defaults() {
        let cases = [
            json!({"cmd": "DANMU_MSG", "info": [[], "hello", []]}),
            json!({"cmd": "DANMU_MSG", "info": [[0, 0, 0, 0x1FF_FFFF, 123], "hello", []]}),
            json!({"cmd": "DANMU_MSG", "info": [[0, 10, 1001, -1, 1_700_000_000], "hello", [42]]}),
            json!({"cmd": "DANMU_MSG", "info": [[0, "4", "18", "color", 0], "hello", ["uid", "name"]]}),
        ];
        for value in cases {
            let message = DanmakuMessage::from_notification(&value, 1_700_000_000_777).unwrap();
            assert_eq!(message.text, "hello");
            assert_eq!(message.mode, 1);
            assert_eq!(message.font_size, 25);
            assert_eq!(message.color, 0xFF_FFFF);
            assert_eq!(message.sent_at_ms, None);
            assert_eq!(message.xml_timestamp_ms(), 1_700_000_000_777);
        }
        let first = DanmakuMessage::from_notification(
            &json!({"cmd": "DANMU_MSG", "info": [[], "hello", []]}),
            1,
        )
        .unwrap();
        assert_eq!(first.uid, 0);
        assert_eq!(first.username, "");
        let second = DanmakuMessage::from_notification(
            &json!({"cmd": "DANMU_MSG", "info": [[0, 10, 1001, 0x1FF_FFFF, 1_700_000_000], "hello", [42]]}),
            1,
        )
        .unwrap();
        // A malformed color is replaced instead of truncated, and a timestamp
        // in seconds is rejected rather than misinterpreted as milliseconds.
        assert_eq!(second.color, 0xFF_FFFF);
        assert_eq!(second.sent_at_ms, None);
        assert_eq!(second.uid, 42);
    }

    #[test]
    fn accepts_the_plausible_timestamp_boundaries() {
        for sent in [1_000_000_000_000i64, 9_999_999_999_999] {
            let value = json!({"cmd": "DANMU_MSG", "info": [[0, 1, 25, 0, sent], "x", [1, "u"]]});
            let message = DanmakuMessage::from_notification(&value, 5).unwrap();
            assert_eq!(message.sent_at_ms, Some(sent));
        }
        for sent in [999_999_999_999i64, 10_000_000_000_000, -1] {
            let value = json!({"cmd": "DANMU_MSG", "info": [[0, 1, 25, 0, sent], "x", [1, "u"]]});
            let message = DanmakuMessage::from_notification(&value, 5).unwrap();
            assert_eq!(message.sent_at_ms, None);
        }
    }

    #[test]
    fn non_chat_or_malformed_notifications_are_rejected() {
        let rejected = [
            json!({"cmd": "SEND_GIFT", "data": {"uname": "u", "giftName": "g"}}),
            json!({"cmd": "DANMU_MSG_OTHER", "info": [[], "text", [1, "u"]]}),
            json!({"cmd": "DANMU_MSG"}),
            json!({"cmd": "DANMU_MSG", "info": "not an array"}),
            json!({"cmd": "DANMU_MSG", "info": [[], 123, [1, "u"]]}),
            json!({"cmd": 5, "info": [[], "text", [1, "u"]]}),
            json!({"info": [[], "text", [1, "u"]]}),
            json!({"cmd": "DANMU_MSG", "info": null}),
            json!([1, 2, 3]),
        ];
        for value in rejected {
            assert!(
                DanmakuMessage::from_notification(&value, 0).is_none(),
                "unexpectedly parsed {value}"
            );
        }
        assert!(DanmakuMessage::from_json_str("not json", 0).is_none());
        assert!(DanmakuMessage::from_json_str("[]", 0).is_none());
        assert!(DanmakuMessage::from_json_slice(b"{\"cmd\":\"DANMU_MSG\"}", 0).is_none());

        // A text DANMU_MSG without user metadata is still recordable: uid
        // defaults to 0 and the user name to an empty string.
        let bare = DanmakuMessage::from_notification(
            &json!({"cmd": "DANMU_MSG", "info": [[], "text"]}),
            9,
        )
        .unwrap();
        assert_eq!(bare.text, "text");
        assert_eq!(bare.uid, 0);
        assert_eq!(bare.username, "");
    }

    #[test]
    fn json_entry_points_agree_and_preserve_unicode() {
        let value = json!({
            "cmd": "DANMU_MSG",
            "info": [[0, 1, 25, 0xFF_FFFF, 1_700_000_000_000i64], "你好 😀 [dog]\nsecond\tline", [7, "名"]]
        });
        let text = value.to_string();
        let parsed = DanmakuMessage::from_notification(&value, 42).unwrap();
        assert_eq!(DanmakuMessage::from_json_str(&text, 42).unwrap(), parsed);
        assert_eq!(
            DanmakuMessage::from_json_slice(text.as_bytes(), 42).unwrap(),
            parsed
        );
        assert_eq!(parsed.text, "你好 😀 [dog]\nsecond\tline");
        assert_eq!(parsed.username, "名");
        assert_eq!(command_base("DANMU_MSG:4:0"), "DANMU_MSG");
        assert_eq!(command_base("SEND_GIFT"), "SEND_GIFT");
    }

    #[test]
    fn empty_text_is_still_a_text_message() {
        let value = json!({"cmd": "DANMU_MSG", "info": [[0, 1, 25, 0], "", [1, "u"]]});
        let message = DanmakuMessage::from_notification(&value, 1).unwrap();
        assert_eq!(message.text, "");
    }
}
