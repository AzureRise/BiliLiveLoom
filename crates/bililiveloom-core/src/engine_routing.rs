//! Per-room engine routing and fallback policy.
//!
//! A room's engine preference resolves through [`crate::recording::EffectiveConfig`]:
//! the room override wins and otherwise the global `Settings::recorder_engine`
//! applies. The supervisor treats that preference as a request, not a
//! guarantee. When the preferred engine cannot satisfy the request or fails
//! while the room is still live, the supervisor may start FFmpeg once for the
//! same fault chain. Explicit FFmpeg rooms never fall back again, and repairs
//! never use this path.

use crate::engine;
use crate::models::{RecorderEngine, RecorderOutputFormat, Settings};
use crate::recording::{EffectiveConfig, RoomOverrides};

pub(crate) fn short_label(engine: RecorderEngine) -> &'static str {
    match engine {
        RecorderEngine::Ffmpeg => "FFmpeg",
        RecorderEngine::Mesio => "mesio",
        RecorderEngine::BililiveFlv => "录播姬 FLV",
    }
}

/// Effective engine for a room: room override, then the global default. An
/// invalid configuration resolves to the global default here; the start path
/// reports the detailed validation error before using the value.
pub(crate) fn effective_engine(settings: &Settings, overrides: &RoomOverrides) -> RecorderEngine {
    EffectiveConfig::resolve(settings, overrides)
        .map(|config| config.engine.value)
        .unwrap_or(settings.recorder_engine)
}

/// Why a preferred engine was replaced by FFmpeg. `code` is a stable
/// machine-readable trigger stored in the attempt's `fallback_reason`; the
/// message is the user-visible detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FallbackReason {
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

impl FallbackReason {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into() }
    }

    pub(crate) fn text(&self) -> String {
        format!("{}: {}", self.code, self.message)
    }
}

/// Capability reasons that are knowable before fetching the play-info.
pub(crate) fn capability_reason(
    engine: RecorderEngine,
    output_format: RecorderOutputFormat,
    only_audio: bool,
) -> Option<FallbackReason> {
    // "flv" satisfies the FLV-source constraint, so this checks the requested
    // output container and audio-only mode. The source check happens after the
    // stream is selected.
    if let Err(incompat) = engine::check_compatibility(engine, output_format, "flv", only_audio) {
        return Some(FallbackReason::new(incompat.reason.as_str(), incompat.message()));
    }
    // Transitional process CLI nuance: engine.rs advertises audio-only for the
    // future embedded Bililive library, but the renmu123 fork `downloader` CLI
    // has no audio-only mode. Keep the CLI honest until the embedded engine
    // replaces it.
    if only_audio && engine == RecorderEngine::BililiveFlv {
        return Some(FallbackReason::new(
            "only_audio",
            format!("{} 进程 CLI 当前不支持仅录制音频", short_label(engine)),
        ));
    }
    None
}

/// Capability reasons that depend on the selected stream source format.
pub(crate) fn source_reason(
    engine: RecorderEngine,
    output_format: RecorderOutputFormat,
    source_format: &str,
    only_audio: bool,
) -> Option<FallbackReason> {
    if let Err(incompat) =
        engine::check_compatibility(engine, output_format, source_format, only_audio)
    {
        return Some(FallbackReason::new(incompat.reason.as_str(), incompat.message()));
    }
    if only_audio && engine == RecorderEngine::BililiveFlv {
        return Some(FallbackReason::new(
            "only_audio",
            format!("{} 进程 CLI 当前不支持仅录制音频", short_label(engine)),
        ));
    }
    None
}

/// Runtime fallback eligibility after the preferred process ended. Pure so the
/// policy can be tested without processes:
/// - no fallback after a user stop, shutdown, or when the room is offline;
/// - no fallback once already on FFmpeg or after a fallback in this fault chain;
/// - zero-byte exits are failures while the room is still live;
/// - an abnormal (non-zero) exit with usable output while the room is still
///   live is a mid-run failure; clean exits with usable output are normal ends
///   and the valid output is kept on its attempt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn runtime_reason(
    preferred: RecorderEngine,
    actual: RecorderEngine,
    output_bytes: u64,
    exit_success: bool,
    live: bool,
    user_stopped: bool,
    shutting_down: bool,
    fallback_already_used: bool,
) -> Option<FallbackReason> {
    if fallback_already_used || user_stopped || shutting_down || !live {
        return None;
    }
    if actual != preferred {
        return None;
    }
    engine::fallback_engine(preferred)?;
    if output_bytes == 0 {
        Some(FallbackReason::new(
            "exited_without_media",
            format!("{} 未生成有效录制文件，直播间仍在直播", short_label(actual)),
        ))
    } else if exit_success {
        None
    } else {
        Some(FallbackReason::new(
            "exited_while_live",
            format!("{} 在直播间仍在直播时异常退出（已生成可用输出）", short_label(actual)),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::ConfigSource;

    #[test]
    fn capability_reasons_cover_format_audio_and_transitional_cli() {
        assert_eq!(
            capability_reason(RecorderEngine::Mesio, RecorderOutputFormat::Mp4, false)
                .unwrap()
                .code,
            "output_format"
        );
        assert_eq!(
            capability_reason(RecorderEngine::Mesio, RecorderOutputFormat::Auto, true)
                .unwrap()
                .code,
            "only_audio"
        );
        assert_eq!(
            capability_reason(RecorderEngine::BililiveFlv, RecorderOutputFormat::Flv, true)
                .unwrap()
                .code,
            "only_audio"
        );
        assert!(capability_reason(RecorderEngine::BililiveFlv, RecorderOutputFormat::Flv, false).is_none());
        assert!(capability_reason(RecorderEngine::Ffmpeg, RecorderOutputFormat::Mp4, true).is_none());
    }

    #[test]
    fn source_reasons_follow_the_selected_stream_format() {
        assert_eq!(
            source_reason(RecorderEngine::BililiveFlv, RecorderOutputFormat::Auto, "ts", false)
                .unwrap()
                .code,
            "source_format"
        );
        assert_eq!(
            source_reason(RecorderEngine::Mesio, RecorderOutputFormat::Auto, "fmp4", false)
                .unwrap()
                .code,
            "source_format"
        );
        assert!(source_reason(RecorderEngine::BililiveFlv, RecorderOutputFormat::Auto, "flv", false).is_none());
        assert!(source_reason(RecorderEngine::Ffmpeg, RecorderOutputFormat::Mp4, "fmp4", true).is_none());
    }

    #[test]
    fn runtime_fallback_is_one_shot_and_respects_stops_offline_and_valid_normal_end() {
        // Preferred engine exited with no data while the room is still live.
        assert_eq!(
            runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 0, false, true, false, false, false)
                .unwrap()
                .code,
            "exited_without_media"
        );
        // Valid output is kept, but an abnormal mid-run exit while still live
        // still falls back once; a clean exit with usable output is normal.
        assert_eq!(
            runtime_reason(RecorderEngine::BililiveFlv, RecorderEngine::BililiveFlv, 4096, false, true, false, false, false)
                .unwrap()
                .code,
            "exited_while_live"
        );
        assert!(runtime_reason(RecorderEngine::BililiveFlv, RecorderEngine::BililiveFlv, 4096, true, true, false, false, false).is_none());
        // A normal end when offline is not a failure.
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 4096, true, false, false, false, false).is_none());
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 0, false, false, false, false, false).is_none());
        // User stop and shutdown never fall back.
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 0, false, true, true, false, false).is_none());
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 0, false, true, false, true, false).is_none());
        // Already used, already on FFmpeg, or explicit FFmpeg never falls back.
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 0, false, true, false, false, true).is_none());
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Ffmpeg, 0, false, true, false, false, false).is_none());
        assert!(runtime_reason(RecorderEngine::Ffmpeg, RecorderEngine::Ffmpeg, 0, false, true, false, false, false).is_none());
        assert!(runtime_reason(RecorderEngine::Mesio, RecorderEngine::Mesio, 4096, true, false, false, false, false).is_none());
    }

    #[test]
    fn effective_engine_prefers_room_override_and_falls_back_to_global() {
        let mut settings = Settings::for_dir(std::path::Path::new("C:/blt-engine-routing-test"));
        settings.recorder_engine = RecorderEngine::Mesio;
        let inherited = effective_engine(&settings, &RoomOverrides::default());
        assert_eq!(inherited, RecorderEngine::Mesio);
        let overridden = RoomOverrides { engine: Some(RecorderEngine::BililiveFlv), ..Default::default() };
        assert_eq!(effective_engine(&settings, &overridden), RecorderEngine::BililiveFlv);
        let config = EffectiveConfig::resolve(&settings, &overridden).unwrap();
        assert_eq!(config.engine, crate::recording::Resolved::new(RecorderEngine::BililiveFlv, ConfigSource::Room));
    }
}
