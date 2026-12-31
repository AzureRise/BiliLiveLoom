//! Per-room recording configuration with field-level inheritance.
//!
//! Resolution order (lowest to highest precedence):
//! 1. `global`   - the existing flat [`Settings`] fields,
//! 2. `platform` - Bilibili-specific defaults already present in `Settings`
//!                 (`bili_monitor_interval_secs`, `bili_recorder_max_concurrent`,
//!                 `bili_recorder_wait_ms`); the thresholds mirror
//!                 `resolve_recorder_timing`: monitor >= 5, max concurrent >= 1,
//!                 wait >= 1, otherwise the global value applies,
//! 3. `room`     - [`RoomOverrides`]. Here only `None` means inherit: an
//!                 explicit `Some(false)` or `Some(0)` is a real override.
//!
//! Every resolved value carries the layer it came from so the UI can show
//! "inherited from ..." without re-implementing the merge. Resolution validates
//! the effective configuration against the ranges already enforced for the
//! corresponding `Settings` fields and never returns a configuration with
//! validation errors.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::model::{DanmakuCaptureOptions, Room};
use crate::models::{
    RecorderEngine, RecorderOutputFormat, RecorderSegmentMode, RecorderStreamCodec,
    RecorderStreamFormat, Settings,
};

/// Which configuration layer supplied a resolved value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConfigSource {
    Global,
    Platform,
    Room,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Platform => "platform",
            Self::Room => "room",
        }
    }

}

impl std::fmt::Display for ConfigSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A resolved configuration value together with its winning layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved<T> {
    pub value: T,
    pub source: ConfigSource,
}

impl<T> Resolved<T> {
    pub fn new(value: T, source: ConfigSource) -> Self {
        Self { value, source }
    }
}

/// One invalid effective configuration field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub field: &'static str,
    pub message: String,
}

impl ConfigError {
    fn new(field: &'static str, message: impl Into<String>) -> Self {
        Self {
            field,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Per-room recording account selection.
///
/// This is the tri-state room layer for the credential bridge:
///
/// * a missing field (or explicit `null`) on [`RoomOverrides`] is `None`,
///   which inherits the global `Settings.recording_account_id`;
/// * [`Anonymous`](Self::Anonymous) is an explicit anonymous choice for this
///   room and overrides a global account;
/// * [`Account`](Self::Account) is an explicit application-side
///   `Account.id` and overrides the global selector.
///
/// The JSON representation is externally tagged and snake_case:
/// `"anonymous"` for the explicit anonymous choice and
/// `{"account":"<app account id>"}` for an explicit account. It never stores a
/// cookie, an alias or the upload/biliup active account. A room that points at
/// an unknown or unusable account degrades to anonymous capture at session
/// start (`credential_unavailable`); it never falls back to the global account
/// or any other account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingAccountSelection {
    Anonymous,
    Account(String),
}

/// Maximum app account id length for the global selector and room overrides.
pub const MAX_RECORDING_ACCOUNT_ID_CHARS: usize = 128;

/// Validate an explicit recording account id (global selector or room layer).
///
/// The id is trimmed before use; the raw value must not contain control
/// characters and the trimmed value must be non-empty and at most
/// [`MAX_RECORDING_ACCOUNT_ID_CHARS`] characters. The same rule is shared by
/// `EffectiveConfig::resolve` (so `set_room_overrides` rejects bad values) and
/// the session-start lease (so an invalid stored value is never usable).
pub fn recording_account_id_is_valid(account_id: &str) -> bool {
    let trimmed = account_id.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= MAX_RECORDING_ACCOUNT_ID_CHARS
        && !account_id.chars().any(char::is_control)
}

/// Per-room overrides for FFmpeg-relevant recording settings.
///
/// Every field is optional and defaults to `None` ("inherit"). The fields map
/// to the existing `Settings` fields named in their docs. A room may override
/// the engine; the global `recorder_engine` is the default for rooms that do
/// not override it. The output root (`records_dir`) and file name template
/// (`recorder_name_rule`) are always global: rooms do not override them, and
/// legacy JSON keys for those two fields are ignored on load.
///
/// Unknown fields are rejected instead of silently inheriting: a typo must not
/// turn an intended override into "use the global value". Serialization skips
/// unset fields, so `{}` is a valid, fully-inheriting override object and
/// explicit `null` is treated as inherit as well.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RoomOverrides {
    /// Preferred recording engine for this room. Maps to
    /// `Settings::recorder_engine`. When the engine cannot satisfy the
    /// effective format/audio requirements, the supervisor may fall back to
    /// FFmpeg (recorded on the attempt as the actual engine).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<RecorderEngine>,
    /// Preferred source quality qn. Maps to `Settings::recorder_quality`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<u32>,
    /// Stream protocol/format preference. Maps to `Settings::recorder_stream_format`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_format: Option<RecorderStreamFormat>,
    /// Stream codec preference. Maps to `Settings::recorder_stream_codec`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_codec: Option<RecorderStreamCodec>,
    /// Target output container. Maps to `Settings::recorder_output_format`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_format: Option<RecorderOutputFormat>,
    /// Segment rotation mode. Maps to `Settings::recorder_segment_mode`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_mode: Option<RecorderSegmentMode>,
    /// Segment duration threshold in minutes. Maps to `Settings::recorder_segment_minutes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_minutes: Option<u32>,
    /// Segment size threshold in MiB. Maps to `Settings::recorder_segment_size_mb`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub segment_size_mb: Option<u64>,
    /// Save the room cover next to the recording. Maps to `Settings::recorder_save_cover`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub save_cover: Option<bool>,
    /// Stream-resolution retries. Maps to `Settings::recorder_quality_retry`.
    /// `Some(0)` is an explicit "no retries".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality_retry: Option<u32>,
    /// Restart immediately after the engine exits. Maps to
    /// `Settings::recorder_record_retry_immediately`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_retry_immediately: Option<bool>,
    /// Audio-only recording. Maps to `Settings::recorder_only_audio`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub only_audio: Option<bool>,
    /// Capture ordinary chat. Inherits the global chat setting when unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_chat: Option<bool>,
    /// Capture gift messages. `None` inherits `Settings::recorder_danmaku_gift`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_gift: Option<bool>,
    /// Capture super-chat messages. `None` inherits
    /// `Settings::recorder_danmaku_superchat`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_superchat: Option<bool>,
    /// Capture guard (舰长) messages. `None` inherits
    /// `Settings::recorder_danmaku_guard`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_guard: Option<bool>,
    /// Capture room-change messages. `None` inherits
    /// `Settings::recorder_danmaku_room_change`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_room_change: Option<bool>,
    /// Use server timestamps for captured rows. `None` inherits
    /// `Settings::recorder_danmaku_server_timestamp`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_server_timestamp: Option<bool>,
    /// Retain raw danmaku content. `None` inherits
    /// `Settings::recorder_danmaku_raw`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku_raw: Option<bool>,
    /// Recording account for this room. `None` inherits the global
    /// `Settings.recording_account_id`; `Some(Anonymous)` is an explicit
    /// anonymous choice; `Some(Account(id))` is an explicit application
    /// `Account.id`. Resolved once at LiveSession start into the attempt
    /// snapshot and frozen for that session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recording_account: Option<RecordingAccountSelection>,
    /// Custom CDN host for the resolved stream. Maps to
    /// `Settings::recorder_custom_host`; an explicit empty string disables a
    /// global host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_host: Option<String>,
    /// Title keywords that suppress auto-recording. Maps to
    /// `Settings::recorder_title_keywords`; an explicit empty string disables
    /// a global filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_keywords: Option<String>,
    /// Monitoring window start (`HH:MM`). Maps to
    /// `Settings::recorder_handle_time_start`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle_time_start: Option<String>,
    /// Monitoring window end (`HH:MM`). Maps to
    /// `Settings::recorder_handle_time_end`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle_time_end: Option<String>,
    /// Live-status poll interval for this room. Maps to
    /// `Settings::monitor_interval_secs` (platform default:
    /// `bili_monitor_interval_secs`). Valid range is 5–3600 seconds, matching
    /// the current settings validation; `Some(0)` is an override (not
    /// "inherit") and is therefore rejected rather than silently falling back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_interval_secs: Option<u64>,
}

impl<'de> Deserialize<'de> for RoomOverrides {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Legacy JSON may still carry `records_dir` / `name_rule` from the
        // time those were room overrides. They are no longer honored (rooms
        // always use the global values), but old stores must keep loading.
        let mut value = serde_json::Value::deserialize(deserializer)?;
        if let Some(object) = value.as_object_mut() {
            object.remove("records_dir");
            object.remove("name_rule");
        }
        #[derive(Deserialize)]
        #[serde(default, deny_unknown_fields)]
        struct Strict {
            engine: Option<RecorderEngine>,
            quality: Option<u32>,
            stream_format: Option<RecorderStreamFormat>,
            stream_codec: Option<RecorderStreamCodec>,
            output_format: Option<RecorderOutputFormat>,
            segment_mode: Option<RecorderSegmentMode>,
            segment_minutes: Option<u32>,
            segment_size_mb: Option<u64>,
            save_cover: Option<bool>,
            quality_retry: Option<u32>,
            record_retry_immediately: Option<bool>,
            only_audio: Option<bool>,
            danmaku_chat: Option<bool>,
            danmaku_gift: Option<bool>,
            danmaku_superchat: Option<bool>,
            danmaku_guard: Option<bool>,
            danmaku_room_change: Option<bool>,
            danmaku_server_timestamp: Option<bool>,
            danmaku_raw: Option<bool>,
            recording_account: Option<RecordingAccountSelection>,
            custom_host: Option<String>,
            title_keywords: Option<String>,
            handle_time_start: Option<String>,
            handle_time_end: Option<String>,
            monitor_interval_secs: Option<u64>,
        }
        impl Default for Strict {
            fn default() -> Self {
                Self {
                    engine: None,
                    quality: None,
                    stream_format: None,
                    stream_codec: None,
                    output_format: None,
                    segment_mode: None,
                    segment_minutes: None,
                    segment_size_mb: None,
                    save_cover: None,
                    quality_retry: None,
                    record_retry_immediately: None,
                    only_audio: None,
                    danmaku_chat: None,
                    danmaku_gift: None,
                    danmaku_superchat: None,
                    danmaku_guard: None,
                    danmaku_room_change: None,
                    danmaku_server_timestamp: None,
                    danmaku_raw: None,
                    recording_account: None,
                    custom_host: None,
                    title_keywords: None,
                    handle_time_start: None,
                    handle_time_end: None,
                    monitor_interval_secs: None,
                }
            }
        }
        let strict =
            Strict::deserialize(value).map_err(|err| serde::de::Error::custom(err.to_string()))?;
        Ok(Self {
            engine: strict.engine,
            quality: strict.quality,
            stream_format: strict.stream_format,
            stream_codec: strict.stream_codec,
            output_format: strict.output_format,
            segment_mode: strict.segment_mode,
            segment_minutes: strict.segment_minutes,
            segment_size_mb: strict.segment_size_mb,
            save_cover: strict.save_cover,
            quality_retry: strict.quality_retry,
            record_retry_immediately: strict.record_retry_immediately,
            only_audio: strict.only_audio,
            danmaku_chat: strict.danmaku_chat,
            danmaku_gift: strict.danmaku_gift,
            danmaku_superchat: strict.danmaku_superchat,
            danmaku_guard: strict.danmaku_guard,
            danmaku_room_change: strict.danmaku_room_change,
            danmaku_server_timestamp: strict.danmaku_server_timestamp,
            danmaku_raw: strict.danmaku_raw,
            recording_account: strict.recording_account,
            custom_host: strict.custom_host,
            title_keywords: strict.title_keywords,
            handle_time_start: strict.handle_time_start,
            handle_time_end: strict.handle_time_end,
            monitor_interval_secs: strict.monitor_interval_secs,
        })
    }
}

impl RoomOverrides {
    /// Field-wise merge used by batch configuration: every field set in
    /// `patch` replaces the same field here; fields left unset in `patch` keep
    /// the room's existing override (or stay inherited). Existing overrides are
    /// never cleared by a batch apply.
    pub fn overlay(&mut self, patch: &RoomOverrides) -> Result<(), String> {
        let target = serde_json::to_value(&*self)
            .map_err(|_| "无法编码房间覆盖配置。".to_owned())?;
        let source = serde_json::to_value(patch)
            .map_err(|_| "无法编码批量配置。".to_owned())?;
        let (Some(target), Some(source)) = (target.as_object(), source.as_object()) else {
            return Err("房间覆盖配置格式无效。".into());
        };
        let mut merged = target.clone();
        for (key, value) in source {
            if !value.is_null() {
                merged.insert(key.clone(), value.clone());
            }
        }
        *self = serde_json::from_value(serde_json::Value::Object(merged))
            .map_err(|err| format!("批量配置字段无效：{err}"))?;
        Ok(())
    }
}

/// Fully resolved FFmpeg-relevant recording configuration for one room.
///
/// `max_concurrent` and `wait_ms` pace room checks only. They have no
/// room layer and therefore only ever report `Global` or `Platform`.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveConfig {
    pub engine: Resolved<RecorderEngine>,
    pub records_dir: Resolved<String>,
    pub quality: Resolved<u32>,
    pub stream_format: Resolved<RecorderStreamFormat>,
    pub stream_codec: Resolved<RecorderStreamCodec>,
    pub output_format: Resolved<RecorderOutputFormat>,
    pub segment_mode: Resolved<RecorderSegmentMode>,
    pub segment_minutes: Resolved<u32>,
    pub segment_size_mb: Resolved<u64>,
    pub name_rule: Resolved<String>,
    pub save_cover: Resolved<bool>,
    pub quality_retry: Resolved<u32>,
    pub record_retry_immediately: Resolved<bool>,
    pub only_audio: Resolved<bool>,
    pub danmaku_chat: Resolved<bool>,
    pub danmaku_gift: Resolved<bool>,
    pub danmaku_superchat: Resolved<bool>,
    pub danmaku_guard: Resolved<bool>,
    pub danmaku_room_change: Resolved<bool>,
    pub danmaku_server_timestamp: Resolved<bool>,
    pub danmaku_raw: Resolved<bool>,
    /// Resolved recording account id: empty means anonymous; otherwise an
    /// application `Account.id` (never an alias, cookie or upload account).
    /// Source is `Room` when an override is present (including explicit
    /// anonymous) and `Global` when the room inherits.
    pub recording_account: Resolved<String>,
    pub custom_host: Resolved<String>,
    pub title_keywords: Resolved<String>,
    pub handle_time_start: Resolved<String>,
    pub handle_time_end: Resolved<String>,
    pub monitor_interval_secs: Resolved<u64>,
    pub max_concurrent: Resolved<u32>,
    pub wait_ms: Resolved<u64>,
}

fn pick<T>(global: T, platform: Option<T>, room: Option<T>) -> Resolved<T> {
    if let Some(value) = room {
        Resolved::new(value, ConfigSource::Room)
    } else if let Some(value) = platform {
        Resolved::new(value, ConfigSource::Platform)
    } else {
        Resolved::new(global, ConfigSource::Global)
    }
}

/// Mirrors the helper in `validate_settings`.
fn valid_hhmm(text: &str) -> bool {
    let Some((h, m)) = text.split_once(':') else {
        return false;
    };
    if h.len() > 2 || m.len() != 2 {
        return false;
    }
    matches!((h.parse::<u32>(), m.parse::<u32>()), (Ok(h), Ok(m)) if h < 24 && m < 60)
}

impl EffectiveConfig {
    /// Copy the independently resolved room choices for one live session.
    pub fn danmaku_options(&self) -> DanmakuCaptureOptions {
        DanmakuCaptureOptions {
            chat: self.danmaku_chat.value,
            gift: self.danmaku_gift.value,
            super_chat: self.danmaku_superchat.value,
            guard: self.danmaku_guard.value,
            room_changes: self.danmaku_room_change.value,
            server_timestamp: self.danmaku_server_timestamp.value,
            raw: self.danmaku_raw.value,
        }
    }

    /// Resolve and validate the effective configuration for a room.
    ///
    /// Platform defaults use the same thresholds as the current timing
    /// resolver: `bili_monitor_interval_secs >= 5`,
    /// `bili_recorder_max_concurrent >= 1`, `bili_recorder_wait_ms >= 1`.
    /// Room overrides use strict `Option` semantics (only `None` inherits).
    ///
    /// Returns all validation errors instead of a configuration that the
    /// current settings validation would reject.
    pub fn resolve(
        settings: &Settings,
        overrides: &RoomOverrides,
    ) -> Result<Self, Vec<ConfigError>> {
        // Reject an invalid explicit account id before it can be stored or
        // used. The global selector is validated by `validate_settings`; the
        // resolved-value check below also covers a direct `validate()` call.
        if let Some(RecordingAccountSelection::Account(account_id)) = &overrides.recording_account {
            if !recording_account_id_is_valid(account_id) {
                return Err(vec![ConfigError::new(
                    "recording_account",
                    "录制账户引用无效：账户 ID 不能为空、不能含控制字符，且不超过 128 个字符",
                )]);
            }
        }
        let effective = Self::layer(settings, overrides);
        effective.validate()?;
        Ok(effective)
    }

    fn layer(settings: &Settings, overrides: &RoomOverrides) -> Self {
        let platform_monitor = (settings.bili_monitor_interval_secs >= 5)
            .then_some(settings.bili_monitor_interval_secs);
        let platform_max_concurrent = (settings.bili_recorder_max_concurrent >= 1)
            .then_some(settings.bili_recorder_max_concurrent.min(settings.recorder_max_concurrent));
        let platform_wait_ms =
            (settings.bili_recorder_wait_ms >= 1).then_some(settings.bili_recorder_wait_ms);

        Self {
            engine: pick(
                settings.recorder_engine,
                None,
                overrides.engine,
            ),
            // The output root is global-only; rooms never override it.
            records_dir: Resolved::new(settings.records_dir.clone(), ConfigSource::Global),
            quality: pick(settings.recorder_quality, None, overrides.quality),
            stream_format: pick(
                settings.recorder_stream_format,
                None,
                overrides.stream_format,
            ),
            stream_codec: pick(
                settings.recorder_stream_codec,
                None,
                overrides.stream_codec,
            ),
            output_format: pick(
                settings.recorder_output_format,
                None,
                overrides.output_format,
            ),
            segment_mode: pick(
                settings.recorder_segment_mode,
                None,
                overrides.segment_mode,
            ),
            segment_minutes: pick(
                settings.recorder_segment_minutes,
                None,
                overrides.segment_minutes,
            ),
            segment_size_mb: pick(
                settings.recorder_segment_size_mb,
                None,
                overrides.segment_size_mb,
            ),
            // The name template is global-only; rooms never override it.
            name_rule: Resolved::new(settings.recorder_name_rule.clone(), ConfigSource::Global),
            save_cover: pick(settings.recorder_save_cover, None, overrides.save_cover),
            quality_retry: pick(
                settings.recorder_quality_retry,
                None,
                overrides.quality_retry,
            ),
            record_retry_immediately: pick(
                settings.recorder_record_retry_immediately,
                None,
                overrides.record_retry_immediately,
            ),
            only_audio: pick(settings.recorder_only_audio, None, overrides.only_audio),
            danmaku_chat: pick(settings.recorder_danmaku_chat, None, overrides.danmaku_chat),
            danmaku_gift: pick(settings.recorder_danmaku_gift, None, overrides.danmaku_gift),
            danmaku_superchat: pick(
                settings.recorder_danmaku_superchat,
                None,
                overrides.danmaku_superchat,
            ),
            danmaku_guard: pick(settings.recorder_danmaku_guard, None, overrides.danmaku_guard),
            danmaku_room_change: pick(
                settings.recorder_danmaku_room_change,
                None,
                overrides.danmaku_room_change,
            ),
            danmaku_server_timestamp: pick(
                settings.recorder_danmaku_server_timestamp,
                None,
                overrides.danmaku_server_timestamp,
            ),
            danmaku_raw: pick(settings.recorder_danmaku_raw, None, overrides.danmaku_raw),
            recording_account: match &overrides.recording_account {
                Some(RecordingAccountSelection::Anonymous) => {
                    Resolved::new(String::new(), ConfigSource::Room)
                }
                Some(RecordingAccountSelection::Account(account_id)) => {
                    Resolved::new(account_id.trim().to_string(), ConfigSource::Room)
                }
                None => Resolved::new(
                    settings.recording_account_id.trim().to_string(),
                    ConfigSource::Global,
                ),
            },
            custom_host: pick(
                settings.recorder_custom_host.trim().to_string(),
                None,
                overrides.custom_host.as_ref().map(|host| host.trim().to_string()),
            ),
            title_keywords: pick(
                settings.recorder_title_keywords.clone(),
                None,
                overrides.title_keywords.clone(),
            ),
            handle_time_start: pick(
                settings.recorder_handle_time_start.clone(),
                None,
                overrides.handle_time_start.clone(),
            ),
            handle_time_end: pick(
                settings.recorder_handle_time_end.clone(),
                None,
                overrides.handle_time_end.clone(),
            ),
            monitor_interval_secs: pick(
                settings.monitor_interval_secs,
                platform_monitor,
                overrides.monitor_interval_secs,
            ),
            max_concurrent: pick(
                settings.recorder_max_concurrent,
                platform_max_concurrent,
                None,
            ),
            wait_ms: pick(settings.recorder_wait_ms, platform_wait_ms, None),
        }
    }

    /// Reusable validation for an already resolved configuration.
    ///
    /// The ranges mirror the checks currently applied to `Settings`:
    /// records dir non-empty; quality 80–30000; name rule non-empty, no NUL,
    /// at most 240 chars; quality retries at most 10; monitor interval 5–3600s;
    /// max concurrent 1–16; wait at most 10s; custom host without whitespace
    /// and at most 255 chars; title keywords at most 2000 chars; and a handle
    /// window that is either both empty or two valid `HH:MM` values.
    pub fn validate(&self) -> Result<(), Vec<ConfigError>> {
        let errors = self.validation_errors();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors)
        }
    }

    /// All validation errors for this configuration (empty means valid).
    pub fn validation_errors(&self) -> Vec<ConfigError> {
        let mut errors = Vec::new();

        if self.records_dir.value.trim().is_empty() {
            errors.push(ConfigError::new("records_dir", "录制目录不能为空"));
        }
        if !(80..=30000).contains(&self.quality.value) {
            errors.push(ConfigError::new(
                "quality",
                "录制画质 qn 不在支持范围（80–30000）",
            ));
        }
        let name_rule = &self.name_rule.value;
        if name_rule.trim().is_empty()
            || name_rule.contains('\0')
            || name_rule.chars().count() > 240
        {
            errors.push(ConfigError::new(
                "name_rule",
                "录制文件命名规则不能为空、不能含 NUL，且不超过 240 个字符",
            ));
        }
        if self.quality_retry.value > 10 {
            errors.push(ConfigError::new(
                "quality_retry",
                "流匹配重试次数需在 0–10 之间",
            ));
        }
        // FFmpeg's recorder builder (and any future remuxing engine) can only
        // follow the source container for an audio-only request. Reject the
        // combination during resolution so it cannot consume a one-time
        // fallback or surface as a late, unexpected FFmpeg failure.
        if self.only_audio.value && self.output_format.value != RecorderOutputFormat::Auto {
            errors.push(ConfigError::new(
                "only_audio_output_format",
                "仅录制音频只支持“自动（跟随源容器）”输出，不能同时指定输出容器；请把输出格式改为自动，或关闭仅录制音频",
            ));
        }
        if !(1..=1440).contains(&self.segment_minutes.value) {
            errors.push(ConfigError::new(
                "segment_minutes",
                "录制分段的时长阈值需在 1–1440 分钟之间",
            ));
        }
        if !self.recording_account.value.trim().is_empty()
            && !recording_account_id_is_valid(&self.recording_account.value)
        {
            errors.push(ConfigError::new(
                "recording_account",
                "录制账户引用无效：账户 ID 不能为空、不能含控制字符，且不超过 128 个字符",
            ));
        }
        if !(16..=1_048_576).contains(&self.segment_size_mb.value) {
            errors.push(ConfigError::new(
                "segment_size_mb",
                "录制分段的大小阈值需在 16–1048576 MiB 之间",
            ));
        }
        if !(5..=3600).contains(&self.monitor_interval_secs.value) {
            errors.push(ConfigError::new(
                "monitor_interval_secs",
                "直播间监控间隔需在 5–3600 秒之间",
            ));
        }
        if !(1..=16).contains(&self.max_concurrent.value) {
            errors.push(ConfigError::new(
                "max_concurrent",
                "同时检查房间数需在 1–16 之间",
            ));
        }
        if self.wait_ms.value > 10_000 {
            errors.push(ConfigError::new(
                "wait_ms",
                "检查错峰间隔需在 0–10000 毫秒之间",
            ));
        }
        let host = self.custom_host.value.trim();
        if host.chars().any(char::is_whitespace) || host.chars().count() > 255 {
            errors.push(ConfigError::new(
                "custom_host",
                "自定义 CDN Host 不能含空白且不超过 255 个字符",
            ));
        }
        if self.title_keywords.value.chars().count() > 2000 {
            errors.push(ConfigError::new(
                "title_keywords",
                "禁止自动录制的标题关键词不能超过 2000 个字符",
            ));
        }

        let start = self.handle_time_start.value.trim();
        let end = self.handle_time_end.value.trim();
        if start.is_empty() != end.is_empty() {
            errors.push(ConfigError::new(
                "handle_time_window",
                "录制监控时段需同时填写合法的 HH:MM 开始与结束时间，或两者都留空",
            ));
        }
        if !start.is_empty() && !valid_hhmm(start) {
            errors.push(ConfigError::new(
                "handle_time_start",
                "录制监控时段开始时间需为合法的 HH:MM",
            ));
        }
        if !end.is_empty() && !valid_hhmm(end) {
            errors.push(ConfigError::new(
                "handle_time_end",
                "录制监控时段结束时间需为合法的 HH:MM",
            ));
        }

        errors
    }
}

/// Resolve (and validate) the effective configuration for a room.
pub fn resolve_effective_config(
    settings: &Settings,
    overrides: &RoomOverrides,
) -> Result<EffectiveConfig, Vec<ConfigError>> {
    EffectiveConfig::resolve(settings, overrides)
}

/// Content/recording configuration frozen when one recording session starts.
///
/// This is a plain-value copy of the resolved content fields. Scheduling
/// fields (`monitor_interval_secs`, `handle_time_*`, `title_keywords`,
/// `max_concurrent`, `wait_ms`, fallback allowance, tool paths) are
/// deliberately absent: they stay live settings. The same content choices
/// and recording account are used to create the session and credential lease.
///
/// `Default` mirrors `Settings::default()` so an old or hand-edited snapshot
/// with missing fields degrades to the documented defaults. The snapshot is
/// historical evidence only: it is never validated and never drives resume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AttemptConfigSnapshot {
    pub captured_at: DateTime<Utc>,
    /// Preferred recording engine at session start.
    pub engine: RecorderEngine,
    pub records_dir: String,
    pub quality: u32,
    pub stream_format: RecorderStreamFormat,
    pub stream_codec: RecorderStreamCodec,
    pub output_format: RecorderOutputFormat,
    pub segment_mode: RecorderSegmentMode,
    pub segment_minutes: u32,
    pub segment_size_mb: u64,
    pub name_rule: String,
    pub save_cover: bool,
    pub quality_retry: u32,
    pub record_retry_immediately: bool,
    pub only_audio: bool,
    pub custom_host: String,
    /// Derived from the selected content kinds for the attempt history.
    pub danmaku_enabled: bool,
    pub danmaku_options: DanmakuCaptureOptions,
    /// Empty means anonymous. All identity evidence is non-secret.
    pub recording_account: String,
    pub broadcast_started_at: Option<DateTime<Utc>>,
    pub recording_uid: Option<u64>,
    pub recording_label: Option<String>,
    pub actual_recording_uid: Option<u64>,
    pub recording_degradation: Option<String>,
    pub actual_quality: Option<u32>,
}

impl Default for AttemptConfigSnapshot {
    fn default() -> Self {
        let settings = Settings::default();
        let danmaku_options = DanmakuCaptureOptions::default();
        Self {
            captured_at: Utc::now(),
            engine: settings.recorder_engine,
            records_dir: settings.records_dir,
            quality: settings.recorder_quality,
            stream_format: settings.recorder_stream_format,
            stream_codec: settings.recorder_stream_codec,
            output_format: settings.recorder_output_format,
            segment_mode: settings.recorder_segment_mode,
            segment_minutes: settings.recorder_segment_minutes,
            segment_size_mb: settings.recorder_segment_size_mb,
            name_rule: settings.recorder_name_rule,
            save_cover: settings.recorder_save_cover,
            quality_retry: settings.recorder_quality_retry,
            record_retry_immediately: settings.recorder_record_retry_immediately,
            only_audio: settings.recorder_only_audio,
            custom_host: settings.recorder_custom_host.trim().to_string(),
            danmaku_enabled: danmaku_options.has_content(),
            danmaku_options,
            recording_account: settings.recording_account_id.trim().to_string(),
            broadcast_started_at: None,
            recording_uid: None,
            recording_label: None,
            actual_recording_uid: None,
            recording_degradation: None,
            actual_quality: None,
        }
    }
}

impl AttemptConfigSnapshot {
    /// Freeze an already-resolved effective configuration at this instant.
    pub fn from_effective(effective: &EffectiveConfig) -> Self {
        let danmaku_options = effective.danmaku_options();
        Self {
            captured_at: Utc::now(),
            engine: effective.engine.value,
            records_dir: effective.records_dir.value.clone(),
            quality: effective.quality.value,
            stream_format: effective.stream_format.value,
            stream_codec: effective.stream_codec.value,
            output_format: effective.output_format.value,
            segment_mode: effective.segment_mode.value,
            segment_minutes: effective.segment_minutes.value,
            segment_size_mb: effective.segment_size_mb.value,
            name_rule: effective.name_rule.value.clone(),
            save_cover: effective.save_cover.value,
            quality_retry: effective.quality_retry.value,
            record_retry_immediately: effective.record_retry_immediately.value,
            only_audio: effective.only_audio.value,
            custom_host: effective.custom_host.value.clone(),
            danmaku_enabled: danmaku_options.has_content(),
            danmaku_options,
            recording_account: effective.recording_account.value.clone(),
            broadcast_started_at: None,
            recording_uid: None,
            recording_label: None,
            actual_recording_uid: None,
            recording_degradation: None,
            actual_quality: None,
        }
    }

    /// A reconnect may use new output settings, but must retain the same
    /// content choices, account reference, expected UID and any downgrade.
    pub(crate) fn inherit_identity(&mut self, previous: &Self) {
        self.broadcast_started_at = previous.broadcast_started_at.or(self.broadcast_started_at);
        self.danmaku_options = previous.danmaku_options;
        self.danmaku_enabled = self.danmaku_options.has_content();
        self.recording_account.clone_from(&previous.recording_account);
        self.recording_uid = previous.recording_uid;
        self.recording_label.clone_from(&previous.recording_label);
        self.recording_degradation.clone_from(&previous.recording_degradation);
        self.actual_recording_uid = None;
        self.actual_quality = None;
    }

    /// Compact Chinese summary for attempt history (also used by the desktop
    /// attempts tab). Formatted here so any future history/UI redesign reuses
    /// one rendering.
    pub fn summary(&self) -> String {
        let engine = match self.engine {
            RecorderEngine::Ffmpeg => "FFmpeg",
            RecorderEngine::Mesio => "mesio",
            RecorderEngine::BililiveFlv => "内嵌录播姬",
        };
        let container = match self.output_format {
            RecorderOutputFormat::Auto => "自动容器".to_string(),
            other => other.label().to_string(),
        };
        let segment = match self.segment_mode {
            RecorderSegmentMode::Off => "不分段".to_string(),
            RecorderSegmentMode::Time => format!("按时间 {} 分钟", self.segment_minutes),
            RecorderSegmentMode::Size => format!("按大小 {} MiB", self.segment_size_mb),
            RecorderSegmentMode::TimeOrSize => format!("按时间 {} 分钟或大小 {} MiB", self.segment_minutes, self.segment_size_mb),
        };
        let yes_no = |value: bool| if value { "是" } else { "否" };
        let mut text = format!(
            "配置快照：{engine} · {container} · {segment} · 画质 {} · 仅音频{} · 弹幕{} · 保存到 {}",
            self.quality,
            yes_no(self.only_audio),
            yes_no(self.danmaku_enabled),
            self.records_dir,
        );
        if self.save_cover {
            text.push_str(" · 保存封面");
        }
        if self.recording_account.is_empty() {
            text.push_str(" · 录制账户 匿名");
        } else {
            let label = self.recording_label.as_deref().unwrap_or(&self.recording_account);
            text.push_str(&format!(" · 录制账户 {label}"));
            if let Some(uid) = self.recording_uid { text.push_str(&format!(" (UID {uid})")); }
        }
        if let Some(qn) = self.actual_quality {
            let identity = self.actual_recording_uid.map(|uid| format!("UID {uid}")).unwrap_or_else(|| "匿名".into());
            text.push_str(&format!(" · 实际取流 {identity} · 实际画质 {qn}"));
        }
        if let Some(reason) = &self.recording_degradation {
            text.push_str(&format!(" · {reason}，已尝试匿名取流"));
        }
        if self.quality_retry > 0 {
            text.push_str(&format!(" · 取流重试 {} 次", self.quality_retry));
        }
        if !self.record_retry_immediately {
            text.push_str(" · 结束后不立即重试");
        }
        if !self.custom_host.trim().is_empty() {
            text.push_str(&format!(" · 自定义 CDN {}", self.custom_host));
        }
        text
    }
}

impl Room {
    /// Resolve this room's effective recording configuration.
    pub fn effective_config(
        &self,
        settings: &Settings,
    ) -> Result<EffectiveConfig, Vec<ConfigError>> {
        EffectiveConfig::resolve(settings, &self.overrides)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    fn sample_settings() -> Settings {
        let mut settings = Settings::default();
        settings.records_dir = "D:/rec".into();
        settings.recorder_quality = 10_000;
        settings.recorder_stream_format = RecorderStreamFormat::Auto;
        settings.recorder_stream_codec = RecorderStreamCodec::Auto;
        settings.recorder_name_rule = "{owner}/{title}".into();
        settings.recorder_save_cover = false;
        settings.recorder_quality_retry = 3;
        settings.recorder_record_retry_immediately = true;
        settings.recorder_only_audio = true;
        settings.recorder_custom_host = "global.cdn".into();
        settings.recorder_title_keywords = "回放".into();
        settings.recorder_handle_time_start = "06:00".into();
        settings.recorder_handle_time_end = "12:00".into();
        settings.monitor_interval_secs = 30;
        settings.recorder_max_concurrent = 3;
        settings.recorder_wait_ms = 500;
        settings.bili_monitor_interval_secs = 15;
        settings.bili_recorder_max_concurrent = 2;
        settings.bili_recorder_wait_ms = 250;
        settings
    }

    fn errors_for(
        settings: &Settings,
        mutate: impl FnOnce(&mut RoomOverrides),
    ) -> Vec<ConfigError> {
        let mut overrides = RoomOverrides::default();
        mutate(&mut overrides);
        match EffectiveConfig::resolve(settings, &overrides) {
            Ok(_) => panic!("configuration should have been rejected"),
            Err(errors) => errors,
        }
    }

    fn fields(errors: &[ConfigError]) -> Vec<&'static str> {
        errors.iter().map(|error| error.field).collect()
    }

    #[test]
    fn audio_only_rejects_an_explicit_output_container() {
        let mut settings = sample_settings();
        settings.recorder_output_format = RecorderOutputFormat::Mp4;
        let errors = errors_for(&settings, |_| {});
        assert!(
            fields(&errors).contains(&"only_audio_output_format"),
            "{errors:?}"
        );

        // The same combination through a room override is rejected before it
        // could consume a fallback or surface as a late FFmpeg argument error.
        let settings = sample_settings();
        let errors = errors_for(&settings, |overrides| {
            overrides.output_format = Some(RecorderOutputFormat::Ts);
        });
        assert!(
            fields(&errors).contains(&"only_audio_output_format"),
            "{errors:?}"
        );
    }

    #[test]
    fn room_overrides_win_per_field_and_explicit_values_do_not_inherit() {
        let settings = sample_settings();
        let overrides = RoomOverrides {
            engine: Some(RecorderEngine::Ffmpeg),
            quality: Some(25_000),
            stream_format: Some(RecorderStreamFormat::Fmp4Only),
            stream_codec: Some(RecorderStreamCodec::HevcOnly),
            save_cover: Some(true),
            quality_retry: Some(0),
            record_retry_immediately: Some(false),
            only_audio: Some(false),
            danmaku_chat: Some(false),
            custom_host: Some(String::new()),
            title_keywords: Some(String::new()),
            handle_time_start: None,
            handle_time_end: None,
            monitor_interval_secs: Some(45),
            ..RoomOverrides::default()
        };

        let effective = EffectiveConfig::resolve(&settings, &overrides).unwrap();

        // Overridden fields: value and source both come from the room.
        assert_eq!(
            effective.engine,
            Resolved::new(RecorderEngine::Ffmpeg, ConfigSource::Room)
        );
        // The output root and name template are global-only.
        assert_eq!(
            effective.records_dir,
            Resolved::new("D:/rec".to_string(), ConfigSource::Global)
        );
        assert_eq!(effective.quality, Resolved::new(25_000, ConfigSource::Room));
        assert_eq!(
            effective.stream_format,
            Resolved::new(RecorderStreamFormat::Fmp4Only, ConfigSource::Room)
        );
        assert_eq!(
            effective.stream_codec,
            Resolved::new(RecorderStreamCodec::HevcOnly, ConfigSource::Room)
        );
        assert_eq!(effective.save_cover, Resolved::new(true, ConfigSource::Room));

        // Explicit false and zero must override global true / non-zero values.
        assert_eq!(effective.quality_retry, Resolved::new(0, ConfigSource::Room));
        assert_eq!(
            effective.record_retry_immediately,
            Resolved::new(false, ConfigSource::Room)
        );
        assert_eq!(effective.only_audio, Resolved::new(false, ConfigSource::Room));
        assert_eq!(effective.danmaku_chat, Resolved::new(false, ConfigSource::Room));
        assert_eq!(
            effective.custom_host,
            Resolved::new(String::new(), ConfigSource::Room)
        );
        assert_eq!(
            effective.title_keywords,
            Resolved::new(String::new(), ConfigSource::Room)
        );
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(45, ConfigSource::Room)
        );

        // Fields left unset inherit, and say where from.
        assert_eq!(
            effective.name_rule,
            Resolved::new("{owner}/{title}".to_string(), ConfigSource::Global)
        );
        assert_eq!(
            effective.handle_time_start,
            Resolved::new("06:00".to_string(), ConfigSource::Global)
        );
        assert_eq!(
            effective.handle_time_end,
            Resolved::new("12:00".to_string(), ConfigSource::Global)
        );

        // Pool-level scheduler knobs cannot be overridden per room; they still
        // report the platform layer from the existing bili_* fields.
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(2, ConfigSource::Platform)
        );
        assert_eq!(effective.wait_ms, Resolved::new(250, ConfigSource::Platform));
    }

    #[test]
    fn empty_room_overrides_inherit_platform_then_global() {
        let settings = sample_settings();
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();

        assert_eq!(
            effective.engine,
            Resolved::new(settings.recorder_engine, ConfigSource::Global)
        );
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(15, ConfigSource::Platform)
        );
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(2, ConfigSource::Platform)
        );
        assert_eq!(effective.wait_ms, Resolved::new(250, ConfigSource::Platform));

        assert_eq!(
            effective.records_dir,
            Resolved::new("D:/rec".to_string(), ConfigSource::Global)
        );
        assert_eq!(effective.quality, Resolved::new(10_000, ConfigSource::Global));
        assert_eq!(
            effective.stream_format,
            Resolved::new(RecorderStreamFormat::Auto, ConfigSource::Global)
        );
        assert_eq!(
            effective.stream_codec,
            Resolved::new(RecorderStreamCodec::Auto, ConfigSource::Global)
        );
        assert_eq!(
            effective.name_rule,
            Resolved::new("{owner}/{title}".to_string(), ConfigSource::Global)
        );
        assert_eq!(effective.save_cover, Resolved::new(false, ConfigSource::Global));
        assert_eq!(effective.quality_retry, Resolved::new(3, ConfigSource::Global));
        assert_eq!(
            effective.record_retry_immediately,
            Resolved::new(true, ConfigSource::Global)
        );
        assert_eq!(effective.only_audio, Resolved::new(true, ConfigSource::Global));
        assert_eq!(
            effective.custom_host,
            Resolved::new("global.cdn".to_string(), ConfigSource::Global)
        );
        assert_eq!(
            effective.title_keywords,
            Resolved::new("回放".to_string(), ConfigSource::Global)
        );
    }

    #[test]
    fn zero_platform_defaults_fall_back_to_global() {
        let mut settings = sample_settings();
        settings.bili_monitor_interval_secs = 0;
        settings.bili_recorder_max_concurrent = 0;
        settings.bili_recorder_wait_ms = 0;

        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(30, ConfigSource::Global)
        );
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(3, ConfigSource::Global)
        );
        assert_eq!(effective.wait_ms, Resolved::new(500, ConfigSource::Global));
    }

    #[test]
    fn platform_monitor_threshold_mirrors_timing_resolution() {
        let mut settings = sample_settings();
        settings.monitor_interval_secs = 30;

        // Values below 5 are ignored by resolve_recorder_timing, so they must
        // not win here either.
        for ignored in [1, 2, 3, 4] {
            settings.bili_monitor_interval_secs = ignored;
            let effective =
                EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
            assert_eq!(
                effective.monitor_interval_secs,
                Resolved::new(30, ConfigSource::Global),
                "bili_monitor_interval_secs={ignored} must fall back to global"
            );
        }

        settings.bili_monitor_interval_secs = 5;
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(5, ConfigSource::Platform)
        );
    }

    #[test]
    fn platform_checks_cannot_exceed_the_global_limit() {
        let mut settings = sample_settings();
        settings.bili_recorder_max_concurrent = 8;
        settings.recorder_max_concurrent = 3;
        settings.recorder_wait_ms = 0;
        settings.bili_recorder_wait_ms = 0;
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(effective.max_concurrent.value, 3);
        assert_eq!(effective.wait_ms.value, 0);
    }

    #[test]
    fn room_layer_beats_platform_and_global() {
        let settings = sample_settings();
        let overrides = RoomOverrides {
            monitor_interval_secs: Some(45),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &overrides).unwrap();
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(45, ConfigSource::Room)
        );
        // Unrelated fields still return their own layer.
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(2, ConfigSource::Platform)
        );
        assert_eq!(effective.quality, Resolved::new(10_000, ConfigSource::Global));
    }

    #[test]
    fn room_uses_the_room_override_layer_bound_to_the_settings() {
        let settings = sample_settings();
        let mut room = Room::new(5440, true, at(0));
        room.overrides.quality = Some(400);
        let effective = room.effective_config(&settings).unwrap();
        assert_eq!(effective.quality, Resolved::new(400, ConfigSource::Room));
        assert_eq!(
            effective.quality,
            EffectiveConfig::resolve(&settings, &room.overrides)
                .unwrap()
                .quality
        );
        assert_eq!(
            resolve_effective_config(&settings, &room.overrides).unwrap(),
            effective
        );
    }

    #[test]
    fn overrides_json_omits_unset_fields_and_reads_explicit_values() {
        let parsed: RoomOverrides =
            serde_json::from_str(r#"{"only_audio":false,"quality_retry":0}"#).unwrap();
        assert_eq!(parsed.only_audio, Some(false));
        assert_eq!(parsed.quality_retry, Some(0));
        assert_eq!(parsed.quality, None);
        assert_eq!(parsed.custom_host, None);

        let serialized = serde_json::to_value(&parsed).unwrap();
        assert_eq!(serialized["only_audio"], serde_json::json!(false));
        assert_eq!(serialized["quality_retry"], serde_json::json!(0));
        assert!(serialized.get("quality").is_none());
        assert!(serialized.get("custom_host").is_none());

        let empty: RoomOverrides = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, RoomOverrides::default());
        let explicit_nulls: RoomOverrides =
            serde_json::from_str(r#"{"only_audio":null,"quality_retry":null}"#).unwrap();
        assert_eq!(explicit_nulls, RoomOverrides::default());
        assert_eq!(serde_json::to_value(&empty).unwrap(), serde_json::json!({}));
    }

    #[test]
    fn unknown_or_removed_override_fields_are_rejected() {
        // Typos must not silently inherit the global value.
        assert!(serde_json::from_str::<RoomOverrides>(r#"{"quality_typo":100}"#).is_err());
        // The removed `records_dir` / `name_rule` room overrides are legacy
        // keys: old stores keep loading and the keys are simply ignored.
        let legacy = serde_json::from_str::<RoomOverrides>(
            r#"{"records_dir":"E:/legacy","name_rule":"{owner}/{title}","quality":8000}"#,
        )
        .unwrap();
        assert_eq!(legacy, RoomOverrides { quality: Some(8000), ..RoomOverrides::default() });
        let serialized = serde_json::to_value(&legacy).unwrap();
        assert!(serialized.get("records_dir").is_none());
        assert!(serialized.get("name_rule").is_none());
        // Unknown keys next to the ignored legacy keys are still rejected.
        assert!(serde_json::from_str::<RoomOverrides>(
            r#"{"records_dir":"E:/legacy","still_a_typo":true}"#
        )
        .is_err());
        // Engines are room-selectable; an unknown engine name is still rejected.
        let engine = serde_json::from_str::<RoomOverrides>(r#"{"engine":"mesio"}"#).unwrap();
        assert_eq!(engine.engine, Some(RecorderEngine::Mesio));
        assert!(serde_json::from_str::<RoomOverrides>(r#"{"engine":"ffmpeg"}"#).is_ok());
        assert!(serde_json::from_str::<RoomOverrides>(r#"{"engine":"not-an-engine"}"#).is_err());
    }

    #[test]
    fn room_json_is_backward_compatible_with_legacy_managed_room_rows() {
        let room: Room = serde_json::from_str(
            r#"{"room_id":5440,"auto_record":true,"name":"主播","title":"标题"}"#,
        )
        .unwrap();
        assert_eq!(room.room_id, 5440);
        assert!(room.auto_record);
        assert_eq!(room.name, "主播");
        assert_eq!(room.title, "标题");
        assert_eq!(room.uid, 0);
        assert_eq!(room.short_id, 0);
        assert_eq!(room.area, "");
        assert_eq!(room.cover, "");
        assert_eq!(room.overrides, RoomOverrides::default());
        // Missing timestamps are filled with "now", not the Unix epoch.
        assert!(room.created_at > at(0));
        assert!(room.updated_at > at(0));
    }

    #[test]
    fn invalid_overrides_are_rejected_with_actionable_errors() {
        let settings = sample_settings();

        // Monitor interval: 0 is an explicit override, not inherit, and is
        // invalid like every value outside 5..=3600.
        for interval in [0, 4, 3601] {
            let errors = errors_for(&settings, |o| o.monitor_interval_secs = Some(interval));
            assert!(
                fields(&errors).contains(&"monitor_interval_secs"),
                "interval {interval}: {errors:?}"
            );
        }
        // 5 and 3600 are the boundaries accepted by the current validation.
        for interval in [5, 3600] {
            let overrides = RoomOverrides {
                monitor_interval_secs: Some(interval),
                ..RoomOverrides::default()
            };
            assert!(EffectiveConfig::resolve(&settings, &overrides).is_ok());
        }

        for quality in [0, 79, 30001] {
            let errors = errors_for(&settings, |o| o.quality = Some(quality));
            assert!(fields(&errors).contains(&"quality"), "quality {quality}");
        }

        let errors = errors_for(&settings, |o| o.quality_retry = Some(11));
        assert!(fields(&errors).contains(&"quality_retry"));

        let errors = errors_for(&settings, |o| o.custom_host = Some("bad host".into()));
        assert!(fields(&errors).contains(&"custom_host"));
        let long_host = "a".repeat(256);
        let errors = errors_for(&settings, |o| o.custom_host = Some(long_host.clone()));
        assert!(fields(&errors).contains(&"custom_host"));

        let long_keywords = "x".repeat(2001);
        let errors = errors_for(&settings, |o| o.title_keywords = Some(long_keywords.clone()));
        assert!(fields(&errors).contains(&"title_keywords"));
    }

    #[test]
    fn invalid_time_windows_are_rejected() {
        let settings = sample_settings();

        // Global start+end are set; an explicit empty start from the room
        // produces a half-filled window and must fail.
        let errors = errors_for(&settings, |o| o.handle_time_start = Some(String::new()));
        assert!(fields(&errors).contains(&"handle_time_window"));

        let errors = errors_for(&settings, |o| o.handle_time_start = Some("25:00".into()));
        assert!(fields(&errors).contains(&"handle_time_start"));

        let errors = errors_for(&settings, |o| o.handle_time_end = Some("6:0".into()));
        assert!(fields(&errors).contains(&"handle_time_end"));

        // Both sides empty is valid and disables the window.
        let mut settings = sample_settings();
        settings.recorder_handle_time_start = String::new();
        settings.recorder_handle_time_end = String::new();
        assert!(EffectiveConfig::resolve(&settings, &RoomOverrides::default()).is_ok());
    }

    #[test]
    fn invalid_global_values_do_not_resolve_and_validate_is_reusable() {
        let mut settings = sample_settings();
        settings.recorder_quality = 1;
        let errors = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap_err();
        assert!(fields(&errors).contains(&"quality"));

        let mut effective = EffectiveConfig::resolve(&sample_settings(), &RoomOverrides::default())
            .unwrap();
        assert!(effective.validate().is_ok());
        effective.wait_ms.value = 10_001;
        let errors = effective.validate().unwrap_err();
        assert!(fields(&errors).contains(&"wait_ms"));
    }

    #[test]
    fn output_format_and_segment_fields_resolve_per_field() {
        let mut settings = sample_settings();
        settings.recorder_only_audio = false;
        settings.recorder_output_format = RecorderOutputFormat::Mkv;
        settings.recorder_segment_mode = RecorderSegmentMode::Time;
        settings.recorder_segment_minutes = 120;
        settings.recorder_segment_size_mb = 4096;
        let overrides = RoomOverrides {
            output_format: Some(RecorderOutputFormat::Mp4),
            segment_mode: Some(RecorderSegmentMode::TimeOrSize),
            segment_minutes: None,
            segment_size_mb: Some(1024),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &overrides).unwrap();
        assert_eq!(effective.output_format, Resolved::new(RecorderOutputFormat::Mp4, ConfigSource::Room));
        assert_eq!(effective.segment_mode, Resolved::new(RecorderSegmentMode::TimeOrSize, ConfigSource::Room));
        assert_eq!(effective.segment_minutes, Resolved::new(120, ConfigSource::Global));
        assert_eq!(effective.segment_size_mb, Resolved::new(1024, ConfigSource::Room));

        let invalid = RoomOverrides {
            segment_minutes: Some(0),
            segment_size_mb: Some(15),
            ..RoomOverrides::default()
        };
        let errors = EffectiveConfig::resolve(&settings, &invalid).unwrap_err();
        assert!(fields(&errors).contains(&"segment_minutes"));
        assert!(fields(&errors).contains(&"segment_size_mb"));
    }

    #[test]
    fn source_layer_names_are_stable() {
        assert_eq!(ConfigSource::Global.as_str(), "global");
        assert_eq!(ConfigSource::Platform.as_str(), "platform");
        assert_eq!(ConfigSource::Room.as_str(), "room");
        assert_eq!(
            serde_json::to_value(ConfigSource::Platform).unwrap(),
            serde_json::json!("platform")
        );
    }

    #[test]
    fn danmaku_chat_inherits_global_and_room_override_applies_to_every_engine() {
        for engine in [
            RecorderEngine::Ffmpeg,
            RecorderEngine::Mesio,
            RecorderEngine::BililiveFlv,
        ] {
            let mut settings = Settings::default();
            settings.recorder_engine = engine;
            settings.records_dir = "D:/rec".into();
            // Global default: capture is opt-in and inherited by every engine.
            assert!(!settings.recorder_danmaku_chat);
            let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
            assert_eq!(effective.engine.value, engine);
            assert_eq!(
                effective.danmaku_chat,
                Resolved::new(false, ConfigSource::Global)
            );

            settings.recorder_danmaku_chat = true;
            let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
            assert_eq!(
                effective.danmaku_chat,
                Resolved::new(true, ConfigSource::Global),
                "{engine:?} rooms inherit the global chat setting"
            );

            // Per-room disable wins over a globally enabled capture, without
            // touching engine resolution for any engine family.
            let disabled = RoomOverrides {
                danmaku_chat: Some(false),
                ..RoomOverrides::default()
            };
            let effective = EffectiveConfig::resolve(&settings, &disabled).unwrap();
            assert_eq!(effective.engine.value, engine);
            assert_eq!(
                effective.danmaku_chat,
                Resolved::new(false, ConfigSource::Room)
            );

            // Per-room enable wins over a globally disabled capture.
            settings.recorder_danmaku_chat = false;
            let enabled = RoomOverrides {
                danmaku_chat: Some(true),
                ..RoomOverrides::default()
            };
            let effective = EffectiveConfig::resolve(&settings, &enabled).unwrap();
            assert_eq!(effective.engine.value, engine);
            assert_eq!(
                effective.danmaku_chat,
                Resolved::new(true, ConfigSource::Room),
                "{engine:?} rooms can explicitly enable ordinary chat"
            );
        }
    }

    #[test]
    fn each_content_kind_enables_capture_independently_and_retries_keep_it() {
        let mut settings = Settings::default();
        settings.records_dir = "D:/rec".into();
        settings.recorder_danmaku_raw = true;
        let resolve = |room: RoomOverrides| {
            AttemptConfigSnapshot::from_effective(&EffectiveConfig::resolve(&settings, &room).unwrap())
        };
        let metadata_only = resolve(RoomOverrides::default());
        assert!(metadata_only.danmaku_options.server_timestamp && metadata_only.danmaku_options.raw);
        assert!(!metadata_only.danmaku_enabled);

        for kind in ["chat", "gift", "superchat", "guard", "room_change"] {
            let room: RoomOverrides = serde_json::from_value(serde_json::json!({
                (format!("danmaku_{kind}")): true
            })).unwrap();
            let first = resolve(room);
            assert!(first.danmaku_enabled, "{kind}");
            let content = first.danmaku_options;
            assert_eq!(content.chat, kind == "chat");
            assert_eq!(content.gift, kind == "gift");
            assert_eq!(content.super_chat, kind == "superchat");
            assert_eq!(content.guard, kind == "guard");
            assert_eq!(content.room_changes, kind == "room_change");
            let mut retry = metadata_only.clone();
            retry.inherit_identity(&first);
            assert_eq!(retry.danmaku_options, content);
            assert!(retry.danmaku_enabled);
            retry.inherit_identity(&metadata_only);
            assert!(!retry.danmaku_enabled);
            assert_eq!(retry.danmaku_options, metadata_only.danmaku_options);
        }
    }

    #[test]
    fn per_room_danmaku_content_flags_inherit_global_and_override_individually() {
        let mut settings = sample_settings();
        settings.recorder_danmaku_gift = true;
        settings.recorder_danmaku_superchat = true;
        settings.recorder_danmaku_guard = true;
        settings.recorder_danmaku_room_change = true;
        settings.recorder_danmaku_server_timestamp = true;
        settings.recorder_danmaku_raw = false;

        // No room override: every flag inherits the global switch.
        let inherited = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(inherited.danmaku_gift, Resolved::new(true, ConfigSource::Global));
        assert_eq!(inherited.danmaku_superchat, Resolved::new(true, ConfigSource::Global));
        assert_eq!(inherited.danmaku_guard, Resolved::new(true, ConfigSource::Global));
        assert_eq!(inherited.danmaku_room_change, Resolved::new(true, ConfigSource::Global));
        assert_eq!(
            inherited.danmaku_server_timestamp,
            Resolved::new(true, ConfigSource::Global)
        );
        assert_eq!(inherited.danmaku_raw, Resolved::new(false, ConfigSource::Global));

        // Flipping a global applies to rooms without an override.
        settings.recorder_danmaku_gift = false;
        settings.recorder_danmaku_superchat = false;
        settings.recorder_danmaku_guard = false;
        settings.recorder_danmaku_room_change = false;
        settings.recorder_danmaku_server_timestamp = false;
        settings.recorder_danmaku_raw = true;
        let inherited = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(inherited.danmaku_gift, Resolved::new(false, ConfigSource::Global));
        assert_eq!(inherited.danmaku_superchat, Resolved::new(false, ConfigSource::Global));
        assert_eq!(inherited.danmaku_guard, Resolved::new(false, ConfigSource::Global));
        assert_eq!(inherited.danmaku_room_change, Resolved::new(false, ConfigSource::Global));
        assert_eq!(
            inherited.danmaku_server_timestamp,
            Resolved::new(false, ConfigSource::Global)
        );
        assert_eq!(inherited.danmaku_raw, Resolved::new(true, ConfigSource::Global));

        // Explicit room values override the global in both directions.
        let overrides = RoomOverrides {
            danmaku_gift: Some(true),
            danmaku_superchat: Some(true),
            danmaku_guard: Some(true),
            danmaku_room_change: Some(true),
            danmaku_server_timestamp: Some(true),
            danmaku_raw: Some(false),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &overrides).unwrap();
        assert_eq!(effective.danmaku_gift, Resolved::new(true, ConfigSource::Room));
        assert_eq!(effective.danmaku_superchat, Resolved::new(true, ConfigSource::Room));
        assert_eq!(effective.danmaku_guard, Resolved::new(true, ConfigSource::Room));
        assert_eq!(effective.danmaku_room_change, Resolved::new(true, ConfigSource::Room));
        assert_eq!(
            effective.danmaku_server_timestamp,
            Resolved::new(true, ConfigSource::Room)
        );
        assert_eq!(effective.danmaku_raw, Resolved::new(false, ConfigSource::Room));

        // Explicit false overrides a globally enabled switch.
        settings.recorder_danmaku_raw = true;
        let disabled = RoomOverrides { danmaku_raw: Some(false), ..RoomOverrides::default() };
        let effective = EffectiveConfig::resolve(&settings, &disabled).unwrap();
        assert_eq!(effective.danmaku_raw, Resolved::new(false, ConfigSource::Room));

        // Tri-state JSON: unset/null inherit, booleans serialize explicitly.
        let json = serde_json::to_value(&overrides).unwrap();
        assert_eq!(json["danmaku_gift"], true);
        assert_eq!(json["danmaku_raw"], false);
        let round: RoomOverrides = serde_json::from_value(json).unwrap();
        assert_eq!(round, overrides);
        let nulls: RoomOverrides = serde_json::from_str(
            r#"{"danmaku_gift":null,"danmaku_superchat":null,"danmaku_guard":null,"danmaku_room_change":null,"danmaku_server_timestamp":null,"danmaku_raw":null}"#,
        )
        .unwrap();
        assert_eq!(nulls, RoomOverrides::default());
    }

    #[test]
    fn attempt_config_snapshot_defaults_mirror_settings_and_round_trip() {
        let defaults = Settings::default();
        let snapshot = AttemptConfigSnapshot::default();
        assert_eq!(snapshot.engine, defaults.recorder_engine);
        assert_eq!(snapshot.records_dir, defaults.records_dir);
        assert_eq!(snapshot.quality, defaults.recorder_quality);
        assert_eq!(snapshot.stream_format, defaults.recorder_stream_format);
        assert_eq!(snapshot.stream_codec, defaults.recorder_stream_codec);
        assert_eq!(snapshot.output_format, defaults.recorder_output_format);
        assert_eq!(snapshot.segment_mode, defaults.recorder_segment_mode);
        assert_eq!(snapshot.segment_minutes, defaults.recorder_segment_minutes);
        assert_eq!(snapshot.segment_size_mb, defaults.recorder_segment_size_mb);
        assert_eq!(snapshot.name_rule, defaults.recorder_name_rule);
        assert_eq!(snapshot.save_cover, defaults.recorder_save_cover);
        assert_eq!(snapshot.quality_retry, defaults.recorder_quality_retry);
        assert_eq!(
            snapshot.record_retry_immediately,
            defaults.recorder_record_retry_immediately
        );
        assert_eq!(snapshot.only_audio, defaults.recorder_only_audio);
        assert!(!snapshot.danmaku_enabled);
        assert_eq!(snapshot.danmaku_options, DanmakuCaptureOptions::default());
        assert_eq!(snapshot.custom_host, defaults.recorder_custom_host.trim());

        // An old/hand-edited snapshot with missing fields uses the same
        // defaults; unknown future fields are ignored.
        let partial: AttemptConfigSnapshot =
            serde_json::from_str(r#"{"quality":8000,"future_field":true}"#).unwrap();
        assert_eq!(partial.quality, 8000);
        assert_eq!(partial.engine, defaults.recorder_engine);
        assert_eq!(partial.only_audio, defaults.recorder_only_audio);
        assert_eq!(partial.record_retry_immediately, defaults.recorder_record_retry_immediately);
        let round: AttemptConfigSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        let mut expected = snapshot.clone();
        expected.captured_at = round.captured_at;
        assert_eq!(round, expected);
    }

    #[test]
    fn attempt_config_snapshot_from_effective_freezes_content_fields_and_summarizes() {
        let mut settings = Settings::default();
        settings.records_dir = "D:/rec".into();
        settings.recorder_engine = RecorderEngine::Ffmpeg;
        settings.recorder_output_format = RecorderOutputFormat::Mkv;
        settings.recorder_segment_mode = RecorderSegmentMode::Time;
        settings.recorder_segment_minutes = 120;
        settings.recorder_quality = 10_000;
        settings.recorder_only_audio = false;
        settings.recorder_danmaku_chat = false;
        settings.recorder_save_cover = false;
        settings.recorder_quality_retry = 0;
        settings.recorder_record_retry_immediately = true;
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        let snapshot = AttemptConfigSnapshot::from_effective(&effective);
        assert_eq!(snapshot.engine, RecorderEngine::Ffmpeg);
        assert_eq!(snapshot.records_dir, "D:/rec");
        assert_eq!(snapshot.output_format, RecorderOutputFormat::Mkv);
        assert_eq!(snapshot.segment_mode, RecorderSegmentMode::Time);
        assert_eq!(snapshot.segment_minutes, 120);
        assert_eq!(snapshot.quality, 10_000);
        assert!(!snapshot.only_audio);
        assert!(!snapshot.danmaku_enabled);
        assert_eq!(
            snapshot.summary(),
            "配置快照：FFmpeg · MKV · 按时间 120 分钟 · 画质 10000 · 仅音频否 · 弹幕否 · 保存到 D:/rec · 录制账户 匿名"
        );

        // Optional details are appended only when they differ from the common
        // case, keeping the base line stable for the attempts tab.
        let mut detailed = snapshot.clone();
        detailed.save_cover = true;
        detailed.only_audio = true;
        detailed.danmaku_options.chat = true;
        detailed.danmaku_enabled = detailed.danmaku_options.has_content();
        detailed.quality_retry = 3;
        detailed.record_retry_immediately = false;
        detailed.custom_host = "cdn.example".into();
        detailed.output_format = RecorderOutputFormat::Auto;
        detailed.segment_mode = RecorderSegmentMode::Size;
        detailed.segment_size_mb = 2048;
        let summary = detailed.summary();
        assert!(summary.starts_with(
            "配置快照：FFmpeg · 自动容器 · 按大小 2048 MiB · 画质 10000 · 仅音频是 · 弹幕是 · 保存到 D:/rec · 保存封面 · 录制账户 匿名"
        ), "{summary}");
        assert!(summary.contains("保存封面"), "{summary}");
        assert!(summary.contains("取流重试 3 次"), "{summary}");
        assert!(summary.contains("结束后不立即重试"), "{summary}");
        assert!(summary.contains("自定义 CDN cdn.example"), "{summary}");
    }

    #[test]
    fn recording_account_tri_state_resolves_global_anonymous_and_account_with_source() {
        let mut settings = sample_settings();
        settings.recording_account_id = "  acct-global  ".into();

        // None = inherit the global selector; resolution trims it.
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(
            effective.recording_account,
            Resolved::new("acct-global".to_string(), ConfigSource::Global)
        );

        // Explicit anonymous overrides a non-empty global selection.
        let anonymous = RoomOverrides {
            recording_account: Some(RecordingAccountSelection::Anonymous),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &anonymous).unwrap();
        assert_eq!(
            effective.recording_account,
            Resolved::new(String::new(), ConfigSource::Room)
        );

        // Explicit account wins and is trimmed; source is the room layer.
        let account = RoomOverrides {
            recording_account: Some(RecordingAccountSelection::Account("  acct-room  ".into())),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &account).unwrap();
        assert_eq!(
            effective.recording_account,
            Resolved::new("acct-room".to_string(), ConfigSource::Room)
        );

        // The global anonymous default is inherited when the room has no override.
        settings.recording_account_id.clear();
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        assert_eq!(
            effective.recording_account,
            Resolved::new(String::new(), ConfigSource::Global)
        );
    }

    #[test]
    fn invalid_room_recording_account_ids_are_rejected_by_resolution() {
        let settings = sample_settings();
        for invalid in [
            String::new(),
            "   ".to_string(),
            "bad\u{0007}id".to_string(),
            "line\nbreak".to_string(),
            "x".repeat(MAX_RECORDING_ACCOUNT_ID_CHARS + 1),
        ] {
            let errors = errors_for(&settings, |overrides| {
                overrides.recording_account =
                    Some(RecordingAccountSelection::Account(invalid.clone()));
            });
            assert!(
                fields(&errors).contains(&"recording_account"),
                "id {invalid:?} must be rejected: {errors:?}"
            );
        }

        // At the limit (and padded) is accepted and stored trimmed.
        let at_limit = format!("  {}  ", "x".repeat(MAX_RECORDING_ACCOUNT_ID_CHARS));
        let overrides = RoomOverrides {
            recording_account: Some(RecordingAccountSelection::Account(at_limit)),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &overrides).unwrap();
        assert_eq!(
            effective.recording_account.value.chars().count(),
            MAX_RECORDING_ACCOUNT_ID_CHARS
        );

        // Reusable validation also rejects an invalid resolved string.
        let mut effective =
            EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
        effective.recording_account.value = "bad\u{0007}id".into();
        let errors = effective.validate().unwrap_err();
        assert!(fields(&errors).contains(&"recording_account"), "{errors:?}");
    }

    #[test]
    fn recording_account_override_json_is_tri_state_and_old_json_inherits() {
        let inherited: RoomOverrides = serde_json::from_str("{}").unwrap();
        assert_eq!(inherited.recording_account, None);
        let explicit_null: RoomOverrides =
            serde_json::from_str(r#"{"recording_account":null}"#).unwrap();
        assert_eq!(explicit_null.recording_account, None);
        let anonymous: RoomOverrides =
            serde_json::from_str(r#"{"recording_account":"anonymous"}"#).unwrap();
        assert_eq!(
            anonymous.recording_account,
            Some(RecordingAccountSelection::Anonymous)
        );
        let account: RoomOverrides =
            serde_json::from_str(r#"{"recording_account":{"account":"acct-1"}}"#).unwrap();
        assert_eq!(
            account.recording_account,
            Some(RecordingAccountSelection::Account("acct-1".into()))
        );
        // A bare string is not an account; unknown shapes are rejected.
        assert!(serde_json::from_str::<RoomOverrides>(r#"{"recording_account":"acct-1"}"#).is_err());
        assert!(
            serde_json::from_str::<RoomOverrides>(r#"{"recording_account":{"unknown":"x"}}"#)
                .is_err()
        );
        let round: RoomOverrides =
            serde_json::from_str(&serde_json::to_string(&account).unwrap()).unwrap();
        assert_eq!(round, account);
        assert_eq!(
            serde_json::to_value(&account).unwrap()["recording_account"],
            serde_json::json!({"account": "acct-1"})
        );
        assert_eq!(
            serde_json::to_value(&anonymous).unwrap()["recording_account"],
            serde_json::json!("anonymous")
        );
        let mut explicit = RoomOverrides::default();
        explicit.recording_account = Some(RecordingAccountSelection::Account("acct-x".into()));
        assert_eq!(
            serde_json::to_value(&explicit).unwrap()["recording_account"],
            serde_json::json!({"account": "acct-x"})
        );
        // Unset stays omitted (old JSON shape).
        assert_eq!(
            serde_json::to_value(&RoomOverrides::default()).unwrap(),
            serde_json::json!({})
        );
    }

    #[test]
    fn attempt_snapshot_freezes_the_resolved_recording_account_and_reads_old_json_as_anonymous() {
        let mut settings = sample_settings();
        settings.recording_account_id = "acct-global".into();
        let overrides = RoomOverrides {
            recording_account: Some(RecordingAccountSelection::Account("acct-room".into())),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &overrides).unwrap();
        let snapshot = AttemptConfigSnapshot::from_effective(&effective);
        assert_eq!(snapshot.recording_account, "acct-room");
        let summary = snapshot.summary();
        assert!(summary.contains("录制账户 acct-room"), "{summary}");
        // The frozen snapshot does not follow later settings changes.
        settings.recording_account_id = "acct-other".into();
        assert_eq!(snapshot.recording_account, "acct-room");
        let round: AttemptConfigSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert_eq!(round.recording_account, "acct-room");

        // Explicit room anonymous freezes as the empty (anonymous) selection.
        let anonymous = RoomOverrides {
            recording_account: Some(RecordingAccountSelection::Anonymous),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &anonymous).unwrap();
        let anonymous_snapshot = AttemptConfigSnapshot::from_effective(&effective);
        assert_eq!(anonymous_snapshot.recording_account, "");
        assert!(
            anonymous_snapshot.summary().contains("录制账户 匿名"),
            "{}",
            anonymous_snapshot.summary()
        );

        // Default snapshot mirrors the default (empty) global selector.
        assert_eq!(AttemptConfigSnapshot::default().recording_account, "");
        // Old snapshots written before Phase 2a lack the field: they load as
        // the empty (anonymous) selection, the default global semantics.
        // Snapshots are historical evidence only and never drive a lease.
        let old: AttemptConfigSnapshot =
            serde_json::from_str(r#"{"quality":8000,"danmaku_enabled":true}"#).unwrap();
        assert_eq!(old.recording_account, "");
        assert!(old.summary().contains("弹幕是"));
        assert!(old.summary().contains("录制账户 匿名"));
    }
}
