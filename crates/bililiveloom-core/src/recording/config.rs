//! Per-room recording configuration with field-level inheritance.
//!
//! Resolution order (lowest to highest precedence):
//! 1. `global`   - the existing flat [`Settings`] fields,
//! 2. `platform` - Bilibili-specific defaults already present in `Settings`
//!                 (`bili_monitor_interval_secs`, `bili_recorder_max_concurrent`,
//!                 `bili_recorder_wait_ms`; `0` still means "inherit global"),
//! 3. `room`     - [`RoomOverrides`]. Here only `None` means inherit: an
//!                 explicit `Some(false)` or `Some(0)` is a real override.
//!
//! Every resolved value carries the layer it came from so the UI can show
//! "inherited from ..." without re-implementing the merge.

use serde::{Deserialize, Serialize};

use super::model::{EngineKind, Room};
use crate::models::{RecorderStreamCodec, RecorderStreamFormat, Settings};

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

/// Per-room overrides for FFmpeg-relevant recording settings.
///
/// Every field is optional and defaults to `None` ("inherit"). The fields map
/// to the existing `Settings` fields named in their docs. BililiveRecorder-only
/// knobs (`recorder_record_mode`, FLV repair switches, ...) and danmaku options
/// are intentionally not part of this first layer.
///
/// Serialization skips unset fields, so `{}` is a valid, fully-inheriting
/// override object and explicit `null` is treated as inherit as well.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomOverrides {
    /// Engine pinned for this room; `None` inherits the global engine.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<EngineKind>,
    /// Output root. Maps to `Settings::records_dir`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records_dir: Option<String>,
    /// Preferred source quality qn. Maps to `Settings::recorder_quality`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<u32>,
    /// Stream protocol/format preference. Maps to `Settings::recorder_stream_format`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_format: Option<RecorderStreamFormat>,
    /// Stream codec preference. Maps to `Settings::recorder_stream_codec`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_codec: Option<RecorderStreamCodec>,
    /// File name template. Maps to `Settings::recorder_name_rule`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name_rule: Option<String>,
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
    /// `bili_monitor_interval_secs`). `Some(0)` is honored as an override here;
    /// range validation belongs to the caller.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitor_interval_secs: Option<u64>,
}

/// Fully resolved FFmpeg-relevant recording configuration for one room.
///
/// `max_concurrent` and `wait_ms` are pool-level scheduler knobs; they have no
/// room layer and therefore only ever report `Global` or `Platform`.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveConfig {
    pub engine: Resolved<EngineKind>,
    pub records_dir: Resolved<String>,
    pub quality: Resolved<u32>,
    pub stream_format: Resolved<RecorderStreamFormat>,
    pub stream_codec: Resolved<RecorderStreamCodec>,
    pub name_rule: Resolved<String>,
    pub save_cover: Resolved<bool>,
    pub quality_retry: Resolved<u32>,
    pub record_retry_immediately: Resolved<bool>,
    pub only_audio: Resolved<bool>,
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

impl EffectiveConfig {
    /// Resolve the effective configuration for a room.
    ///
    /// Platform defaults are read from the three existing Bilibili override
    /// fields on `Settings`; their existing "zero means inherit" convention is
    /// preserved. Room overrides use strict `Option` semantics (only `None`
    /// inherits).
    pub fn resolve(settings: &Settings, overrides: &RoomOverrides) -> Self {
        let platform_monitor = (settings.bili_monitor_interval_secs >= 1)
            .then_some(settings.bili_monitor_interval_secs);
        let platform_max_concurrent = (settings.bili_recorder_max_concurrent >= 1)
            .then_some(settings.bili_recorder_max_concurrent);
        let platform_wait_ms =
            (settings.bili_recorder_wait_ms >= 1).then_some(settings.bili_recorder_wait_ms);

        Self {
            engine: pick(
                EngineKind::from(settings.recorder_engine),
                None,
                overrides.engine,
            ),
            records_dir: pick(
                settings.records_dir.clone(),
                None,
                overrides.records_dir.clone(),
            ),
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
            name_rule: pick(
                settings.recorder_name_rule.clone(),
                None,
                overrides.name_rule.clone(),
            ),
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
            custom_host: pick(
                settings.recorder_custom_host.clone(),
                None,
                overrides.custom_host.clone(),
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
}

/// Resolve the effective configuration for a room.
pub fn resolve_effective_config(
    settings: &Settings,
    overrides: &RoomOverrides,
) -> EffectiveConfig {
    EffectiveConfig::resolve(settings, overrides)
}

impl Room {
    /// Resolve this room's effective recording configuration.
    pub fn effective_config(&self, settings: &Settings) -> EffectiveConfig {
        EffectiveConfig::resolve(settings, &self.overrides)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RecorderEngine;
    use chrono::{DateTime, Utc};

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    fn sample_settings() -> Settings {
        let mut settings = Settings::default();
        settings.recorder_engine = RecorderEngine::Ffmpeg;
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

    #[test]
    fn room_overrides_win_per_field_and_explicit_values_do_not_inherit() {
        let settings = sample_settings();
        let overrides = RoomOverrides {
            engine: Some(EngineKind::Mesio),
            records_dir: Some("E:/room-rec".into()),
            quality: Some(25_000),
            stream_format: Some(RecorderStreamFormat::Fmp4Only),
            stream_codec: Some(RecorderStreamCodec::HevcOnly),
            name_rule: None,
            save_cover: Some(true),
            quality_retry: Some(0),
            record_retry_immediately: Some(false),
            only_audio: Some(false),
            custom_host: Some(String::new()),
            title_keywords: Some(String::new()),
            handle_time_start: None,
            handle_time_end: None,
            monitor_interval_secs: Some(0),
        };

        let effective = EffectiveConfig::resolve(&settings, &overrides);

        // Overridden fields: value and source both come from the room.
        assert_eq!(
            effective.engine,
            Resolved::new(EngineKind::Mesio, ConfigSource::Room)
        );
        assert_eq!(
            effective.records_dir,
            Resolved::new("E:/room-rec".into(), ConfigSource::Room)
        );
        assert_eq!(
            effective.quality,
            Resolved::new(25_000, ConfigSource::Room)
        );
        assert_eq!(
            effective.stream_format,
            Resolved::new(RecorderStreamFormat::Fmp4Only, ConfigSource::Room)
        );
        assert_eq!(
            effective.stream_codec,
            Resolved::new(RecorderStreamCodec::HevcOnly, ConfigSource::Room)
        );
        assert_eq!(
            effective.save_cover,
            Resolved::new(true, ConfigSource::Room)
        );

        // Explicit false and zero must override global true / non-zero values.
        assert_eq!(
            effective.quality_retry,
            Resolved::new(0, ConfigSource::Room)
        );
        assert_eq!(
            effective.record_retry_immediately,
            Resolved::new(false, ConfigSource::Room)
        );
        assert_eq!(
            effective.only_audio,
            Resolved::new(false, ConfigSource::Room)
        );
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
            Resolved::new(0, ConfigSource::Room)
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
        assert_eq!(
            effective.wait_ms,
            Resolved::new(250, ConfigSource::Platform)
        );
    }

    #[test]
    fn empty_room_overrides_inherit_platform_then_global() {
        let settings = sample_settings();
        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default());

        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(15, ConfigSource::Platform)
        );
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(2, ConfigSource::Platform)
        );
        assert_eq!(
            effective.wait_ms,
            Resolved::new(250, ConfigSource::Platform)
        );

        assert_eq!(
            effective.engine,
            Resolved::new(EngineKind::Ffmpeg, ConfigSource::Global)
        );
        assert_eq!(
            effective.records_dir,
            Resolved::new("D:/rec".to_string(), ConfigSource::Global)
        );
        assert_eq!(
            effective.quality,
            Resolved::new(10_000, ConfigSource::Global)
        );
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
        assert_eq!(
            effective.save_cover,
            Resolved::new(false, ConfigSource::Global)
        );
        assert_eq!(
            effective.quality_retry,
            Resolved::new(3, ConfigSource::Global)
        );
        assert_eq!(
            effective.record_retry_immediately,
            Resolved::new(true, ConfigSource::Global)
        );
        assert_eq!(
            effective.only_audio,
            Resolved::new(true, ConfigSource::Global)
        );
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

        let effective = EffectiveConfig::resolve(&settings, &RoomOverrides::default());
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(30, ConfigSource::Global)
        );
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(3, ConfigSource::Global)
        );
        assert_eq!(
            effective.wait_ms,
            Resolved::new(500, ConfigSource::Global)
        );
    }

    #[test]
    fn room_layer_beats_platform_and_global() {
        let settings = sample_settings();
        let overrides = RoomOverrides {
            monitor_interval_secs: Some(45),
            ..RoomOverrides::default()
        };
        let effective = EffectiveConfig::resolve(&settings, &overrides);
        assert_eq!(
            effective.monitor_interval_secs,
            Resolved::new(45, ConfigSource::Room)
        );
        // Unrelated fields still return their own layer.
        assert_eq!(
            effective.max_concurrent,
            Resolved::new(2, ConfigSource::Platform)
        );
        assert_eq!(
            effective.quality,
            Resolved::new(10_000, ConfigSource::Global)
        );
    }

    #[test]
    fn room_uses_the_room_override_layer_bound_to_the_settings() {
        let settings = sample_settings();
        let mut room = Room::new(5440, true, at(0));
        room.overrides.quality = Some(400);
        let effective = room.effective_config(&settings);
        assert_eq!(effective.quality, Resolved::new(400, ConfigSource::Room));
        assert_eq!(effective.quality, EffectiveConfig::resolve(&settings, &room.overrides).quality);
        assert_eq!(
            resolve_effective_config(&settings, &room.overrides),
            effective
        );
    }

    #[test]
    fn overrides_json_omits_unset_fields_and_reads_explicit_values() {
        let parsed: RoomOverrides =
            serde_json::from_str(r#"{"only_audio":false,"quality_retry":0,"engine":"mesio"}"#)
                .unwrap();
        assert_eq!(parsed.only_audio, Some(false));
        assert_eq!(parsed.quality_retry, Some(0));
        assert_eq!(parsed.engine, Some(EngineKind::Mesio));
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
            serde_json::from_str(r#"{"only_audio":null,"engine":null}"#).unwrap();
        assert_eq!(explicit_nulls, RoomOverrides::default());
        assert_eq!(serde_json::to_value(&empty).unwrap(), serde_json::json!({}));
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
    fn source_layer_names_are_stable() {
        assert_eq!(ConfigSource::Global.as_str(), "global");
        assert_eq!(ConfigSource::Platform.as_str(), "platform");
        assert_eq!(ConfigSource::Room.as_str(), "room");
        assert_eq!(
            serde_json::to_value(ConfigSource::Platform).unwrap(),
            serde_json::json!("platform")
        );
    }
}
