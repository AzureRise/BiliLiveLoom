// BiliLiveLoom danmaku engine — independent implementation.
//
// Command and payload field names follow the Bilibili live protocol as used by
// biliup's danmaku crate (https://github.com/biliup/biliup, dual-licensed
// MIT OR Apache-2.0), BililiveRecorder's DanmakuModel.cs and the public
// blive-message-listener fixtures. No source code is copied verbatim. This file
// is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Normalized notifications for every Bilibili live message kind that can be
//! mapped to DanmakuFactory/BililiveRecorder-style XML, plus the room-status and
//! interaction events that are exposed for future session consumers but have no
//! XML row.
//!
//! The legacy [`crate::DanmakuMessage`] parser is kept unchanged for the
//! standalone recorder. This module is the additive, full-content parser that a
//! session-bound transport/actor can use:
//!
//! * [`parse_notification`] accepts raw notification JSON bytes and classifies
//!   the input as an event, a recognized duplicate/aggregate command, an
//!   unsupported command, or malformed input. A recognized command with a bad
//!   payload is `Malformed`; an unknown command is `Unsupported`.
//! * [`DanmakuEvent::business_id`], [`DanmakuEvent::fingerprint`] and
//!   [`DanmakuEvent::dedup_key`] expose stable deduplication inputs. They are
//!   bounded strings (business ids longer than a fixed limit are hashed), so
//!   dedup state never grows with attacker-controlled field sizes.
//! * Raw JSON is only captured when [`RawRetention`] enables it, and is bounded
//!   per notification. Oversized raw payloads are omitted (never truncated
//!   into invalid JSON) and reported through
//!   [`ParsedNotification::raw_omitted`].
//!
//! Only the five XML-recordable kinds have `xml_element() == Some(_)`: chat
//! (`d`), gift (`gift`), guard (`guard`), SuperChat (`sc`) and room changes
//! (`roomchange`). `INTERACT_WORD`, `PREPARING`/`LIVE`/`WARNING`/`CUT_OFF` and
//! `ROOM_REAL_TIME_MESSAGE_UPDATE` are parsed because they are useful session
//! signals, but they never produce XML rows.
//!
//! Timestamps: a server timestamp is accepted only when it is plausible (Unix
//! milliseconds in `1_000_000_000_000..10_000_000_000_000`, or seconds that
//! convert into that range). Server time is auxiliary only; the host receive
//! stamps in [`ReceiveStamp`] are what the future actor uses for placement.

use crate::md5::md5_hex;
use crate::message::{DanmakuMessage, command_base};
use serde_json::Value;

/// Default upper bound for one retained raw JSON string (notification or XML
/// row), in UTF-8 bytes.
pub const DEFAULT_RAW_MAX_BYTES: usize = 8 * 1024;
/// Longest command name kept for diagnostics. The real command names are far
/// shorter; this only bounds hostile input.
pub const MAX_COMMAND_CHARS: usize = 64;
/// Longest business id embedded in a dedup key before it is hashed.
const MAX_BUSINESS_ID_CHARS: usize = 64;
/// Lower bound (inclusive) of a plausible Unix millisecond timestamp.
const MIN_PLAUSIBLE_UNIX_MS: i64 = 1_000_000_000_000;
/// Upper bound (exclusive) of a plausible Unix millisecond timestamp.
const MAX_PLAUSIBLE_UNIX_MS: i64 = 10_000_000_000_000;

/// Host receive stamps for one decoded notification, stamped by the transport
/// when it reads the notification from the socket (not when the actor dequeues
/// it). `transport_epoch` and `transport_seq` are diagnostics/dedup inputs and
/// never determine XML placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiveStamp {
    /// Host monotonic milliseconds.
    pub recv_tick_ms: u64,
    /// Host wall-clock Unix milliseconds sampled with `recv_tick_ms`.
    pub recv_unix_ms: i64,
    /// Connection epoch; increments on every successful reconnect.
    pub transport_epoch: u32,
    /// Notification sequence within `transport_epoch`.
    pub transport_seq: u64,
}

impl ReceiveStamp {
    /// Stamp with host clocks; transport epoch and sequence start at zero.
    pub const fn new(recv_tick_ms: u64, recv_unix_ms: i64) -> Self {
        Self {
            recv_tick_ms,
            recv_unix_ms,
            transport_epoch: 0,
            transport_seq: 0,
        }
    }

    /// Attach transport epoch/sequence diagnostics.
    pub const fn with_transport(mut self, transport_epoch: u32, transport_seq: u64) -> Self {
        self.transport_epoch = transport_epoch;
        self.transport_seq = transport_seq;
        self
    }
}

/// Raw JSON retention policy for one parser call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawRetention {
    /// Capture raw JSON at all.
    pub enabled: bool,
    /// Maximum UTF-8 bytes of any one retained raw JSON string.
    pub max_bytes: usize,
}

impl RawRetention {
    /// Do not retain raw JSON (the default).
    pub const fn off() -> Self {
        Self {
            enabled: false,
            max_bytes: 0,
        }
    }

    /// Retain raw JSON up to `max_bytes` per string.
    pub const fn bounded(max_bytes: usize) -> Self {
        Self {
            enabled: true,
            max_bytes,
        }
    }
}

impl Default for RawRetention {
    fn default() -> Self {
        Self::off()
    }
}

/// Why a recognized command is intentionally not turned into a row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    /// `SUPER_CHAT_MESSAGE_JPN` / `_JP`: a translated copy of a
    /// `SUPER_CHAT_MESSAGE` that is already parsed. Keeping only the base
    /// command avoids duplicate rows.
    SuperChatJapan,
    /// `COMBO_SEND`: the combo aggregate for gifts that arrive as `SEND_GIFT`.
    GiftComboAggregate,
}

impl IgnoreReason {
    /// Short stable name for counters/logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SuperChatJapan => "super_chat_japan",
            Self::GiftComboAggregate => "gift_combo_aggregate",
        }
    }
}

impl std::fmt::Display for IgnoreReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `INTERACT_WORD` action derived from `data.msg_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractAction {
    /// Entered the room (`msg_type = 1`).
    Enter,
    /// Followed the streamer (`msg_type = 2`).
    Follow,
    /// Shared the room (`msg_type = 3`).
    Share,
    /// Special follow (`msg_type = 4`).
    SpecialFollow,
    /// Mutual follow (`msg_type = 5`).
    MutualFollow,
    /// Any other numeric `msg_type`, preserved for forward compatibility.
    Other(u64),
}

impl InteractAction {
    fn from_msg_type(msg_type: u64) -> Self {
        match msg_type {
            1 => Self::Enter,
            2 => Self::Follow,
            3 => Self::Share,
            4 => Self::SpecialFollow,
            5 => Self::MutualFollow,
            other => Self::Other(other),
        }
    }

    /// Short stable name for counters/logs.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Enter => "enter",
            Self::Follow => "follow",
            Self::Share => "share",
            Self::SpecialFollow => "special_follow",
            Self::MutualFollow => "mutual_follow",
            Self::Other(_) => "other",
        }
    }
}

/// Room lifecycle state carried by `PREPARING`, `LIVE`, `WARNING` and `CUT_OFF`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomStatus {
    /// `PREPARING`: the streamer is preparing; the room is not live yet.
    Preparing,
    /// `LIVE`: the room went live.
    Live,
    /// `WARNING`: the room received a platform warning.
    Warning,
    /// `CUT_OFF`: the stream was cut off.
    CutOff,
}

impl RoomStatus {
    /// Short stable name for counters/logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Live => "live",
            Self::Warning => "warning",
            Self::CutOff => "cut_off",
        }
    }
}

/// The normalized payload of one Bilibili live notification.
///
/// Field names mirror the protocol payload where practical. Numeric fields are
/// validated and clamped as documented on each variant: an adversarial value
/// can make an event malformed, but never produces a nonsense XML attribute or
/// a panic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DanmakuEventKind {
    /// `DANMU_MSG` text chat. `sent_at_ms` is the platform send time in Unix
    /// milliseconds when plausible.
    Chat {
        text: String,
        uid: u64,
        username: String,
        color: u32,
        mode: u8,
        font_size: u32,
        sent_at_ms: Option<i64>,
    },
    /// `SEND_GIFT`. `count` is clamped to `u32`; a missing/invalid `num`
    /// defaults to 1. `id` is the transaction id (`tid`), `batch_id` the combo
    /// batch id. `price`, `coin_type` and `total_coin` are present only when
    /// the payload supplied them.
    Gift {
        uid: u64,
        username: String,
        gift_name: String,
        count: u32,
        price: Option<u64>,
        coin_type: Option<String>,
        total_coin: Option<u64>,
        id: Option<String>,
        batch_id: Option<String>,
    },
    /// `GUARD_BUY`. `guard_level` is 1 (总督), 2 (提督) or 3 (舰长); a payload
    /// with any other level is malformed. `gift_name` falls back to the level
    /// name when the payload omits it.
    GuardBuy {
        uid: u64,
        username: String,
        guard_level: u8,
        count: u32,
        gift_name: String,
        price: Option<u64>,
        id: Option<String>,
    },
    /// `SUPER_CHAT_MESSAGE` (the `_JPN` translation is ignored, see
    /// [`IgnoreReason::SuperChatJapan`]). `price` is the API's price value;
    /// `duration_seconds` is the display duration (`data.time`).
    SuperChat {
        uid: u64,
        username: String,
        text: String,
        price: u64,
        duration_seconds: u32,
        id: Option<String>,
    },
    /// `ROOM_CHANGE`: new title/area/parent area. Empty strings stand in for
    /// fields the payload omitted.
    RoomChange {
        title: String,
        area: String,
        parent_area: String,
    },
    /// `INTERACT_WORD`: room entry/share/follow. No XML row exists for this.
    Interact {
        action: InteractAction,
        uid: u64,
        username: String,
    },
    /// Room lifecycle signal (`PREPARING`/`LIVE`/`WARNING`/`CUT_OFF`). No XML
    /// row exists for this.
    RoomStatus { status: RoomStatus },
    /// `ROOM_REAL_TIME_MESSAGE_UPDATE`: popularity/fans counters. No XML row
    /// exists for this.
    RoomStats {
        fans: Option<u64>,
        fans_club: Option<u64>,
        red_notice: Option<i64>,
    },
}

/// One normalized notification plus its host receive/transport stamps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanmakuEvent {
    /// The normalized payload.
    pub kind: DanmakuEventKind,
    /// Host monotonic receive tick (milliseconds), stamped by the transport.
    pub recv_tick_ms: u64,
    /// Host wall-clock receive time in Unix milliseconds.
    pub recv_unix_ms: i64,
    /// Validated platform send time in Unix milliseconds, when available.
    pub server_ts_ms: Option<i64>,
    /// Transport connection epoch.
    pub transport_epoch: u32,
    /// Notification sequence within the connection epoch.
    pub transport_seq: u64,
    /// Bounded raw JSON for XML rows: the compact `info` array for chat and
    /// the compact `data` object for the other kinds, as BililiveRecorder
    /// stores it. Captured only when raw retention was enabled at parse time.
    pub raw: Option<String>,
}

impl DanmakuEvent {
    /// Stable kind name used in counters and dedup keys.
    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            DanmakuEventKind::Chat { .. } => "chat",
            DanmakuEventKind::Gift { .. } => "gift",
            DanmakuEventKind::GuardBuy { .. } => "guard",
            DanmakuEventKind::SuperChat { .. } => "super_chat",
            DanmakuEventKind::RoomChange { .. } => "room_change",
            DanmakuEventKind::Interact { .. } => "interact",
            DanmakuEventKind::RoomStatus { .. } => "room_status",
            DanmakuEventKind::RoomStats { .. } => "room_stats",
        }
    }

    /// DanmakuFactory/BililiveRecorder-compatible XML element name, or `None`
    /// when this kind has no XML row.
    pub fn xml_element(&self) -> Option<&'static str> {
        match &self.kind {
            DanmakuEventKind::Chat { .. } => Some("d"),
            DanmakuEventKind::Gift { .. } => Some("gift"),
            DanmakuEventKind::GuardBuy { .. } => Some("guard"),
            DanmakuEventKind::SuperChat { .. } => Some("sc"),
            DanmakuEventKind::RoomChange { .. } => Some("roomchange"),
            _ => None,
        }
    }

    /// `true` for the five kinds that can be written to XML.
    pub fn is_xml_recordable(&self) -> bool {
        self.xml_element().is_some()
    }

    /// Sender uid for user-generated kinds; `0` for room-level events.
    pub fn uid(&self) -> u64 {
        match &self.kind {
            DanmakuEventKind::Chat { uid, .. }
            | DanmakuEventKind::Gift { uid, .. }
            | DanmakuEventKind::GuardBuy { uid, .. }
            | DanmakuEventKind::SuperChat { uid, .. }
            | DanmakuEventKind::Interact { uid, .. } => *uid,
            _ => 0,
        }
    }

    /// Sender display name for user-generated kinds; empty for room events.
    pub fn username(&self) -> &str {
        match &self.kind {
            DanmakuEventKind::Chat { username, .. }
            | DanmakuEventKind::Gift { username, .. }
            | DanmakuEventKind::GuardBuy { username, .. }
            | DanmakuEventKind::SuperChat { username, .. }
            | DanmakuEventKind::Interact { username, .. } => username,
            _ => "",
        }
    }

    /// Text content of a chat or SuperChat event.
    pub fn text(&self) -> Option<&str> {
        match &self.kind {
            DanmakuEventKind::Chat { text, .. } | DanmakuEventKind::SuperChat { text, .. } => {
                Some(text)
            }
            _ => None,
        }
    }

    /// Stable platform business id, when the protocol supplies one that is
    /// unique per business object:
    ///
    /// * gift: `tid` (transaction id; `batch_combo_id` is deliberately not
    ///   used because it identifies a combo, not one gift);
    /// * guard: `data.id`;
    /// * SuperChat: `data.id`.
    ///
    /// Chat, room changes and non-recordable kinds have none. The returned
    /// string is bounded; ids longer than [`MAX_BUSINESS_ID_CHARS`] are hashed.
    pub fn business_id(&self) -> Option<String> {
        let (prefix, id) = match &self.kind {
            DanmakuEventKind::Gift { id: Some(id), .. } if !id.is_empty() => ("gift:tid", id),
            DanmakuEventKind::GuardBuy { id: Some(id), .. } if !id.is_empty() => ("guard:id", id),
            DanmakuEventKind::SuperChat { id: Some(id), .. } if !id.is_empty() => ("sc:id", id),
            _ => return None,
        };
        Some(format!("{prefix}:{}", bounded_component(id)))
    }

    /// Deterministic, kind-aware content fingerprint (32 hex characters) for
    /// the reconnect replay guard.
    ///
    /// Chat follows the phase-0 definition `(uid, sent_at_ms, text, color,
    /// mode)`. Other kinds include their validated server timestamp and
    /// business fields, including the platform id when present. Every field is
    /// length-prefixed before hashing so distinct field splits cannot collide
    /// by construction.
    pub fn fingerprint(&self) -> String {
        let mut canonical = String::new();
        push_field(&mut canonical, self.kind_name());
        match &self.kind {
            DanmakuEventKind::Chat {
                text,
                uid,
                color,
                mode,
                sent_at_ms,
                ..
            } => {
                push_field(&mut canonical, &uid.to_string());
                push_opt_text(&mut canonical, sent_at_ms.map(|value| value.to_string()).as_deref());
                push_field(&mut canonical, text);
                push_field(&mut canonical, &color.to_string());
                push_field(&mut canonical, &mode.to_string());
            }
            DanmakuEventKind::Gift {
                uid,
                username,
                gift_name,
                count,
                price,
                coin_type,
                total_coin,
                id,
                batch_id,
            } => {
                push_field(&mut canonical, &uid.to_string());
                push_opt_number(&mut canonical, self.server_ts_ms);
                push_field(&mut canonical, username);
                push_field(&mut canonical, gift_name);
                push_field(&mut canonical, &count.to_string());
                push_opt_number(&mut canonical, *price);
                push_opt_text(&mut canonical, coin_type.as_deref());
                push_opt_number(&mut canonical, *total_coin);
                push_opt_text(&mut canonical, id.as_deref());
                push_opt_text(&mut canonical, batch_id.as_deref());
            }
            DanmakuEventKind::GuardBuy {
                uid,
                username,
                guard_level,
                count,
                gift_name,
                price,
                id,
            } => {
                push_field(&mut canonical, &uid.to_string());
                push_opt_number(&mut canonical, self.server_ts_ms);
                push_field(&mut canonical, username);
                push_field(&mut canonical, "guard_buy");
                push_field(&mut canonical, &guard_level.to_string());
                push_field(&mut canonical, &count.to_string());
                push_field(&mut canonical, gift_name);
                push_opt_number(&mut canonical, *price);
                push_opt_text(&mut canonical, id.as_deref());
            }
            DanmakuEventKind::SuperChat {
                uid,
                username,
                text,
                price,
                duration_seconds,
                id,
            } => {
                push_field(&mut canonical, &uid.to_string());
                push_opt_number(&mut canonical, self.server_ts_ms);
                push_field(&mut canonical, username);
                push_field(&mut canonical, "super_chat");
                push_field(&mut canonical, text);
                push_field(&mut canonical, &price.to_string());
                push_field(&mut canonical, &duration_seconds.to_string());
                push_opt_text(&mut canonical, id.as_deref());
            }
            DanmakuEventKind::RoomChange {
                title,
                area,
                parent_area,
            } => {
                push_field(&mut canonical, title);
                push_field(&mut canonical, area);
                push_field(&mut canonical, parent_area);
            }
            DanmakuEventKind::Interact {
                action,
                uid,
                username,
            } => {
                push_field(&mut canonical, action.as_str());
                if let InteractAction::Other(code) = action {
                    push_field(&mut canonical, &code.to_string());
                }
                push_field(&mut canonical, &uid.to_string());
                push_field(&mut canonical, username);
                push_opt_number(&mut canonical, self.server_ts_ms);
            }
            DanmakuEventKind::RoomStatus { status } => {
                push_field(&mut canonical, status.as_str());
            }
            DanmakuEventKind::RoomStats {
                fans,
                fans_club,
                red_notice,
            } => {
                push_opt_number(&mut canonical, *fans);
                push_opt_number(&mut canonical, *fans_club);
                push_opt_number(&mut canonical, *red_notice);
            }
        }
        md5_hex(canonical.as_bytes())
    }

    /// Primary deduplication key: the stable business id when one exists,
    /// otherwise `"<kind>:fp:<fingerprint>"`. Bounded and deterministic across
    /// reconnects. Within one connection epoch the actor should suppress only
    /// business-id matches; the fingerprint is for the cross-reconnect replay
    /// guard (phase-0 §3.5).
    pub fn dedup_key(&self) -> String {
        self.business_id()
            .unwrap_or_else(|| format!("{}:fp:{}", self.kind_name(), self.fingerprint()))
    }
}

/// How a received notification was classified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationOutcome {
    /// A recognized command with a valid payload.
    Event(DanmakuEvent),
    /// A recognized duplicate/aggregate command that must never produce a row.
    Ignored(IgnoreReason),
    /// A command this crate does not parse (for example protobuf
    /// `SEND_GIFT_V2`, or any future command). Count as unsupported, not as
    /// malformed.
    Unsupported,
    /// A recognized command whose required payload fields are missing or
    /// invalid, or input that is not a JSON object with a string `cmd`.
    Malformed {
        /// Short, static diagnostic; never contains payload text.
        reason: &'static str,
    },
}

/// Parser result for one notification body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedNotification {
    /// Base command (the part before `:`), bounded and lossy-truncated to
    /// [`MAX_COMMAND_CHARS`] for diagnostics. Empty when `cmd` was unusable.
    pub command: String,
    /// Classification and normalized payload.
    pub outcome: NotificationOutcome,
    /// Compact full notification JSON when raw retention was enabled and the
    /// whole document fit the limit.
    pub raw: Option<String>,
    /// `true` when raw retention was requested for some part of this
    /// notification but the serialized JSON exceeded the byte limit, so the
    /// corresponding raw string was omitted. Never set when raw was disabled.
    pub raw_omitted: bool,
}

impl ParsedNotification {
    /// The normalized event, when the notification parsed as an event.
    pub fn event(&self) -> Option<&DanmakuEvent> {
        match &self.outcome {
            NotificationOutcome::Event(event) => Some(event),
            _ => None,
        }
    }

    /// Consume the result and return the normalized event, if any.
    pub fn into_event(self) -> Option<DanmakuEvent> {
        match self.outcome {
            NotificationOutcome::Event(event) => Some(event),
            _ => None,
        }
    }
}

/// Parse raw notification JSON bytes (the body of an `OP_NOTIFICATION` packet).
///
/// Invalid UTF-8 and invalid JSON are reported as `Malformed`; this function
/// never panics on hostile input. It allocates proportionally to the decoded
/// JSON and, when enabled, to the bounded raw strings.
pub fn parse_notification(
    json: &[u8],
    stamp: &ReceiveStamp,
    retention: RawRetention,
) -> ParsedNotification {
    if std::str::from_utf8(json).is_err() {
        return malformed(String::new(), "notification is not valid UTF-8", None, false);
    }
    match serde_json::from_slice::<Value>(json) {
        Ok(value) => parse_notification_value(&value, stamp, retention),
        Err(_) => malformed(String::new(), "notification is not valid JSON", None, false),
    }
}

/// Parse an already decoded notification JSON value. See [`parse_notification`].
pub fn parse_notification_value(
    value: &Value,
    stamp: &ReceiveStamp,
    retention: RawRetention,
) -> ParsedNotification {
    // Capture the full (compact) raw JSON up front so unsupported and
    // malformed notifications can still be archived for diagnosis.
    let (raw, raw_full_omitted) = capture_raw(Some(value), retention);

    if !value.is_object() {
        return malformed_unusable(
            "notification is not a JSON object",
            raw,
            raw_full_omitted,
        );
    }
    let Some(command_raw) = value.get("cmd").and_then(Value::as_str) else {
        return malformed_unusable(
            "notification has no string cmd",
            raw,
            raw_full_omitted,
        );
    };
    let base = command_base(command_raw);
    let command = truncate_chars(base, MAX_COMMAND_CHARS);

    let parsed = match base {
        "DANMU_MSG" => parse_chat(value),
        "SEND_GIFT" => parse_gift(value),
        "GUARD_BUY" => parse_guard(value),
        "SUPER_CHAT_MESSAGE" => parse_super_chat(value),
        "ROOM_CHANGE" => parse_room_change(value),
        "INTERACT_WORD" => parse_interact(value),
        "PREPARING" => Ok((DanmakuEventKind::RoomStatus { status: RoomStatus::Preparing }, None)),
        "LIVE" => Ok((DanmakuEventKind::RoomStatus { status: RoomStatus::Live }, None)),
        "WARNING" => Ok((DanmakuEventKind::RoomStatus { status: RoomStatus::Warning }, None)),
        "CUT_OFF" => Ok((DanmakuEventKind::RoomStatus { status: RoomStatus::CutOff }, None)),
        "ROOM_REAL_TIME_MESSAGE_UPDATE" => parse_room_stats(value),
        "SUPER_CHAT_MESSAGE_JPN" | "SUPER_CHAT_MESSAGE_JP" => {
            return ParsedNotification {
                command,
                outcome: NotificationOutcome::Ignored(IgnoreReason::SuperChatJapan),
                raw,
                raw_omitted: raw_full_omitted,
            };
        }
        "COMBO_SEND" => {
            return ParsedNotification {
                command,
                outcome: NotificationOutcome::Ignored(IgnoreReason::GiftComboAggregate),
                raw,
                raw_omitted: raw_full_omitted,
            };
        }
        // `SEND_GIFT_V2` carries a protobuf `data.pb`; decoding it is an
        // explicit follow-up. Any other command is unsupported for now.
        _ => {
            return ParsedNotification {
                command,
                outcome: NotificationOutcome::Unsupported,
                raw,
                raw_omitted: raw_full_omitted,
            };
        }
    };

    match parsed {
        Ok((kind, server_ts_ms)) => {
            // XML raw follows BililiveRecorder: `info` for chat, `data` for
            // everything else. Non-row events keep their `data` for diagnosis.
            let section = if base == "DANMU_MSG" {
                value.get("info")
            } else {
                value.get("data")
            };
            let (section_raw, section_omitted) = capture_raw(section, retention);
            ParsedNotification {
                command,
                outcome: NotificationOutcome::Event(DanmakuEvent {
                    kind,
                    recv_tick_ms: stamp.recv_tick_ms,
                    recv_unix_ms: stamp.recv_unix_ms,
                    server_ts_ms,
                    transport_epoch: stamp.transport_epoch,
                    transport_seq: stamp.transport_seq,
                    raw: section_raw,
                }),
                raw,
                raw_omitted: raw_full_omitted || section_omitted,
            }
        }
        Err(reason) => ParsedNotification {
            command,
            outcome: NotificationOutcome::Malformed { reason },
            raw,
            raw_omitted: raw_full_omitted,
        },
    }
}

fn malformed(
    command: String,
    reason: &'static str,
    raw: Option<String>,
    raw_omitted: bool,
) -> ParsedNotification {
    ParsedNotification {
        command,
        outcome: NotificationOutcome::Malformed { reason },
        raw,
        raw_omitted,
    }
}

fn malformed_unusable(
    reason: &'static str,
    raw: Option<String>,
    raw_omitted: bool,
) -> ParsedNotification {
    malformed(String::new(), reason, raw, raw_omitted)
}

fn capture_raw(value: Option<&Value>, retention: RawRetention) -> (Option<String>, bool) {
    if !retention.enabled {
        return (None, false);
    }
    let Some(value) = value else {
        return (None, false);
    };
    let text = value.to_string();
    if text.len() <= retention.max_bytes {
        (Some(text), false)
    } else {
        (None, true)
    }
}

fn truncate_chars(input: &str, limit: usize) -> String {
    input.chars().take(limit).collect()
}

/// Bound a dedup component: normal ids are kept verbatim, very long ids are
/// hashed so a hostile payload cannot grow dedup state without bound.
fn bounded_component(input: &str) -> String {
    if input.chars().count() <= MAX_BUSINESS_ID_CHARS {
        input.to_owned()
    } else {
        format!("md5:{}", md5_hex(input.as_bytes()))
    }
}

fn push_field(out: &mut String, value: &str) {
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
    out.push('|');
}

fn push_opt_text(out: &mut String, value: Option<&str>) {
    match value {
        Some(value) => {
            out.push('1');
            push_field(out, value);
        }
        None => out.push('0'),
    }
}

fn push_opt_number<T: std::fmt::Display>(out: &mut String, value: Option<T>) {
    match value {
        Some(value) => {
            out.push('1');
            push_field(out, &value.to_string());
        }
        None => out.push('0'),
    }
}

fn seconds_to_ms(seconds: i64) -> Option<i64> {
    let ms = seconds.checked_mul(1000)?;
    (MIN_PLAUSIBLE_UNIX_MS..MAX_PLAUSIBLE_UNIX_MS)
        .contains(&ms)
        .then_some(ms)
}

fn parse_chat(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let message = DanmakuMessage::from_notification(value, 0)
        .ok_or("DANMU_MSG payload is missing text or has an invalid structure")?;
    let server_ts_ms = message.sent_at_ms;
    Ok((
        DanmakuEventKind::Chat {
            text: message.text,
            uid: message.uid,
            username: message.username,
            color: message.color,
            mode: message.mode,
            font_size: message.font_size,
            sent_at_ms: message.sent_at_ms,
        },
        server_ts_ms,
    ))
}

fn data_object<'a>(value: &'a Value, reason: &'static str) -> Result<&'a Value, &'static str> {
    value
        .get("data")
        .filter(|data| data.is_object())
        .ok_or(reason)
}

fn required_u64(data: &Value, key: &str, reason: &'static str) -> Result<u64, &'static str> {
    data.get(key).and_then(Value::as_u64).ok_or(reason)
}

fn required_str<'a>(
    data: &'a Value,
    key: &str,
    reason: &'static str,
) -> Result<&'a str, &'static str> {
    data.get(key).and_then(Value::as_str).ok_or(reason)
}

/// Gift/guard count: missing or non-numeric values default to 1; values that
/// do not fit in `u32` saturate.
fn count_or_one(value: Option<&Value>) -> u32 {
    value
        .and_then(Value::as_u64)
        .map(|count| u32::try_from(count).unwrap_or(u32::MAX))
        .unwrap_or(1)
}

fn optional_u64(data: &Value, key: &str) -> Option<u64> {
    data.get(key).and_then(Value::as_u64)
}

fn optional_non_empty_string(data: &Value, key: &str) -> Option<String> {
    data.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Platform business id fields are usually strings and occasionally numbers.
/// Empty/whitespace ids count as absent.
fn optional_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => {
            (!text.trim().is_empty()).then(|| text.clone())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn parse_gift(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let data = data_object(value, "SEND_GIFT has no data object")?;
    let uid = required_u64(data, "uid", "SEND_GIFT data.uid is missing or invalid")?;
    let username = required_str(data, "uname", "SEND_GIFT data.uname is missing or invalid")?;
    let gift_name = required_str(
        data,
        "giftName",
        "SEND_GIFT data.giftName is missing or invalid",
    )?;
    let server_ts_ms = data
        .get("timestamp")
        .and_then(Value::as_i64)
        .and_then(seconds_to_ms);
    Ok((
        DanmakuEventKind::Gift {
            uid,
            username: username.to_owned(),
            gift_name: gift_name.to_owned(),
            count: count_or_one(data.get("num")),
            price: optional_u64(data, "price"),
            coin_type: optional_non_empty_string(data, "coin_type"),
            total_coin: optional_u64(data, "total_coin"),
            id: optional_id(data.get("tid")),
            batch_id: optional_id(data.get("batch_combo_id")),
        },
        server_ts_ms,
    ))
}

fn guard_name(level: u8) -> &'static str {
    match level {
        1 => "总督",
        2 => "提督",
        _ => "舰长",
    }
}

fn parse_guard(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let data = data_object(value, "GUARD_BUY has no data object")?;
    let uid = required_u64(data, "uid", "GUARD_BUY data.uid is missing or invalid")?;
    let username = required_str(
        data,
        "username",
        "GUARD_BUY data.username is missing or invalid",
    )?;
    let guard_level = data
        .get("guard_level")
        .and_then(Value::as_u64)
        .filter(|level| (1..=3).contains(level))
        .ok_or("GUARD_BUY data.guard_level is missing or outside 1..=3")?
        as u8;
    let gift_name = data
        .get("gift_name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| guard_name(guard_level).to_owned());
    let server_ts_ms = data
        .get("start_time")
        .and_then(Value::as_i64)
        .and_then(seconds_to_ms);
    Ok((
        DanmakuEventKind::GuardBuy {
            uid,
            username: username.to_owned(),
            guard_level,
            count: count_or_one(data.get("num")),
            gift_name,
            price: optional_u64(data, "price"),
            id: optional_id(data.get("id")),
        },
        server_ts_ms,
    ))
}

fn parse_super_chat(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let data = data_object(value, "SUPER_CHAT_MESSAGE has no data object")?;
    let uid = required_u64(
        data,
        "uid",
        "SUPER_CHAT_MESSAGE data.uid is missing or invalid",
    )?;
    let username = data
        .pointer("/user_info/uname")
        .and_then(Value::as_str)
        .ok_or("SUPER_CHAT_MESSAGE data.user_info.uname is missing or invalid")?;
    let text = required_str(
        data,
        "message",
        "SUPER_CHAT_MESSAGE data.message is missing or invalid",
    )?;
    let duration_seconds = data
        .get("time")
        .and_then(Value::as_u64)
        .map(|seconds| u32::try_from(seconds).unwrap_or(u32::MAX))
        .unwrap_or(0);
    let server_ts_ms = data
        .get("start_time")
        .and_then(Value::as_i64)
        .and_then(seconds_to_ms)
        .or_else(|| {
            data.get("ts")
                .and_then(Value::as_i64)
                .and_then(seconds_to_ms)
        });
    Ok((
        DanmakuEventKind::SuperChat {
            uid,
            username: username.to_owned(),
            text: text.to_owned(),
            price: optional_u64(data, "price").unwrap_or(0),
            duration_seconds,
            id: optional_id(data.get("id")),
        },
        server_ts_ms,
    ))
}

fn parse_room_change(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let data = data_object(value, "ROOM_CHANGE has no data object")?;
    let field = |key: &str| -> String {
        data.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    Ok((
        DanmakuEventKind::RoomChange {
            title: field("title"),
            area: field("area_name"),
            parent_area: field("parent_area_name"),
        },
        None,
    ))
}

fn parse_interact(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let data = data_object(value, "INTERACT_WORD has no data object")?;
    let uid = required_u64(data, "uid", "INTERACT_WORD data.uid is missing or invalid")?;
    let username = required_str(
        data,
        "uname",
        "INTERACT_WORD data.uname is missing or invalid",
    )?;
    let msg_type = required_u64(
        data,
        "msg_type",
        "INTERACT_WORD data.msg_type is missing or invalid",
    )?;
    let server_ts_ms = data
        .get("timestamp")
        .and_then(Value::as_i64)
        .and_then(seconds_to_ms);
    Ok((
        DanmakuEventKind::Interact {
            action: InteractAction::from_msg_type(msg_type),
            uid,
            username: username.to_owned(),
        },
        server_ts_ms,
    ))
}

fn parse_room_stats(value: &Value) -> Result<(DanmakuEventKind, Option<i64>), &'static str> {
    let data = data_object(value, "ROOM_REAL_TIME_MESSAGE_UPDATE has no data object")?;
    Ok((
        DanmakuEventKind::RoomStats {
            fans: optional_u64(data, "fans"),
            fans_club: optional_u64(data, "fans_club"),
            red_notice: data.get("red_notice").and_then(Value::as_i64),
        },
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stamp() -> ReceiveStamp {
        ReceiveStamp::new(1_000, 1_700_000_000_500)
            .with_transport(2, 7)
    }

    fn parse(value: Value) -> ParsedNotification {
        parse_notification_value(&value, &stamp(), RawRetention::off())
    }

    fn event(value: Value) -> DanmakuEvent {
        parse(value).into_event().expect("notification should parse")
    }

    fn chat(text: &str, uid: u64, sent_at_ms: Option<i64>) -> DanmakuEvent {
        event(json!({
            "cmd": "DANMU_MSG:4:0:2:2:2:0",
            "info": [
                [0, 4, 18, 0x123456, sent_at_ms.unwrap_or(0), 0, 0, "ignored"],
                text,
                [uid, "alice", 1, 0, 0, 0, 0, ""]
            ]
        }))
    }

    fn gift(id: Option<&str>, server_seconds: i64) -> Value {
        let mut data = json!({
            "uid": 12345,
            "uname": "alice",
            "giftName": "辣条",
            "num": 2,
            "price": 100,
            "coin_type": "gold",
            "total_coin": 200,
            "batch_combo_id": "batch-9",
            "timestamp": server_seconds,
        });
        if let Some(id) = id {
            data["tid"] = json!(id);
        }
        json!({"cmd": "SEND_GIFT", "data": data})
    }

    #[test]
    fn parses_chat_and_preserves_host_stamps() {
        let message = chat("A & B", 12345, Some(1_700_000_000_123));
        assert_eq!(
            message.kind,
            DanmakuEventKind::Chat {
                text: "A & B".to_owned(),
                uid: 12345,
                username: "alice".to_owned(),
                color: 0x123456,
                mode: 4,
                font_size: 18,
                sent_at_ms: Some(1_700_000_000_123),
            }
        );
        assert_eq!(message.recv_tick_ms, 1_000);
        assert_eq!(message.recv_unix_ms, 1_700_000_000_500);
        assert_eq!(message.server_ts_ms, Some(1_700_000_000_123));
        assert_eq!(message.transport_epoch, 2);
        assert_eq!(message.transport_seq, 7);
        assert_eq!(message.xml_element(), Some("d"));
        assert!(message.is_xml_recordable());
    }

    #[test]
    fn parses_gift_with_all_reference_fields() {
        let message = event(gift(Some("1664108234130600001"), 1_664_108_234));
        assert_eq!(message.xml_element(), Some("gift"));
        assert_eq!(
            message.kind,
            DanmakuEventKind::Gift {
                uid: 12345,
                username: "alice".to_owned(),
                gift_name: "辣条".to_owned(),
                count: 2,
                price: Some(100),
                coin_type: Some("gold".to_owned()),
                total_coin: Some(200),
                id: Some("1664108234130600001".to_owned()),
                batch_id: Some("batch-9".to_owned()),
            }
        );
        assert_eq!(message.server_ts_ms, Some(1_664_108_234_000));
    }

    #[test]
    fn gift_defaults_and_clamping_are_deterministic() {
        let message = event(json!({
            "cmd": "SEND_GIFT",
            "data": {"uid": 1, "uname": "u", "giftName": "g", "num": 4_294_967_296u64}
        }));
        match message.kind {
            DanmakuEventKind::Gift {
                count,
                price,
                coin_type,
                total_coin,
                id,
                batch_id,
                ..
            } => {
                assert_eq!(count, u32::MAX);
                assert_eq!(price, None);
                assert_eq!(coin_type, None);
                assert_eq!(total_coin, None);
                assert_eq!(id, None);
                assert_eq!(batch_id, None);
            }
            other => panic!("unexpected kind {other:?}"),
        }
        // Missing num defaults to 1.
        let defaulted = event(json!({
            "cmd": "SEND_GIFT",
            "data": {"uid": 1, "uname": "u", "giftName": "g"}
        }));
        match defaulted.kind {
            DanmakuEventKind::Gift { count, .. } => assert_eq!(count, 1),
            other => panic!("unexpected kind {other:?}"),
        }
    }

    #[test]
    fn gift_requires_uid_uname_and_gift_name() {
        for data in [
            json!({"uname": "u", "giftName": "g"}),
            json!({"uid": 1, "giftName": "g"}),
            json!({"uid": 1, "uname": "u"}),
            json!({"uid": "1", "uname": "u", "giftName": "g"}),
        ] {
            let parsed = parse(json!({"cmd": "SEND_GIFT", "data": data}));
            assert!(matches!(
                parsed.outcome,
                NotificationOutcome::Malformed { .. }
            ));
        }
        for value in [
            json!({"cmd": "SEND_GIFT"}),
            json!({"cmd": "SEND_GIFT", "data": null}),
            json!({"cmd": "SEND_GIFT", "data": "nope"}),
        ] {
            assert!(matches!(
                parse(value).outcome,
                NotificationOutcome::Malformed { .. }
            ));
        }
    }

    #[test]
    fn parses_guard_buy_and_validates_the_level() {
        let message = event(json!({
            "cmd": "GUARD_BUY",
            "data": {
                "uid": 7,
                "username": "bob",
                "guard_level": 3,
                "num": 2,
                "price": 198000,
                "gift_name": "舰长",
                "start_time": 1_661_604_507
            }
        }));
        assert_eq!(message.xml_element(), Some("guard"));
        assert_eq!(
            message.kind,
            DanmakuEventKind::GuardBuy {
                uid: 7,
                username: "bob".to_owned(),
                guard_level: 3,
                count: 2,
                gift_name: "舰长".to_owned(),
                price: Some(198_000),
                id: None,
            }
        );
        assert_eq!(message.server_ts_ms, Some(1_661_604_507_000));

        // A missing gift_name is derived from the level.
        let derived = event(json!({
            "cmd": "GUARD_BUY",
            "data": {"uid": 7, "username": "bob", "guard_level": 1, "num": 1}
        }));
        match derived.kind {
            DanmakuEventKind::GuardBuy { gift_name, .. } => assert_eq!(gift_name, "总督"),
            other => panic!("unexpected kind {other:?}"),
        }

        for level in [json!(0), json!(4), json!(-1), json!("3"), Value::Null] {
            let parsed = parse(json!({
                "cmd": "GUARD_BUY",
                "data": {"uid": 7, "username": "bob", "guard_level": level}
            }));
            assert!(
                matches!(parsed.outcome, NotificationOutcome::Malformed { .. }),
                "level {level} must be rejected"
            );
        }
    }

    #[test]
    fn parses_super_chat_and_ignores_the_japanese_duplicate() {
        let message = event(json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": {
                "id": 4_898_587,
                "uid": 12345,
                "user_info": {"uname": "alice"},
                "message": "hello SC",
                "price": 30,
                "time": 60,
                "start_time": 1_661_528_623
            }
        }));
        assert_eq!(message.xml_element(), Some("sc"));
        assert_eq!(
            message.kind,
            DanmakuEventKind::SuperChat {
                uid: 12345,
                username: "alice".to_owned(),
                text: "hello SC".to_owned(),
                price: 30,
                duration_seconds: 60,
                id: Some("4898587".to_owned()),
            }
        );
        assert_eq!(message.server_ts_ms, Some(1_661_528_623_000));

        let dup = parse(json!({
            "cmd": "SUPER_CHAT_MESSAGE_JPN",
            "data": {"id": 1, "uid": 1, "user_info": {"uname": "u"}, "message": "x"}
        }));
        assert_eq!(
            dup.outcome,
            NotificationOutcome::Ignored(IgnoreReason::SuperChatJapan)
        );
        assert!(dup.event().is_none());
    }

    #[test]
    fn super_chat_defaults_and_malformed_payloads() {
        let message = event(json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": {"uid": 2, "user_info": {"uname": "u"}, "message": "text"}
        }));
        match message.kind {
            DanmakuEventKind::SuperChat {
                price,
                duration_seconds,
                id,
                ..
            } => {
                assert_eq!(price, 0);
                assert_eq!(duration_seconds, 0);
                assert_eq!(id, None);
            }
            other => panic!("unexpected kind {other:?}"),
        }

        for data in [
            json!({"user_info": {"uname": "u"}, "message": "m"}),
            json!({"uid": 1, "message": "m"}),
            json!({"uid": 1, "user_info": {"uname": "u"}}),
            json!({"uid": 1, "user_info": {"uname": 5}, "message": "m"}),
        ] {
            assert!(matches!(
                parse(json!({"cmd": "SUPER_CHAT_MESSAGE", "data": data})).outcome,
                NotificationOutcome::Malformed { .. }
            ));
        }
    }

    #[test]
    fn parses_room_change_and_room_status_signals() {
        let message = event(json!({
            "cmd": "ROOM_CHANGE",
            "data": {
                "title": "new title",
                "area_name": "虚拟主播",
                "parent_area_name": "娱乐"
            }
        }));
        assert_eq!(message.xml_element(), Some("roomchange"));
        assert_eq!(
            message.kind,
            DanmakuEventKind::RoomChange {
                title: "new title".to_owned(),
                area: "虚拟主播".to_owned(),
                parent_area: "娱乐".to_owned(),
            }
        );
        assert_eq!(message.server_ts_ms, None);
        assert_eq!(message.uid(), 0);
        assert_eq!(message.username(), "");

        let missing_fields = event(json!({"cmd": "ROOM_CHANGE", "data": {"title": "only title"}}));
        assert_eq!(
            missing_fields.kind,
            DanmakuEventKind::RoomChange {
                title: "only title".to_owned(),
                area: String::new(),
                parent_area: String::new(),
            }
        );

        for (command, status) in [
            ("PREPARING", RoomStatus::Preparing),
            ("LIVE", RoomStatus::Live),
            ("WARNING", RoomStatus::Warning),
            ("CUT_OFF", RoomStatus::CutOff),
        ] {
            let parsed = parse(json!({"cmd": command, "roomid": "1"}));
            let event = parsed.into_event().expect("room status event");
            assert_eq!(event.kind, DanmakuEventKind::RoomStatus { status });
            assert!(!event.is_xml_recordable());
        }
    }

    #[test]
    fn parses_room_stats_and_interact_word() {
        let stats = event(json!({
            "cmd": "ROOM_REAL_TIME_MESSAGE_UPDATE",
            "data": {"roomid": 1, "fans": 828046, "fans_club": 8744, "red_notice": -1}
        }));
        assert_eq!(
            stats.kind,
            DanmakuEventKind::RoomStats {
                fans: Some(828_046),
                fans_club: Some(8_744),
                red_notice: Some(-1),
            }
        );
        assert!(!stats.is_xml_recordable());

        for (msg_type, action) in [
            (1, InteractAction::Enter),
            (2, InteractAction::Follow),
            (3, InteractAction::Share),
            (4, InteractAction::SpecialFollow),
            (5, InteractAction::MutualFollow),
            (99, InteractAction::Other(99)),
        ] {
            let interact = event(json!({
                "cmd": "INTERACT_WORD",
                "data": {"uid": 9, "uname": "carol", "msg_type": msg_type, "timestamp": 1_661_528_427}
            }));
            assert_eq!(
                interact.kind,
                DanmakuEventKind::Interact {
                    action,
                    uid: 9,
                    username: "carol".to_owned(),
                }
            );
            assert_eq!(interact.server_ts_ms, Some(1_661_528_427_000));
            assert!(!interact.is_xml_recordable());
            assert_eq!(interact.xml_element(), None);
        }
    }

    #[test]
    fn unknown_commands_aggregates_and_broken_input_are_classified() {
        // Recognized aggregates/duplicates.
        assert_eq!(
            parse(json!({"cmd": "COMBO_SEND", "data": {}})).outcome,
            NotificationOutcome::Ignored(IgnoreReason::GiftComboAggregate)
        );
        // Known but intentionally not decoded here.
        assert_eq!(
            parse(json!({"cmd": "SEND_GIFT_V2", "data": {"pb": "AAAA"}})).outcome,
            NotificationOutcome::Unsupported
        );
        // Unknown commands (including DANMU_MSG_OTHER, which is a different
        // command from DANMU_MSG with a suffix).
        for command in ["SEND_GIFT_OTHER", "DANMU_MSG_OTHER", "GUARD_MSG", "GIFT", "future_cmd"] {
            assert_eq!(
                parse(json!({"cmd": command})).outcome,
                NotificationOutcome::Unsupported,
                "{command}"
            );
        }
        // Malformed envelopes.
        for value in [
            json!([1, 2]),
            json!("text"),
            json!({"info": []}),
            json!({"cmd": 5}),
            json!({"cmd": null}),
        ] {
            assert!(matches!(
                parse(value).outcome,
                NotificationOutcome::Malformed { .. }
            ));
        }
        assert!(matches!(
            parse_notification(b"not json", &stamp(), RawRetention::off()).outcome,
            NotificationOutcome::Malformed { .. }
        ));
        assert!(matches!(
            parse_notification(&[0xFF, 0xFE, 0xFD], &stamp(), RawRetention::off()).outcome,
            NotificationOutcome::Malformed { .. }
        ));
    }

    #[test]
    fn command_with_colon_suffix_is_split_before_matching() {
        let message = event(json!({
            "cmd": "DANMU_MSG:4:0:2:2:2:0",
            "info": [[0, 1, 25, 0, 1_700_000_000_000i64], "suffix", [1, "u"]]
        }));
        assert!(matches!(message.kind, DanmakuEventKind::Chat { .. }));
        let weird_command = format!("{}:suffix", "X".repeat(500));
        let parsed = parse(json!({"cmd": weird_command}));
        assert_eq!(parsed.outcome, NotificationOutcome::Unsupported);
        assert_eq!(parsed.command.chars().count(), MAX_COMMAND_CHARS);
    }

    #[test]
    fn server_seconds_are_validated_before_conversion() {
        for seconds in [1_000_000_000i64, 9_999_999_999i64] {
            let message = event(gift(None, seconds));
            assert_eq!(message.server_ts_ms, Some(seconds * 1000));
        }
        for seconds in [999_999_999i64, 10_000_000_000i64, 0, -1, i64::MAX] {
            let message = event(gift(None, seconds));
            assert_eq!(message.server_ts_ms, None);
        }
        // Chat keeps the same plausible millisecond bounds as DanmakuMessage.
        for sent in [999_999_999_999i64, 10_000_000_000_000i64] {
            let message = chat("x", 1, Some(sent));
            assert_eq!(message.server_ts_ms, None);
        }
    }

    #[test]
    fn raw_is_captured_only_when_enabled_and_is_bounded() {
        let value = gift(Some("tid-1"), 1_664_108_234);
        let enabled = parse_notification_value(
            &value,
            &stamp(),
            RawRetention::bounded(DEFAULT_RAW_MAX_BYTES),
        );
        let event = enabled.event().expect("event");
        let section = event.raw.as_deref().expect("section raw");
        assert!(section.starts_with('{'));
        assert!(section.contains("\"giftName\":\"辣条\""));
        // The row raw is the `data` object, matching BililiveRecorder; the full
        // notification JSON is available alongside it.
        let full = enabled.raw.as_deref().expect("full raw");
        assert!(full.contains("\"cmd\":\"SEND_GIFT\""));
        assert!(!enabled.raw_omitted);

        let off = parse_notification_value(&value, &stamp(), RawRetention::off());
        assert!(off.raw.is_none());
        assert!(off.event().unwrap().raw.is_none());
        assert!(!off.raw_omitted);

        // A limit below the payload size omits raw instead of truncating it
        // into invalid JSON; the typed event is unaffected.
        let tiny = parse_notification_value(&value, &stamp(), RawRetention::bounded(8));
        assert!(tiny.raw.is_none());
        assert!(tiny.event().unwrap().raw.is_none());
        assert!(tiny.raw_omitted);
        assert_eq!(tiny.event().unwrap().kind, event.kind);

        // Unsupported notifications can still carry bounded raw for diagnosis.
        let unsupported = parse_notification_value(
            &json!({"cmd": "FUTURE", "data": {"x": 1}}),
            &stamp(),
            RawRetention::bounded(DEFAULT_RAW_MAX_BYTES),
        );
        assert_eq!(unsupported.outcome, NotificationOutcome::Unsupported);
        assert!(unsupported.raw.is_some());
    }

    #[test]
    fn chat_raw_section_is_info_and_matches_bililive_recorder() {
        let value = json!({
            "cmd": "DANMU_MSG",
            "info": [[0, 1, 25, 0, 1_700_000_000_000i64], "raw test", [1, "u"]]
        });
        let parsed = parse_notification_value(
            &value,
            &stamp(),
            RawRetention::bounded(DEFAULT_RAW_MAX_BYTES),
        );
        let raw = parsed.event().unwrap().raw.as_deref().unwrap();
        assert!(raw.starts_with("[[0,1,25,0,1700000000000"));
        assert!(raw.contains("\"raw test\""));
    }

    #[test]
    fn dedup_keys_use_business_ids_when_available() {
        let first = event(gift(Some("same-tid"), 1_664_108_234));
        assert_eq!(first.business_id().as_deref(), Some("gift:tid:same-tid"));
        assert_eq!(first.dedup_key(), "gift:tid:same-tid");

        // Different payload contents with the same transaction id are the same
        // business object and must dedup to the same key.
        let second = event(json!({
            "cmd": "SEND_GIFT",
            "data": {"uid": 1, "uname": "other", "giftName": "other", "tid": "same-tid"}
        }));
        assert_eq!(first.dedup_key(), second.dedup_key());
        // ... while their fingerprints differ because the content differs.
        assert_ne!(first.fingerprint(), second.fingerprint());

        let sc = event(json!({
            "cmd": "SUPER_CHAT_MESSAGE",
            "data": {"id": 42, "uid": 1, "user_info": {"uname": "u"}, "message": "m"}
        }));
        assert_eq!(sc.business_id().as_deref(), Some("sc:id:42"));
        assert_eq!(sc.dedup_key(), "sc:id:42");

        // Guard has no id in the fixture shape: it falls back to a fingerprint.
        let guard = event(json!({
            "cmd": "GUARD_BUY",
            "data": {"uid": 7, "username": "bob", "guard_level": 3, "num": 1}
        }));
        assert_eq!(guard.business_id(), None);
        assert!(guard.dedup_key().starts_with("guard:fp:"));
        assert_eq!(guard.dedup_key().len(), "guard:fp:".len() + 32);
    }

    #[test]
    fn chat_fingerprints_follow_uid_sent_text_color_mode_and_ignore_username() {
        let base = chat("same text", 42, Some(1_700_000_000_000));
        let same = chat("same text", 42, Some(1_700_000_000_000));
        assert_eq!(base.fingerprint(), same.fingerprint());
        assert_eq!(base.dedup_key(), same.dedup_key());
        assert!(base.dedup_key().starts_with("chat:fp:"));

        assert_ne!(
            base.fingerprint(),
            chat("same text", 42, Some(1_700_000_000_001)).fingerprint()
        );
        assert_ne!(
            base.fingerprint(),
            chat("other text", 42, Some(1_700_000_000_000)).fingerprint()
        );
        assert_ne!(
            base.fingerprint(),
            chat("same text", 43, Some(1_700_000_000_000)).fingerprint()
        );
        // Username is display metadata, not part of the documented fingerprint.
        let mut renamed = json!({
            "cmd": "DANMU_MSG",
            "info": [[0, 4, 18, 0x123456, 1_700_000_000_000i64], "same text", [42, "other-name"]]
        });
        assert_eq!(event(renamed.clone()).fingerprint(), base.fingerprint());
        renamed["info"][2][1] = json!("renamed");
        assert_eq!(event(renamed).fingerprint(), base.fingerprint());
    }

    #[test]
    fn fingerprints_are_unambiguous_across_field_boundaries() {
        let split_a = event(json!({
            "cmd": "ROOM_CHANGE",
            "data": {"title": "a", "area_name": "bc", "parent_area_name": ""}
        }));
        let split_b = event(json!({
            "cmd": "ROOM_CHANGE",
            "data": {"title": "ab", "area_name": "c", "parent_area_name": ""}
        }));
        assert_ne!(split_a.fingerprint(), split_b.fingerprint());
    }

    #[test]
    fn oversized_business_ids_are_hashed_in_dedup_keys() {
        let long_id = "x".repeat(10_000);
        let message = event(gift(Some(&long_id), 1_664_108_234));
        let business = message.business_id().unwrap();
        assert!(business.starts_with("gift:tid:md5:"));
        assert_eq!(business.len(), "gift:tid:md5:".len() + 32);
        assert_eq!(message.dedup_key(), business);
        assert!(!message.dedup_key().contains("xxxx"));
    }

    #[test]
    fn empty_chat_text_is_still_an_event_and_non_text_commands_are_not_chat() {
        let empty = event(json!({"cmd": "DANMU_MSG", "info": [[0, 1, 25, 0], "", [1, "u"]]}));
        assert_eq!(empty.text(), Some(""));
        // GUARD_MSG is not implemented as a guard purchase; only GUARD_BUY is.
        assert_eq!(
            parse(json!({"cmd": "GUARD_MSG", "data": {}})).outcome,
            NotificationOutcome::Unsupported
        );
    }

    #[test]
    fn raw_retention_never_leaks_into_typed_fields() {
        let parsed = parse_notification(
            br#"{"cmd":"ROOM_CHANGE","data":{"title":"<&\"","area_name":"a","parent_area_name":"p"}}"#,
            &stamp(),
            RawRetention::bounded(8),
        );
        let event = parsed.event().unwrap();
        assert_eq!(event.raw, None);
        assert!(parsed.raw_omitted);
        assert_eq!(event.username(), "");
        match &event.kind {
            DanmakuEventKind::RoomChange { title, .. } => assert_eq!(title, "<&\""),
            other => panic!("unexpected kind {other:?}"),
        }
    }
}
