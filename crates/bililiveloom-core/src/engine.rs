//! Recording-engine capability matrix and fallback decisions.
//!
//! The engine selected for a room is a preference, not a guarantee: a room may
//! ask for MP4 or audio-only while mesio/Bililive only produce FLV. Those
//! requests are resolved centrally here so the supervisor, settings UI and
//! diagnostics agree on what each engine can do. Selecting an unsupported
//! combination is not an error for the room: the supervisor tries the
//! preferred engine and, if needed, the single FFmpeg fallback described by
//! [`fallback_engine`]. An explicit FFmpeg choice never falls back to another
//! engine.

use crate::models::{
    RecorderEngine, RecorderOutputFormat, RecorderSegmentMode,
};

/// Containers an engine can produce when the user asked for an explicit target.
/// `Auto` is always accepted and follows the source container (except engines
/// whose only output is FLV).
pub const FFMPEG_FORMATS: &[RecorderOutputFormat] = &[
    RecorderOutputFormat::Flv,
    RecorderOutputFormat::Ts,
    RecorderOutputFormat::Mkv,
    RecorderOutputFormat::Mp4,
];
pub const FLV_FORMATS: &[RecorderOutputFormat] = &[RecorderOutputFormat::Flv];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineCapabilities {
    /// Explicit target formats supported by this engine.
    pub output_formats: &'static [RecorderOutputFormat],
    /// The engine can produce audio-only output.
    pub only_audio: bool,
    /// The engine only accepts an FLV source stream (mesio and the embedded
    /// BililiveRecorder engine); FFmpeg accepts FLV/HLS/fMP4 sources.
    pub flv_source_only: bool,
    /// FLV repair can run through this engine.
    pub flv_repair: bool,
    /// The engine runs inside this process (no separate executable).
    pub in_process: bool,
    /// The engine can split an active recording on demand.
    pub manual_cut: bool,
    /// The engine can rotate outputs by elapsed time.
    pub time_segmentation: bool,
    /// The engine can rotate outputs by file size.
    pub size_segmentation: bool,
}

impl EngineCapabilities {
    pub fn supports_segment_mode(self, mode: RecorderSegmentMode) -> bool {
        match mode {
            RecorderSegmentMode::Off => true,
            RecorderSegmentMode::Time => self.time_segmentation,
            RecorderSegmentMode::Size => self.size_segmentation,
        }
    }
}

pub fn capabilities(engine: RecorderEngine) -> EngineCapabilities {
    match engine {
        RecorderEngine::Ffmpeg => EngineCapabilities {
            output_formats: FFMPEG_FORMATS,
            only_audio: true,
            flv_source_only: false,
            flv_repair: false,
            in_process: false,
            manual_cut: false,
            time_segmentation: true,
            // Host FLV-pipe splitter at keyframes, with per-part remux for
            // non-FLV containers.
            size_segmentation: true,
        },
        RecorderEngine::Mesio => EngineCapabilities {
            output_formats: FLV_FORMATS,
            only_audio: false,
            flv_source_only: true,
            flv_repair: true,
            in_process: false,
            manual_cut: false,
            time_segmentation: true,
            // mesio streams repaired FLV to `-O stdout`; the same host
            // splitter produces the size-limited FLV parts.
            size_segmentation: true,
        },
        RecorderEngine::BililiveFlv => EngineCapabilities {
            output_formats: FLV_FORMATS,
            // The embedded engine applies upstream's audio-only FLV rule.
            only_audio: true,
            flv_source_only: true,
            flv_repair: true,
            // The BililiveRecorder FLV engine is loaded and hosted in-process.
            in_process: true,
            manual_cut: true,
            time_segmentation: true,
            size_segmentation: true,
        },
    }
}

/// Why the preferred engine cannot satisfy a room's request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IncompatibilityReason {
    OutputFormat,
    OnlyAudio,
    SourceFormat,
}

impl IncompatibilityReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OutputFormat => "output_format",
            Self::OnlyAudio => "only_audio",
            Self::SourceFormat => "source_format",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Incompatibility {
    pub engine: RecorderEngine,
    pub requested: RecorderOutputFormat,
    pub source_format: &'static str,
    pub only_audio: bool,
    pub reason: IncompatibilityReason,
}

impl Incompatibility {
    pub fn message(self) -> String {
        let label = self.engine.label();
        match self.reason {
            IncompatibilityReason::OutputFormat => format!(
                "{label} 不支持输出 {} 容器",
                self.requested.label()
            ),
            IncompatibilityReason::OnlyAudio => {
                format!("{label} 不支持仅录制音频")
            }
            IncompatibilityReason::SourceFormat => format!(
                "{label} 当前只支持 FLV 直播源，但解析到的是 {}",
                self.source_format
            ),
        }
    }
}

/// Validate the preferred engine against the request. Returns the first
/// (deterministic) incompatibility; a fallback, if configured, covers all of
/// them because it runs FFmpeg.
pub fn check_compatibility(
    engine: RecorderEngine,
    requested: RecorderOutputFormat,
    source_format: &str,
    only_audio: bool,
) -> Result<(), Incompatibility> {
    let caps = capabilities(engine);
    let make = |reason| Incompatibility {
        engine,
        requested,
        source_format: source_extension(source_format),
        only_audio,
        reason,
    };
    if requested != RecorderOutputFormat::Auto && !caps.output_formats.contains(&requested) {
        return Err(make(IncompatibilityReason::OutputFormat));
    }
    if only_audio && !caps.only_audio {
        return Err(make(IncompatibilityReason::OnlyAudio));
    }
    if caps.flv_source_only && source_format != "flv" {
        return Err(make(IncompatibilityReason::SourceFormat));
    }
    Ok(())
}

/// The extension an engine writes for the request. `Auto` follows the source
/// for FFmpeg; FLV-only engines always write FLV regardless of source metadata.
pub fn output_extension(
    engine: RecorderEngine,
    requested: RecorderOutputFormat,
    source_format: &str,
) -> Result<&'static str, Incompatibility> {
    check_compatibility(engine, requested, source_format, false)?;
    Ok(match requested {
        RecorderOutputFormat::Auto => match engine {
            RecorderEngine::Ffmpeg => source_extension(source_format),
            _ => "flv",
        },
        RecorderOutputFormat::Flv => "flv",
        RecorderOutputFormat::Ts => "ts",
        RecorderOutputFormat::Mkv => "mkv",
        RecorderOutputFormat::Mp4 => "mp4",
    })
}

/// Bilibili play-info format names mapped to file extensions.
pub fn source_extension(source_format: &str) -> &'static str {
    match source_format {
        "flv" => "flv",
        "ts" => "ts",
        "fmp4" => "mp4",
        // Keep unknown protocol payloads on the same default as the FFmpeg
        // command layer (HLS/fMP4-like -> mp4), never silently as FLV.
        _ => "mp4",
    }
}

/// The only fallback target for an unavailable/unsupported engine. FFmpeg is
/// the last resort and never falls back again. Repair is a separate task and
/// never uses this path.
pub fn fallback_engine(preferred: RecorderEngine) -> Option<RecorderEngine> {
    (preferred != RecorderEngine::Ffmpeg).then_some(RecorderEngine::Ffmpeg)
}

/// Tracks one fallback allowance per fault chain (a live session, or the
/// current attempt before a session exists). The supervisor supplies the key;
/// a fallback that also fails must not start another fallback loop.
#[derive(Debug, Default)]
pub struct FallbackTracker {
    used: std::collections::HashSet<String>,
}

impl FallbackTracker {
    /// Consume the single fallback slot for `key`. Returns true only the first
    /// time, including after concurrent callers race.
    pub fn consume(&mut self, key: impl Into<String>) -> bool {
        self.used.insert(key.into())
    }

    pub fn finish(&mut self, key: &str) {
        self.used.remove(key);
    }

    pub fn is_used(&self, key: &str) -> bool {
        self.used.contains(key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_matrix_matches_the_supported_product_scope() {
        let ffmpeg = capabilities(RecorderEngine::Ffmpeg);
        for format in [
            RecorderOutputFormat::Flv,
            RecorderOutputFormat::Ts,
            RecorderOutputFormat::Mkv,
            RecorderOutputFormat::Mp4,
        ] {
            assert!(ffmpeg.output_formats.contains(&format));
        }
        assert!(ffmpeg.only_audio);
        assert!(!ffmpeg.flv_source_only);
        assert!(!ffmpeg.manual_cut);
        assert!(ffmpeg.time_segmentation);
        assert!(ffmpeg.size_segmentation);

        let mesio = capabilities(RecorderEngine::Mesio);
        assert_eq!(mesio.output_formats, FLV_FORMATS);
        assert!(!mesio.only_audio);
        assert!(mesio.flv_source_only);
        assert!(!mesio.manual_cut);
        assert!(mesio.time_segmentation);
        assert!(mesio.size_segmentation);

        let bililive = capabilities(RecorderEngine::BililiveFlv);
        assert_eq!(bililive.output_formats, FLV_FORMATS);
        assert!(bililive.only_audio);
        assert!(bililive.flv_source_only);
        assert!(bililive.manual_cut);
        assert!(bililive.time_segmentation);
        assert!(bililive.size_segmentation);
        assert!(bililive.supports_segment_mode(RecorderSegmentMode::Size));
    }

    #[test]
    fn unsupported_requests_are_reported_per_reason() {
        assert_eq!(
            check_compatibility(
                RecorderEngine::Mesio,
                RecorderOutputFormat::Mp4,
                "flv",
                false
            )
            .unwrap_err()
            .reason,
            IncompatibilityReason::OutputFormat
        );
        assert_eq!(
            check_compatibility(
                RecorderEngine::BililiveFlv,
                RecorderOutputFormat::Flv,
                "ts",
                false
            )
            .unwrap_err()
            .reason,
            IncompatibilityReason::SourceFormat
        );
        assert_eq!(
            check_compatibility(
                RecorderEngine::Mesio,
                RecorderOutputFormat::Auto,
                "fmp4",
                false
            )
            .unwrap_err()
            .reason,
            IncompatibilityReason::SourceFormat
        );
        // FFmpeg handles all three requests.
        assert!(check_compatibility(
            RecorderEngine::Ffmpeg,
            RecorderOutputFormat::Mp4,
            "fmp4",
            true
        )
        .is_ok());
    }

    #[test]
    fn auto_follows_source_for_ffmpeg_and_is_flv_for_flv_only_engines() {
        assert_eq!(
            output_extension(RecorderEngine::Ffmpeg, RecorderOutputFormat::Auto, "ts").unwrap(),
            "ts"
        );
        assert_eq!(
            output_extension(RecorderEngine::Ffmpeg, RecorderOutputFormat::Auto, "fmp4").unwrap(),
            "mp4"
        );
        assert_eq!(
            output_extension(RecorderEngine::Mesio, RecorderOutputFormat::Auto, "flv").unwrap(),
            "flv"
        );
        assert!(output_extension(
            RecorderEngine::Mesio,
            RecorderOutputFormat::Ts,
            "flv"
        )
        .is_err());
    }

    #[test]
    fn only_non_ffmpeg_engines_fall_back_and_tracking_is_single_use() {
        assert_eq!(fallback_engine(RecorderEngine::Ffmpeg), None);
        assert_eq!(
            fallback_engine(RecorderEngine::Mesio),
            Some(RecorderEngine::Ffmpeg)
        );
        assert_eq!(
            fallback_engine(RecorderEngine::BililiveFlv),
            Some(RecorderEngine::Ffmpeg)
        );

        let mut tracker = FallbackTracker::default();
        assert!(tracker.consume("session-1"));
        assert!(!tracker.consume("session-1"));
        assert!(tracker.consume("session-2"));
        tracker.finish("session-1");
        assert!(tracker.consume("session-1"));
    }
}
