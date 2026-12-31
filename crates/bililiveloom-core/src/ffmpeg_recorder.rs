//! FFmpeg live-recording engine helpers: Bilibili play-info selection, argv
//! building, output-container/segment path prediction and safe file-name
//! rendering. The supervisor lives in backend.rs and owns process lifetime,
//! retries, output discovery/completion and recording-domain events.
//!
//! Command-layer contract:
//! - [`build_record_args_for_output`] builds `-c copy` args for an explicit
//!   target container or `Auto` (follows the source: `flv` → FLV, `ts` →
//!   MPEG-TS, anything else → MP4, matching [`recording_extension`]). Output is
//!   always a direct file, never a pipe.
//! - Single-file MP4 and MP4 segment parts use the fragmented flag set in
//!   [`MP4_LIVE_MOVFLAGS`] (for segments via `-segment_format_options`), so the
//!   muxer never needs a final seek. FLV, MPEG-TS and Matroska use their plain
//!   muxers.
//! - Time limits use FFmpeg's segment muxer with the deterministic template
//!   `<base>_part%03d.<ext>`, zero-based (FFmpeg's default start number). Use
//!   [`segment_output_path`] / [`segment_output_paths`] to predict parts; do not
//!   parse FFmpeg output. `-n` is passed, but the segment muxer does not honor
//!   it for part files: callers must reserve a base whose parts do not already
//!   exist ([`unique_segment_output_path`]).
//! - Size limits are not implemented by FFmpeg arguments either: `-fs` is not
//!   segmentation (it truncates the file and ends the process) and the segment
//!   muxer has no size option. [`build_size_split_args`] therefore builds the
//!   copy-recording prefix plus `-f flv -flvflags no_duration_filesize pipe:1`;
//!   the supervisor parses that FLV pipe with the host splitter and (for
//!   non-FLV targets) remuxes each closed part into the final container. The
//!   splitter threshold is measured on the intermediate FLV: it is
//!   keyframe-granular and not a hard cap on the final file.
//! - The fallible entry points reject before spawn: AV1 video into MPEG-TS
//!   (FFmpeg writes a private-data stream) and `only_audio` with an explicit
//!   target container. `only_audio` with `Auto` keeps the legacy behavior of
//!   following the source container.
//! - [`build_record_args`] and [`build_record_args_with_options`] are the
//!   infallible legacy entry points (Auto target, no segmentation). They
//!   delegate to the same argv builder but intentionally skip the new pre-spawn
//!   checks, so the supervisor should adopt the fallible API.

use crate::models::{
    RecorderOutputFormat, RecorderSegmentMode, RecorderStreamCodec, RecorderStreamFormat,
};
use chrono::{DateTime, Local};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const RECORD_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
pub const RECORD_REFERER: &str = "https://live.bilibili.com/";
/// Live-safe fragmented MP4 flags verified with FFmpeg n7.1.1 for direct files
/// and `-f segment` parts. `moov` is written up front and every keyframe starts
/// a `moof`+`mdat` fragment, so the muxer never needs a final seek. Do not use
/// `+faststart` for live output: it rewrites the file on clean close.
pub const MP4_LIVE_MOVFLAGS: &str = "+frag_keyframe+empty_moov+default_base_moof";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamChoice {
    pub url: String,
    pub protocol: String,
    /// flv / ts / fmp4
    pub format: String,
    /// avc / hevc / av1
    pub codec: String,
    pub qn: u32,
}

fn play_info_url(room_id: u32, qn: u32) -> String {
    format!(
        "https://api.live.bilibili.com/xlive/web-room/v2/index/getRoomPlayInfo?room_id={room_id}&qn={qn}&protocol=0,1&codec=0,1,2&format=0,1,2&only_audio=0"
    )
}

/// Fetch the public play-info payload (data object) for a room.
pub fn fetch_play_info(room_id: u32, qn: u32) -> Result<Value, String> {
    crate::bili_api::get_json_with_referer(&play_info_url(room_id, qn), RECORD_REFERER)
}

pub(crate) enum PlayInfoError {
    LoginExpired,
    Unavailable(String),
}

/// No caller-supplied origin, CDN host, URL or redirect can receive this header.
/// The agent and credential live only for this single request.
pub(crate) fn authenticated_play_info(
    room_id: u32,
    qn: u32,
    credential: &crate::recording_credentials::PlayCredential,
) -> Result<Value, PlayInfoError> {
    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(RECORD_USER_AGENT)
        .build();
    let result = agent.get(&play_info_url(room_id, qn))
        .set("Referer", RECORD_REFERER)
        .set("Cookie", credential.header())
        .call();
    decode_play_response(result)
}

fn decode_play_response(result: Result<ureq::Response, ureq::Error>) -> Result<Value, PlayInfoError> {
    use PlayInfoError::*;
    let response = match result {
        Ok(r) if (300..400).contains(&r.status()) => return Err(Unavailable("已拒绝播放接口重定向".into())),
        Ok(r) => r,
        Err(ureq::Error::Status(401, _)) => return Err(LoginExpired),
        Err(ureq::Error::Status(code, _)) => return Err(Unavailable(format!("播放接口返回 HTTP {code}"))),
        Err(_) => return Err(Unavailable("无法连接播放接口".into())),
    };
    let value: Value = response.into_json().map_err(|_| Unavailable("播放接口响应无效".into()))?;
    match value["code"].as_i64() {
        Some(0) => Ok(value["data"].clone()),
        Some(-101) => Err(LoginExpired),
        Some(code) => Err(Unavailable(format!("播放接口错误 {code}"))),
        None => Err(Unavailable("播放接口缺少状态码".into())),
    }
}

fn codec_name_matches(preference: RecorderStreamCodec, codec: &str) -> bool {
    match preference {
        RecorderStreamCodec::Auto => true,
        RecorderStreamCodec::Avc | RecorderStreamCodec::AvcOnly => codec == "avc",
        RecorderStreamCodec::Hevc | RecorderStreamCodec::HevcOnly => codec == "hevc",
        RecorderStreamCodec::Av1 | RecorderStreamCodec::Av1Only => codec == "av1",
    }
}

fn format_matches(preference: RecorderStreamFormat, format: &str) -> bool {
    match preference {
        RecorderStreamFormat::Auto | RecorderStreamFormat::Flv => true,
        RecorderStreamFormat::Fmp4 | RecorderStreamFormat::Fmp4Only => format == "fmp4",
        RecorderStreamFormat::Hls | RecorderStreamFormat::HlsOnly => format == "ts",
        RecorderStreamFormat::FlvOnly => format == "flv",
    }
}

fn base_score(protocol: &str, format: &str, codec: &str) -> Option<i32> {
    Some(match (protocol, format, codec) {
        ("http_stream", "flv", "avc") => 9,
        ("http_hls", "fmp4", "avc") => 8,
        ("http_hls", "ts", "avc") => 7,
        ("http_stream", "flv", "hevc") => 6,
        ("http_hls", "fmp4", "hevc") => 5,
        ("http_hls", "ts", "hevc") => 4,
        ("http_stream", "flv", "av1") => 3,
        ("http_hls", "fmp4", "av1") => 2,
        ("http_hls", "ts", "av1") => 1,
        _ => return None,
    })
}

/// Pick a stream URL using the same preference order family as the upstream
/// recorder: auto => FLV/AVC, fMP4, TS, then HEVC/AV1 variants; explicit
/// format/codec preferences boost or restrict candidates.
pub fn parse_stream_choice(
    data: &Value,
    preferred_qn: u32,
    format_pref: RecorderStreamFormat,
    codec_pref: RecorderStreamCodec,
) -> Result<StreamChoice, String> {
    let streams = data
        .get("playurl_info")
        .and_then(|v| v.get("playurl"))
        .and_then(|v| v.get("stream"))
        .and_then(Value::as_array)
        .ok_or_else(|| "B 站未返回直播流（可能未开播、付费/权限直播或接口受限）".to_string())?;
    let mut candidates: Vec<((i32, u8), StreamChoice)> = Vec::new();
    let mut available_formats: Vec<String> = Vec::new();
    let mut available_codecs: Vec<String> = Vec::new();
    for stream in streams {
        let Some(protocol) = stream.get("protocol_name").and_then(Value::as_str) else { continue; };
        let Some(formats) = stream.get("format").and_then(Value::as_array) else { continue; };
        for format_entry in formats {
            let Some(format) = format_entry.get("format_name").and_then(Value::as_str) else { continue; };
            if !available_formats.iter().any(|f| f == format) {
                available_formats.push(format.to_string());
            }
            let Some(codecs) = format_entry.get("codec").and_then(Value::as_array) else { continue; };
            for codec_entry in codecs {
                let Some(codec) = codec_entry.get("codec_name").and_then(Value::as_str) else { continue; };
                if !available_codecs.iter().any(|c| c == codec) {
                    available_codecs.push(codec.to_string());
                }
                if !format_matches(format_pref, format) || !codec_name_matches(codec_pref, codec) {
                    continue;
                }
                let Some(mut score) = base_score(protocol, format, codec) else { continue; };
                if matches!(format_pref, RecorderStreamFormat::Flv) && format == "flv" {
                    score += 20;
                }
                if matches!(format_pref, RecorderStreamFormat::Fmp4) && format == "fmp4" {
                    score += 10;
                }
                if matches!(format_pref, RecorderStreamFormat::Hls) && format == "ts" {
                    score += 10;
                }
                if matches!(codec_pref, RecorderStreamCodec::Avc) && codec == "avc" {
                    score += 100;
                }
                if matches!(codec_pref, RecorderStreamCodec::Hevc) && codec == "hevc" {
                    score += 100;
                }
                if matches!(codec_pref, RecorderStreamCodec::Av1) && codec == "av1" {
                    score += 100;
                }
                let qn = codec_entry.get("current_qn").and_then(Value::as_u64).unwrap_or(preferred_qn as u64) as u32;
                let Some(base_url) = codec_entry.get("base_url").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue; };
                let Some(url_info) = codec_entry.get("url_info").and_then(Value::as_array) else { continue; };
                for source in url_info {
                    let Some(host) = source.get("host").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue; };
                    let extra = source.get("extra").and_then(Value::as_str).unwrap_or("");
                    let url = format!("{}{}{}", host.trim_end_matches('/'), base_url, extra);
                    let qn_rank = if qn == preferred_qn { 1u8 } else { 0u8 };
                    candidates.push(((score, qn_rank), StreamChoice {
                        url: url.clone(),
                        protocol: protocol.to_string(),
                        format: format.to_string(),
                        codec: codec.to_string(),
                        qn,
                    }));
                    // Upstream also keeps backup sources; the first host is primary.
                    break;
                }
            }
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, choice)| choice).ok_or_else(|| {
        format!(
            "没有匹配录制偏好的可用直播流（偏好：{} / {}；可用格式：{}；可用编码：{}）",
            format_pref.label(),
            codec_pref.label(),
            if available_formats.is_empty() { "无".into() } else { available_formats.join(",") },
            if available_codecs.is_empty() { "无".into() } else { available_codecs.join(",") }
        )
    })
}

pub fn recording_extension(format: &str) -> &'static str {
    match format {
        "flv" => "flv",
        "ts" => "ts",
        _ => "mp4",
    }
}

/// Concrete output container after resolving [`RecorderOutputFormat::Auto`]
/// against the chosen source stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OutputContainer {
    Flv,
    Ts,
    Mkv,
    Mp4,
}

impl OutputContainer {
    /// File extension (without the dot) for direct output and predicted parts.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Flv => "flv",
            Self::Ts => "ts",
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
        }
    }

    /// FFmpeg muxer name; also the value passed to `-segment_format`.
    pub fn muxer(self) -> &'static str {
        match self {
            Self::Flv => "flv",
            Self::Ts => "mpegts",
            Self::Mkv => "matroska",
            Self::Mp4 => "mp4",
        }
    }
}

/// Resolve the requested target for a chosen source. `Auto` follows the source
/// container exactly like [`recording_extension`] maps source formats to
/// extensions: `flv` → FLV, `ts` → MPEG-TS, `fmp4` (or any unknown value) → MP4.
pub fn resolve_output_container(choice: &StreamChoice, target: RecorderOutputFormat) -> OutputContainer {
    match target {
        RecorderOutputFormat::Auto => match choice.format.as_str() {
            "flv" => OutputContainer::Flv,
            "ts" => OutputContainer::Ts,
            _ => OutputContainer::Mp4,
        },
        RecorderOutputFormat::Flv => OutputContainer::Flv,
        RecorderOutputFormat::Ts => OutputContainer::Ts,
        RecorderOutputFormat::Mkv => OutputContainer::Mkv,
        RecorderOutputFormat::Mp4 => OutputContainer::Mp4,
    }
}

/// Extension of the file(s) a request will produce. The supervisor should use
/// this (rather than the source format) when rendering the output name.
pub fn resolved_extension(choice: &StreamChoice, target: RecorderOutputFormat) -> &'static str {
    resolve_output_container(choice, target).extension()
}

/// Validate a copy-remux request before any process is spawned and return the
/// concrete container it will write.
///
/// Rejected combinations:
/// - AV1 video with MPEG-TS output (explicit TS target, or `Auto` on a `ts`
///   source): FFmpeg writes AV1 as an unrecognized private-data stream, so the
///   recording is unusable.
/// - `only_audio` with an explicit target container: only `Auto` (container
///   follows the source) is currently supported for audio-only recordings.
pub fn validate_record_request(
    choice: &StreamChoice,
    only_audio: bool,
    target: RecorderOutputFormat,
) -> Result<OutputContainer, String> {
    let container = resolve_output_container(choice, target);
    if only_audio && target != RecorderOutputFormat::Auto {
        return Err(format!(
            "仅录制音频只支持“自动（跟随源容器）”输出，不能指定 {} 容器；请把输出格式改为自动，或关闭仅录制音频",
            target.label()
        ));
    }
    if container == OutputContainer::Ts && choice.codec.eq_ignore_ascii_case("av1") {
        return Err("AV1 视频流不能封装为 MPEG-TS（FFmpeg 会写成私有数据流，ffprobe 无法识别视频）；请改用 FLV、MKV 或 MP4 输出，或切换直播流编码".into());
    }
    Ok(container)
}

fn segment_base_name(output: &Path) -> String {
    match output.file_stem() {
        Some(stem) if !stem.is_empty() => stem.to_string_lossy().into_owned(),
        _ => "output".to_string(),
    }
}

/// FFmpeg segment output template `<base>_part%03d.<ext>` for a single-file
/// output path. `<base>` is `output`'s parent and file stem; the extension is
/// the resolved container's extension (not whatever `output` may carry).
pub fn segment_output_pattern(output: &Path, container: OutputContainer) -> PathBuf {
    let base = segment_base_name(output);
    output.with_file_name(format!("{base}_part%03d.{}", container.extension()))
}

/// Predicted path of one time-segment part: `<base>_partNNN.<ext>`, where the
/// index is zero-based and zero-padded to at least three digits (`000`, `001`,
/// …, `999`, `1000`, …). This relies on FFmpeg's segment muxer default
/// `-segment_start_number` of 0; the builder does not override it.
pub fn segment_output_path(output: &Path, container: OutputContainer, index: u32) -> PathBuf {
    let base = segment_base_name(output);
    output.with_file_name(format!("{base}_part{index:03}.{}", container.extension()))
}

/// Predicted paths for part indices `0..count` (the usual first parts of a
/// recording). The actual number of parts depends on the stream duration.
pub fn segment_output_paths(output: &Path, container: OutputContainer, count: u32) -> Vec<PathBuf> {
    (0..count).map(|index| segment_output_path(output, container, index)).collect()
}

/// Existing segment files for `output`'s segment base, ordered by part index.
/// Matches exactly the `{index:03}` rendering of the segment muxer (`000`,
/// `001`, ..., `999`, `1000`, ...) with the resolved container extension.
pub fn existing_segment_outputs(output: &Path, container: OutputContainer) -> Vec<PathBuf> {
    let base = segment_base_name(output);
    let prefix = format!("{base}_part");
    let ext = container.extension();
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(rest) = name.strip_prefix(&prefix) else { continue };
        let Some(digits) = rest.strip_suffix(&format!(".{ext}")) else { continue };
        let Ok(index) = digits.parse::<u32>() else { continue };
        if format!("{index:03}") != digits {
            continue;
        }
        if entry.path().is_file() {
            found.push((index, entry.path()));
        }
    }
    found.sort_by_key(|(index, _)| *index);
    found.into_iter().map(|(_, path)| path).collect()
}

/// Whether any directory entry looks like a part of `base` (`<base>_part*`).
/// The comparison is case-insensitive (Windows naming semantics; conservative
/// on case-sensitive filesystems).
fn segment_parts_exist(output: &Path, base: &str) -> bool {
    let prefix = format!("{base}_part").to_lowercase();
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { return false; };
        name.to_lowercase().starts_with(&prefix)
    })
}

/// Choose a single-file-shaped output path for time segmentation whose own
/// file and already-existing segment parts are unused. FFmpeg's segment muxer
/// overwrites existing part files even though `-n` is passed, so callers must
/// reserve the base with this helper (not with a single-file uniqueness check)
/// before building a Time-mode request. Collisions are resolved with " (2)",
/// " (3)", ... suffixes, like the other unique-path helpers.
pub fn unique_segment_output_path(output: &Path, container: OutputContainer) -> PathBuf {
    let base = segment_base_name(output);
    for index in 0..10_000u32 {
        let suffix = if index == 0 { String::new() } else { format!(" ({})", index + 1) };
        let candidate = output.with_file_name(format!("{base}{suffix}.{}", container.extension()));
        if !candidate.exists() && !segment_parts_exist(&candidate, &format!("{base}{suffix}")) {
            return candidate;
        }
    }
    output.with_file_name(format!("{base}.{}", container.extension()))
}

/// Prefix shared by the legacy and format-aware builders: headers, input and
/// stream mapping with stream copy.
fn copy_record_prefix(choice: &StreamChoice, only_audio: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(), "-loglevel".into(), "info".into(), "-nostats".into(),
        "-user_agent".into(), RECORD_USER_AGENT.into(),
        "-headers".into(), format!("Referer: {RECORD_REFERER}\r\nOrigin: https://live.bilibili.com\r\n"),
    ];
    if choice.protocol == "http_hls" {
        args.extend([
            "-reconnect", "1",
            "-reconnect_streamed", "1",
            "-reconnect_on_network_error", "1",
            "-reconnect_delay_max", "3",
            "-seg_max_retry", "3",
        ].into_iter().map(str::to_string));
    }
    args.push("-i".into());
    args.push(choice.url.clone());
    if only_audio {
        args.extend(["-map", "0:a?", "-c", "copy"].iter().map(|s| s.to_string()));
    } else {
        args.extend(["-map", "0:v?", "-map", "0:a?", "-c", "copy"].iter().map(|s| s.to_string()));
    }
    args
}

/// Infallible argv builder shared by all entry points once the container has
/// been resolved. `output` is the exact file path for `None`; `Some(seconds)`
/// appends the segment muxer options and the path template.
fn record_args_for_container(
    choice: &StreamChoice,
    output: &Path,
    only_audio: bool,
    container: OutputContainer,
    segment_time_secs: Option<u64>,
) -> Vec<String> {
    let mut args = copy_record_prefix(choice, only_audio);
    match segment_time_secs {
        Some(seconds) => {
            args.extend(["-f".to_string(), "segment".to_string()]);
            args.extend(["-segment_time".to_string(), seconds.to_string()]);
            args.extend(["-reset_timestamps".to_string(), "1".to_string()]);
            args.extend(["-segment_format".to_string(), container.muxer().to_string()]);
            if container == OutputContainer::Mp4 {
                // `-movflags` would configure the segment muxer, not the inner
                // MP4 muxer; pass the live-safe flags through segment options.
                args.extend([
                    "-segment_format_options".to_string(),
                    format!("movflags={MP4_LIVE_MOVFLAGS}"),
                ]);
            }
            args.extend([
                "-n".to_string(),
                segment_output_pattern(output, container).to_string_lossy().into_owned(),
            ]);
        }
        None => {
            if container == OutputContainer::Mp4 {
                args.extend(["-movflags".to_string(), MP4_LIVE_MOVFLAGS.to_string()]);
                args.extend(["-f".to_string(), "mp4".to_string()]);
            } else {
                args.extend(["-f".to_string(), container.muxer().to_string()]);
            }
            args.extend(["-n".to_string(), output.to_string_lossy().into_owned()]);
        }
    }
    args
}

/// Format-aware FFmpeg argv (without the executable) for a stream-copy
/// recording.
///
/// * `output` — without segmentation, the exact single-file output path (use
///   [`resolved_extension`] for its extension); with time segmentation, the
///   base is derived from its parent and file stem and parts follow
///   [`segment_output_pattern`].
/// * `target` — explicit container, or `Auto` to follow the source.
/// * `segment_time_secs` — `Some(seconds)` enables time rotation at the given
///   threshold (keyframe-granular, not a hard limit); `None` writes one file.
///   `Some(0)` is rejected.
///
/// Returns an error for the combinations listed on [`validate_record_request`].
pub fn build_record_args_for_output(
    choice: &StreamChoice,
    output: &Path,
    only_audio: bool,
    target: RecorderOutputFormat,
    segment_time_secs: Option<u64>,
) -> Result<Vec<String>, String> {
    let container = validate_record_request(choice, only_audio, target)?;
    if segment_time_secs == Some(0) {
        return Err("录制分段的时间阈值必须大于 0 秒".into());
    }
    Ok(record_args_for_container(choice, output, only_audio, container, segment_time_secs))
}

/// Result of [`build_size_split_args`]: FFmpeg argv that streams FLV to stdout
/// for the host splitter, and the container the split parts are published in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeSplitArgs {
    pub args: Vec<String>,
    pub container: OutputContainer,
}

/// FFmpeg argv for a size-segmented recording. It is the normal copy-recording
/// prefix (headers, input, stream mapping, `-c copy`) followed by
/// `-f flv -flvflags no_duration_filesize pipe:1`. The supervisor spawns it
/// with stdin piped (for the `q` stop command) and stdout piped into
/// [`crate::split_recording`]. The returned container is the validated final
/// container (FLV writes parts directly; TS/MKV/MP4 parts are written as
/// intermediate FLV files and remuxed per part). AV1 into MPEG-TS remains
/// rejected by [`validate_record_request`].
pub fn build_size_split_args(
    choice: &StreamChoice,
    only_audio: bool,
    target: RecorderOutputFormat,
) -> Result<SizeSplitArgs, String> {
    let container = validate_record_request(choice, only_audio, target)?;
    let mut args = copy_record_prefix(choice, only_audio);
    args.extend(
        ["-f", "flv", "-flvflags", "no_duration_filesize", "pipe:1"]
            .iter()
            .map(|arg| arg.to_string()),
    );
    Ok(SizeSplitArgs { args, container })
}

/// Settings-shaped convenience around [`build_record_args_for_output`]: `Off`
/// writes one file; `Time` converts `segment_minutes` (validated 1–1440, as in
/// the settings) to seconds. `Size` returns the stdout-pipe argv of
/// [`build_size_split_args`] (the `output` base is passed to the supervisor's
/// splitter plan, not to FFmpeg), so callers must use the returned container
/// and never treat the last argument as a file path.
pub fn build_record_args_for_request(
    choice: &StreamChoice,
    output: &Path,
    only_audio: bool,
    target: RecorderOutputFormat,
    segment_mode: RecorderSegmentMode,
    segment_minutes: u32,
) -> Result<Vec<String>, String> {
    match segment_mode {
        RecorderSegmentMode::Off => build_record_args_for_output(choice, output, only_audio, target, None),
        RecorderSegmentMode::Time => {
            if !(1..=1440).contains(&segment_minutes) {
                return Err("录制分段的时长阈值需在 1–1440 分钟之间".into());
            }
            build_record_args_for_output(
                choice,
                output,
                only_audio,
                target,
                Some(u64::from(segment_minutes) * 60),
            )
        }
        RecorderSegmentMode::Size | RecorderSegmentMode::TimeOrSize => {
            build_size_split_args(choice, only_audio, target).map(|split| split.args)
        }
    }
}

/// FFmpeg argv (without the executable) for a copy-code stream recording.
///
/// Legacy entry point: explicit `Auto` target (container follows the source)
/// and no segmentation. Prefer [`build_record_args_for_output`] so unsupported
/// combinations are rejected before spawn.
pub fn build_record_args(choice: &StreamChoice, output: &Path) -> Vec<String> {
    build_record_args_with_options(choice, output, false)
}

/// Same as [`build_record_args`] with unified recorder options. `only_audio`
/// maps only the audio stream(s) and skips video entirely; the container is
/// still chosen from the stream format so the result stays seekable/readable.
///
/// Legacy entry point: infallible, `Auto` target and no segmentation. It does
/// not apply the new pre-spawn checks; prefer [`build_record_args_for_output`].
pub fn build_record_args_with_options(choice: &StreamChoice, output: &Path, only_audio: bool) -> Vec<String> {
    let container = resolve_output_container(choice, RecorderOutputFormat::Auto);
    record_args_for_container(choice, output, only_audio, container, None)
}

/// Replace the URL authority while preserving scheme, path and signed query.
/// Used for the unified custom host option. Returns the original URL when it
/// cannot be parsed or the host is empty.
pub fn apply_custom_host(url: &str, custom_host: &str) -> String {
    let host = custom_host.trim().trim_start_matches("http://").trim_start_matches("https://").trim_end_matches('/');
    if host.is_empty() { return url.to_string(); }
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_string(); };
    let end = rest.find('/').unwrap_or(rest.len());
    if end == 0 { return url.to_string(); }
    format!("{scheme}://{host}{}", &rest[end..])
}

/// Unified title keyword filter. Comma-separated literals are case-insensitive
/// substring matches; `/a|b/flags` supports `|` alternatives and the `i` flag.
pub fn title_keyword_matches(raw: &str, title: &str) -> bool {
    let raw = raw.trim();
    if raw.is_empty() { return false; }
    let lower_title = title.to_lowercase();
    if raw.starts_with('/') {
        if let Some(last) = raw.rfind('/') {
            if last > 0 {
                let body = &raw[1..last];
                let flags = &raw[last + 1..];
                if flags.chars().any(|c| !matches!(c, 'i' | 'm' | 's')) { return false; }
                let insensitive = flags.contains('i');
                return body.split('|').map(str::trim).filter(|s| !s.is_empty()).any(|part| {
                    if insensitive { lower_title.contains(&part.to_lowercase()) } else { title.contains(part) }
                });
            }
        }
    }
    raw.split([',', '，']).map(str::trim).filter(|s| !s.is_empty()).any(|keyword| lower_title.contains(&keyword.to_lowercase()))
}

fn parse_hhmm(text: &str) -> Option<u32> {
    let (h, m) = text.trim().split_once(':')?;
    let h: u32 = h.parse().ok()?;
    let m: u32 = m.parse().ok()?;
    if h > 23 || m > 59 { None } else { Some(h * 60 + m) }
}

/// Whether the current local time falls inside the unified monitoring window.
/// Empty start/end means the whole day; an overnight window (start > end) is
/// supported. Invalid partial input fails closed (does not auto-record).
pub fn handling_time_allows(start: &str, end: &str, local_now: DateTime<Local>) -> bool {
    use chrono::Timelike;
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() && end.is_empty() { return true; }
    let (Some(start), Some(end)) = (parse_hhmm(start), parse_hhmm(end)) else { return false; };
    if start == end { return true; }
    let now = local_now.hour() * 60 + local_now.minute();
    if start < end { now >= start && now < end } else { now >= start || now < end }
}

/// Download a room cover next to the recording output. Public Bilibili CDN
/// image; best-effort, failures are reported to the caller/log only.
pub fn download_cover(url: &str, destination: &Path) -> Result<(PathBuf,[u8;32]), String> {
    let agent = ureq::AgentBuilder::new().timeout_connect(std::time::Duration::from_secs(5)).timeout(std::time::Duration::from_secs(15)).build();
    let response = agent.get(url).set("User-Agent", RECORD_USER_AGENT).set("Referer", RECORD_REFERER).call().map_err(|e| format!("下载封面失败：{e}"))?;
    if let Some(parent) = destination.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let mut reader = response.into_reader().take(20 * 1024 * 1024 + 1);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes).map_err(|e| format!("读取封面失败：{e}"))?;
    if bytes.len() > 20 * 1024 * 1024 { return Err("封面超过 20 MiB，已跳过".into()); }
    if bytes.is_empty() { return Err("封面内容为空".into()); }
    crate::flows::assets::validate_cover(&bytes).ok_or("无法读取直播封面图片")?;
    let digest=crate::flows::assets::cover_digest(&bytes);
    Ok((publish_cover(destination,&bytes)?,digest))
}

fn publish_cover(destination: &Path, bytes:&[u8]) -> Result<PathBuf,String> {
    let staging=destination.with_extension(format!("part-{}",uuid::Uuid::new_v4()));
    crate::fsutil::write_atomic(&staging,bytes).map_err(|e| format!("保存封面失败：{e}"))?;
    let result=(||{
        let mut available=destination.to_owned();
        for i in 2..=1001 {
            match crate::backend::move_no_replace(&staging,&available) {
                Ok(())=>return Ok(available),
                Err(e) if available.symlink_metadata().is_err()=>return Err(e),
                Err(_)=>{}
            }
            let stem=destination.file_name().unwrap_or_default().to_string_lossy();
            available=destination.with_file_name(format!("{} ({i}).cover.jpg",stem.trim_end_matches(".cover.jpg")));
        }
        Err("找不到可用的封面文件名".into())
    })();
    if result.is_err(){let _=std::fs::remove_file(staging);}
    result
}

#[test]
fn cover_publishing_preserves_an_existing_session() {
    let dir=std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
    let path=dir.join("old.cover.jpg");
    assert_eq!(publish_cover(&path,b"original").unwrap(),path);
    let next=publish_cover(&path,b"another").unwrap();
    assert_ne!(path,next);
    assert_eq!(std::fs::read(path).unwrap(),b"original");
    assert_eq!(std::fs::read(next).unwrap(),b"another");
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RecordingNameContext {
    pub room_id: u32,
    pub owner: String,
    pub title: String,
    pub remarks: String,
}

fn sanitize_component(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim().trim_end_matches(['.', ' ']);
    let mut clean: String = trimmed.chars().take(120).collect();
    if clean.is_empty() {
        clean.push('_');
    }
    clean
}

fn token_value(token: &str, ctx: &RecordingNameContext, now: DateTime<Local>) -> Option<String> {
    use chrono::{Datelike, Timelike};
    let value = match token {
        "platform" => "bilibili".into(),
        "channelId" | "channel_id" | "room_id" | "roomId" => ctx.room_id.to_string(),
        "remarks" | "name" => ctx.remarks.clone(),
        "owner" | "user" => ctx.owner.clone(),
        "title" => ctx.title.clone(),
        "year" => format!("{:04}", now.year()),
        "month" => format!("{:02}", now.month()),
        "date" | "day" => format!("{:02}", now.day()),
        "hour" => format!("{:02}", now.hour()),
        "min" => format!("{:02}", now.minute()),
        "sec" => format!("{:02}", now.second()),
        "ms" => format!("{:03}", now.timestamp_subsec_millis()),
        _ => return None,
    };
    Some(value)
}

/// Render a safe relative output path under `base`. Placeholders are expanded
/// once (values are not re-expanded), path separators in literal `/` or `\`
/// create subdirectories, and unsafe characters in values are replaced.
pub fn recording_output_path(base: &Path, rule: &str, ctx: &RecordingNameContext, now: DateTime<Local>, ext: &str) -> PathBuf {
    let mut rendered = String::new();
    let mut rest = rule;
    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix('{') {
            if let Some(close) = after_open.find('}') {
                let token = &after_open[..close];
                if let Some(value) = token_value(token, ctx, now) {
                    rendered.push_str(&sanitize_component(&value));
                    rest = &after_open[close + 1..];
                    continue;
                }
            }
        }
        let ch = rest.chars().next().unwrap();
        rendered.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    let mut parts: Vec<String> = rendered
        .split(['/', '\\'])
        .map(sanitize_component)
        .filter(|part| !part.is_empty() && part != "." && part != "..")
        .collect();
    if parts.is_empty() {
        parts.push(format!("room_{}", ctx.room_id));
    }
    let ext = ext.trim().trim_start_matches('.');
    if !ext.is_empty() {
        if let Some(last) = parts.last_mut() {
            if !last.to_ascii_lowercase().ends_with(&format!(".{}", ext.to_ascii_lowercase())) {
                last.push('.');
                last.push_str(ext);
            }
        }
    }
    let mut path = base.to_path_buf();
    for part in parts {
        path.push(part);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "playurl_info": {"playurl": {"stream": [
                {"protocol_name":"http_stream","format":[{"format_name":"flv","codec":[
                    {"codec_name":"avc","current_qn":10000,"base_url":"/live/avc.flv","url_info":[{"host":"https://a.example/","extra":"?k=1"}]},
                    {"codec_name":"hevc","current_qn":10000,"base_url":"/live/hevc.flv","url_info":[{"host":"https://a.example","extra":""}]}
                ]}]},
                {"protocol_name":"http_hls","format":[
                    {"format_name":"fmp4","codec":[{"codec_name":"avc","current_qn":10000,"base_url":"/live/avc.m4s","url_info":[{"host":"https://b.example","extra":"?k=2"}]}]},
                    {"format_name":"ts","codec":[{"codec_name":"hevc","current_qn":10000,"base_url":"/live/hevc.ts","url_info":[{"host":"https://b.example","extra":""}]}]}
                ]}
            ]}}
        })
    }

    #[test]
    fn stream_choice_auto_and_preferences() {
        let auto = parse_stream_choice(&sample(), 10000, RecorderStreamFormat::Auto, RecorderStreamCodec::Auto).unwrap();
        assert_eq!((auto.protocol.as_str(), auto.format.as_str(), auto.codec.as_str()), ("http_stream", "flv", "avc"));
        assert_eq!(auto.url, "https://a.example/live/avc.flv?k=1");
        let fmp4 = parse_stream_choice(&sample(), 10000, RecorderStreamFormat::Fmp4, RecorderStreamCodec::Auto).unwrap();
        assert_eq!(fmp4.format, "fmp4");
        let hevc = parse_stream_choice(&sample(), 10000, RecorderStreamFormat::Auto, RecorderStreamCodec::Hevc).unwrap();
        assert_eq!(hevc.codec, "hevc");
        let forced = parse_stream_choice(&sample(), 10000, RecorderStreamFormat::HlsOnly, RecorderStreamCodec::AvcOnly).unwrap_err();
        assert!(forced.contains("没有匹配"), "{forced}");
        let missing = parse_stream_choice(&json!({"playurl_info": null}), 10000, RecorderStreamFormat::Auto, RecorderStreamCodec::Auto).unwrap_err();
        assert!(missing.contains("未返回直播流"), "{missing}");
    }

    #[test]
    fn record_args_copy_streams_and_container_flags() {
        let choice = StreamChoice { url: "https://a/live.flv?k=1".into(), protocol: "http_stream".into(), format: "flv".into(), codec: "avc".into(), qn: 10000 };
        let args = build_record_args(&choice, Path::new("C:/rec/a.flv"));
        assert!(args.contains(&"-user_agent".to_string()) && args.contains(&"-headers".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "-i" && w[1] == choice.url));
        assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"));
        assert!(args.windows(2).any(|w| w[0] == "-f" && w[1] == "flv"));
        assert!(args.contains(&"-n".to_string()) && args.last().unwrap().ends_with("a.flv"));
        let fmp4 = StreamChoice { protocol: "http_hls".into(), format: "fmp4".into(), ..choice };
        let args = build_record_args(&fmp4, Path::new("C:/rec/a.mp4"));
        assert!(args.contains(&"-reconnect".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "-movflags" && w[1].contains("frag_keyframe")));
    }

    #[test]
    fn name_rule_is_safe_single_pass_and_local_dates() {
        let now = Local.with_ymd_and_hms(2026, 12, 26, 16, 5, 9).unwrap();
        let ctx = RecordingNameContext { room_id: 5440, owner: "乔希/ Joshy".into(), title: "标题 {owner}?".into(), remarks: "备注".into() };
        let out = recording_output_path(Path::new("C:/rec"), "{owner}/{year}{month}{date}_{hour}{min}{sec}_{title}", &ctx, now, "flv");
        let text = out.to_string_lossy().replace('\\', "/");
        assert!(text.starts_with("C:/rec/乔希_ Joshy/"), "{text}");
        let file = out.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(file, "20261226_160509_标题 {owner}_.flv", "{file}");
        assert!(!text.contains(".."));
        let traversal = recording_output_path(Path::new("C:/rec"), "../../{remarks}/../{room_id}", &ctx, now, "ts");
        assert!(traversal.starts_with("C:/rec") && !traversal.to_string_lossy().contains(".."), "{}", traversal.display());
        assert_eq!(recording_extension("ts"), "ts");
        assert_eq!(recording_extension("fmp4"), "mp4");
    }

    #[test]
    fn unified_filters_only_audio_host_and_time_window() {
        let choice = StreamChoice { url: "https://d1--cn.bilivideo.com/live/a.flv?x=1".into(), protocol: "http_stream".into(), format: "flv".into(), codec: "avc".into(), qn: 10000 };
        let args = build_record_args_with_options(&choice, Path::new("C:/rec/audio.flv"), true);
        assert!(args.windows(2).any(|w| w[0] == "-map" && w[1] == "0:a?"));
        assert!(!args.iter().any(|a| a == "0:v?"));
        let normal = build_record_args_with_options(&choice, Path::new("C:/rec/a.flv"), false);
        assert!(normal.contains(&"0:v?".to_string()));
        assert_eq!(apply_custom_host(&choice.url, "cn-jsyz-ct-03-32.bilivideo.com"), "https://cn-jsyz-ct-03-32.bilivideo.com/live/a.flv?x=1");
        assert_eq!(apply_custom_host(&choice.url, ""), choice.url);
        assert!(title_keyword_matches("回放,录播", "赛事回放 第二局"));
        assert!(!title_keyword_matches("回放,录播", "今日首发"));
        assert!(title_keyword_matches("/重播|回放/i", "REPLAY 重播"));
        assert!(!title_keyword_matches("", "回放"));
        let at = |h, m| Local.with_ymd_and_hms(2026, 12, 26, h, m, 0).unwrap();
        assert!(handling_time_allows("", "", at(12, 0)));
        assert!(handling_time_allows("06:00", "12:00", at(6, 0)));
        assert!(!handling_time_allows("06:00", "12:00", at(12, 0)));
        assert!(handling_time_allows("22:00", "02:00", at(23, 30)));
        assert!(handling_time_allows("22:00", "02:00", at(1, 59)));
        assert!(!handling_time_allows("22:00", "02:00", at(2, 0)));
        assert!(!handling_time_allows("bad", "02:00", at(1, 0)));
    }

    fn avc_flv_choice() -> StreamChoice {
        StreamChoice { url: "https://a.example/live/avc.flv?k=1".into(), protocol: "http_stream".into(), format: "flv".into(), codec: "avc".into(), qn: 10000 }
    }

    #[test]
    fn explicit_containers_use_copy_muxers_and_live_safe_mp4() {
        let choice = avc_flv_choice();
        for (target, muxer, ext) in [
            (RecorderOutputFormat::Flv, "flv", "flv"),
            (RecorderOutputFormat::Ts, "mpegts", "ts"),
            (RecorderOutputFormat::Mkv, "matroska", "mkv"),
            (RecorderOutputFormat::Mp4, "mp4", "mp4"),
        ] {
            let output = PathBuf::from(format!("C:/rec/主播/a.{ext}"));
            let args = build_record_args_for_output(&choice, &output, false, target, None).unwrap();
            assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"), "{target:?}: {args:?}");
            assert!(args.windows(2).any(|w| w[0] == "-f" && w[1] == muxer), "{target:?}: {args:?}");
            assert_eq!(PathBuf::from(args.last().unwrap()), output, "{target:?}: direct file output");
            assert!(!args.iter().any(|a| a.contains("pipe:")), "{target:?}: must write a direct file");
            assert_eq!(PathBuf::from(&args[args.iter().position(|a| a == "-n").unwrap() + 1]), output);
            let movflags = args.windows(2).find(|w| w[0] == "-movflags").map(|w| w[1].as_str());
            if target == RecorderOutputFormat::Mp4 {
                assert_eq!(movflags, Some(MP4_LIVE_MOVFLAGS), "{args:?}");
                assert_eq!(MP4_LIVE_MOVFLAGS, "+frag_keyframe+empty_moov+default_base_moof");
                assert!(!args.iter().any(|a| a.contains("faststart") || a.contains("separate_moof")), "{args:?}");
            } else {
                assert!(movflags.is_none(), "{target:?}: {args:?}");
            }
            assert_eq!(resolved_extension(&choice, target), ext);
        }
    }

    #[test]
    fn auto_follows_source_container_and_legacy_entry_points_agree() {
        let base = avc_flv_choice();
        for (format, muxer, ext) in [("flv", "flv", "flv"), ("ts", "mpegts", "ts"), ("fmp4", "mp4", "mp4")] {
            let protocol = if format == "flv" { "http_stream" } else { "http_hls" };
            let choice = StreamChoice { protocol: protocol.into(), format: format.into(), ..base.clone() };
            let output = PathBuf::from(format!("C:/rec/a.{ext}"));
            let args = build_record_args_for_output(&choice, &output, false, RecorderOutputFormat::Auto, None).unwrap();
            assert!(args.windows(2).any(|w| w[0] == "-f" && w[1] == muxer), "{format}: {args:?}");
            assert!(args.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"), "{format}: {args:?}");
            assert_eq!(PathBuf::from(args.last().unwrap()), output, "{format}: Auto must keep the requested path");
            assert_eq!(resolved_extension(&choice, RecorderOutputFormat::Auto), ext);
            // The legacy entry points are the same builder with Auto + no segmentation.
            assert_eq!(build_record_args(&choice, &output), args, "{format}: build_record_args must delegate");
            assert_eq!(build_record_args_with_options(&choice, &output, false), args, "{format}");
            assert_eq!(
                build_record_args_with_options(&choice, &output, true),
                build_record_args_for_output(&choice, &output, true, RecorderOutputFormat::Auto, None).unwrap(),
                "{format}: only_audio legacy delegation"
            );
        }
        let audio = build_record_args_for_output(&base, Path::new("C:/rec/audio.flv"), true, RecorderOutputFormat::Auto, None).unwrap();
        assert!(audio.windows(2).any(|w| w[0] == "-map" && w[1] == "0:a?"));
        assert!(!audio.iter().any(|a| a == "0:v?"));
        // Unknown source formats keep the legacy recording_extension mapping (MP4).
        let unknown = StreamChoice { format: "something-new".into(), ..base };
        assert_eq!(resolve_output_container(&unknown, RecorderOutputFormat::Auto), OutputContainer::Mp4);
    }

    #[test]
    fn time_segment_args_use_segment_muxer_and_zero_based_paths() {
        let choice = avc_flv_choice();
        let output = Path::new("C:/rec/主播/2026 标题.mp4");
        let args = build_record_args_for_output(&choice, output, false, RecorderOutputFormat::Mp4, Some(3600)).unwrap();
        assert!(args.windows(2).any(|w| w[0] == "-f" && w[1] == "segment"), "{args:?}");
        assert!(args.windows(2).any(|w| w[0] == "-segment_time" && w[1] == "3600"), "{args:?}");
        assert!(args.windows(2).any(|w| w[0] == "-reset_timestamps" && w[1] == "1"), "{args:?}");
        assert!(args.windows(2).any(|w| w[0] == "-segment_format" && w[1] == "mp4"), "{args:?}");
        assert!(
            args.windows(2).any(|w| w[0] == "-segment_format_options" && w[1] == format!("movflags={MP4_LIVE_MOVFLAGS}")),
            "{args:?}"
        );
        // Outer-muxer movflags and a segment list are not used for segments.
        assert!(!args.iter().any(|a| a == "-movflags" || a == "-segment_list"), "{args:?}");
        // The start number stays at FFmpeg's default 0 (part000).
        assert!(!args.iter().any(|a| a == "-segment_start_number"), "{args:?}");
        assert_eq!(PathBuf::from(args.last().unwrap()), segment_output_pattern(output, OutputContainer::Mp4));
        let template = args.last().unwrap();
        assert!(template.ends_with("2026 标题_part%03d.mp4"), "{template}");
        assert_eq!(segment_output_path(output, OutputContainer::Mp4, 0), Path::new("C:/rec/主播/2026 标题_part000.mp4"));
        assert_eq!(segment_output_path(output, OutputContainer::Mp4, 12), Path::new("C:/rec/主播/2026 标题_part012.mp4"));
        assert_eq!(segment_output_path(output, OutputContainer::Mp4, 1000), Path::new("C:/rec/主播/2026 标题_part1000.mp4"));
        assert_eq!(
            segment_output_paths(output, OutputContainer::Mp4, 3),
            vec![
                PathBuf::from("C:/rec/主播/2026 标题_part000.mp4"),
                PathBuf::from("C:/rec/主播/2026 标题_part001.mp4"),
                PathBuf::from("C:/rec/主播/2026 标题_part002.mp4"),
            ]
        );
        // FLV/TS/MKV segments use only their inner muxer; the base extension
        // comes from the resolved container, not from the passed output path.
        for (target, muxer, ext) in [
            (RecorderOutputFormat::Flv, "flv", "flv"),
            (RecorderOutputFormat::Ts, "mpegts", "ts"),
            (RecorderOutputFormat::Mkv, "matroska", "mkv"),
        ] {
            let out = PathBuf::from(format!("C:/rec/t.{ext}"));
            let args = build_record_args_for_output(&choice, &out, false, target, Some(6)).unwrap();
            assert!(args.windows(2).any(|w| w[0] == "-segment_time" && w[1] == "6"), "{target:?}: {args:?}");
            assert!(args.windows(2).any(|w| w[0] == "-segment_format" && w[1] == muxer), "{target:?}: {args:?}");
            assert!(!args.iter().any(|a| a == "-segment_format_options"), "{target:?}: {args:?}");
            let container = resolve_output_container(&choice, target);
            assert_eq!(PathBuf::from(args.last().unwrap()), segment_output_pattern(&out, container));
            assert_eq!(segment_output_path(&out, container, 3), PathBuf::from(format!("C:/rec/t_part003.{ext}")));
        }
        // A trailing path component with dots keeps everything before the last
        // extension as the base, and a wrong/missing extension is replaced in
        // segment naming.
        let dotted = Path::new("C:/rec/v1.2 final.flv");
        assert_eq!(segment_output_pattern(dotted, OutputContainer::Mp4), Path::new("C:/rec/v1.2 final_part%03d.mp4"));
    }

    #[test]
    fn unique_segment_base_avoids_existing_parts_and_single_file() {
        let dir = std::env::temp_dir().join(format!("blt-ffmpeg-seg-unique-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = dir.join("title.flv");
        let first = unique_segment_output_path(&candidate, OutputContainer::Flv);
        assert_eq!(first, candidate);
        // FFmpeg overwrites existing parts even with -n (verified with n7.1.1),
        // so an existing part must force a new base.
        std::fs::write(dir.join("title_part000.flv"), b"sentinel").unwrap();
        let second = unique_segment_output_path(&candidate, OutputContainer::Flv);
        assert_eq!(second, dir.join("title (2).flv"));
        assert_eq!(segment_output_path(&second, OutputContainer::Flv, 0), dir.join("title (2)_part000.flv"));
        std::fs::write(dir.join("title (2)_part001.flv"), b"x").unwrap();
        let third = unique_segment_output_path(&candidate, OutputContainer::Flv);
        assert_eq!(third, dir.join("title (3).flv"));
        // The candidate's own file is avoided too.
        std::fs::write(dir.join("title (3).flv"), b"x").unwrap();
        assert_eq!(unique_segment_output_path(&candidate, OutputContainer::Flv), dir.join("title (4).flv"));
        // The returned extension follows the resolved container.
        let mp4_candidate = dir.join("show.mp4");
        std::fs::write(&mp4_candidate, b"x").unwrap();
        let mp4_next = unique_segment_output_path(&mp4_candidate, OutputContainer::Mp4);
        assert_eq!(mp4_next, dir.join("show (2).mp4"));
        assert_eq!(segment_output_pattern(&mp4_next, OutputContainer::Mp4), dir.join("show (2)_part%03d.mp4"));
        // A mismatched extension on the input candidate is replaced.
        assert_eq!(unique_segment_output_path(&dir.join("clip.flv"), OutputContainer::Mkv), dir.join("clip.mkv"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unsupported_requests_are_rejected_before_spawn() {
        let avc = avc_flv_choice();
        for target in [
            RecorderOutputFormat::Flv,
            RecorderOutputFormat::Ts,
            RecorderOutputFormat::Mkv,
            RecorderOutputFormat::Mp4,
        ] {
            let err = build_record_args_for_output(&avc, Path::new("C:/rec/audio.flv"), true, target, None).unwrap_err();
            assert!(err.contains("仅录制音频"), "{target:?}: {err}");
            assert!(validate_record_request(&avc, true, target).is_err(), "{target:?}");
        }
        // only_audio + Auto stays valid (container follows the source).
        assert!(build_record_args_for_output(&avc, Path::new("C:/rec/audio.flv"), true, RecorderOutputFormat::Auto, None).is_ok());
        assert!(validate_record_request(&avc, true, RecorderOutputFormat::Auto).is_ok());
        // AV1 + MPEG-TS: explicit target, and Auto resolving to TS.
        let av1 = StreamChoice { codec: "av1".into(), ..avc.clone() };
        let err = build_record_args_for_output(&av1, Path::new("C:/rec/a.ts"), false, RecorderOutputFormat::Ts, None).unwrap_err();
        assert!(err.contains("AV1") && err.contains("MPEG-TS"), "{err}");
        assert!(build_record_args_for_output(&av1, Path::new("C:/rec/a.ts"), false, RecorderOutputFormat::Ts, Some(60)).is_err());
        let av1_ts_source = StreamChoice { format: "ts".into(), ..av1.clone() };
        assert!(build_record_args_for_output(&av1_ts_source, Path::new("C:/rec/a.ts"), false, RecorderOutputFormat::Auto, None).is_err());
        assert!(validate_record_request(&av1_ts_source, false, RecorderOutputFormat::Auto).is_err());
        // AV1 is accepted for FLV (Enhanced-FLV), MKV and MP4.
        for (target, ext) in [(RecorderOutputFormat::Flv, "flv"), (RecorderOutputFormat::Mkv, "mkv"), (RecorderOutputFormat::Mp4, "mp4")] {
            assert!(build_record_args_for_output(&av1, &PathBuf::from(format!("C:/rec/a.{ext}")), false, target, None).is_ok(), "{target:?}");
        }
        // H.264/HEVC into MPEG-TS remains supported.
        for codec in ["avc", "hevc"] {
            let choice = StreamChoice { codec: codec.into(), ..avc.clone() };
            assert!(build_record_args_for_output(&choice, Path::new("C:/rec/a.ts"), false, RecorderOutputFormat::Ts, None).is_ok(), "{codec}");
        }
        // The legacy entry points stay infallible and do not apply the new checks.
        let legacy_args = build_record_args(&av1_ts_source, Path::new("C:/rec/a.ts"));
        assert!(legacy_args.windows(2).any(|w| w[0] == "-f" && w[1] == "mpegts"));
    }

    #[test]
    fn request_builder_maps_modes_and_size_mode_streams_flv_to_stdout() {
        let choice = avc_flv_choice();
        let output = Path::new("C:/rec/主播/2026 标题.flv");
        let off = build_record_args_for_request(&choice, output, false, RecorderOutputFormat::Auto, RecorderSegmentMode::Off, 90).unwrap();
        assert_eq!(off, build_record_args_for_output(&choice, output, false, RecorderOutputFormat::Auto, None).unwrap());
        assert!(!off.iter().any(|a| a == "segment"), "{off:?}");
        // Time + only_audio + Auto is allowed and still follows the source.
        let timed = build_record_args_for_request(&choice, output, true, RecorderOutputFormat::Auto, RecorderSegmentMode::Time, 90).unwrap();
        assert!(timed.windows(2).any(|w| w[0] == "-segment_time" && w[1] == "5400"), "{timed:?}");
        assert!(timed.windows(2).any(|w| w[0] == "-segment_format" && w[1] == "flv"), "{timed:?}");
        assert!(timed.windows(2).any(|w| w[0] == "-map" && w[1] == "0:a?"), "{timed:?}");
        assert!(!timed.iter().any(|a| a == "0:v?"), "{timed:?}");
        assert!(timed.windows(2).any(|w| w[0] == "-f" && w[1] == "segment"), "{timed:?}");
        assert_eq!(PathBuf::from(timed.last().unwrap()), segment_output_pattern(output, OutputContainer::Flv));
        // Minutes are validated like the settings, and zero seconds is rejected.
        assert!(build_record_args_for_request(&choice, output, false, RecorderOutputFormat::Auto, RecorderSegmentMode::Time, 0).is_err());
        assert!(build_record_args_for_request(&choice, output, false, RecorderOutputFormat::Auto, RecorderSegmentMode::Time, 1441).is_err());
        assert!(build_record_args_for_output(&choice, output, false, RecorderOutputFormat::Auto, Some(0)).is_err());
        // Size mode is not an FFmpeg file argument: it streams FLV to stdout
        // for the host splitter and reports the resolved final container.
        let size = build_size_split_args(&choice, false, RecorderOutputFormat::Mp4).unwrap();
        assert_eq!(size.container, OutputContainer::Mp4);
        assert!(size.args.windows(2).any(|w| w[0] == "-f" && w[1] == "flv"), "{:?}", size.args);
        assert!(size.args.windows(2).any(|w| w[0] == "-flvflags" && w[1] == "no_duration_filesize"), "{:?}", size.args);
        assert_eq!(size.args.last().unwrap(), "pipe:1");
        assert!(!size.args.iter().any(|arg| arg == "segment"), "{:?}", size.args);
        assert!(!size.args.iter().any(|arg| arg == "-fs"), "{:?}", size.args);
        // The same pipe argv comes out of the settings-shaped request builder.
        let via_request = build_record_args_for_request(&choice, output, false, RecorderOutputFormat::Mp4, RecorderSegmentMode::Size, 90).unwrap();
        assert_eq!(via_request, size.args);
        // Explicit FLV/Auto resolves accordingly; only_audio + Auto keeps the
        // source container; only_audio + explicit target is still rejected.
        let flv = build_size_split_args(&choice, false, RecorderOutputFormat::Auto).unwrap();
        assert_eq!(flv.container, OutputContainer::Flv);
        let audio = build_size_split_args(&choice, true, RecorderOutputFormat::Auto).unwrap();
        assert_eq!(audio.container, OutputContainer::Flv);
        assert!(audio.args.windows(2).any(|w| w[0] == "-map" && w[1] == "0:a?"));
        assert!(!audio.args.iter().any(|a| a == "0:v?"));
        assert!(build_size_split_args(&choice, true, RecorderOutputFormat::Mp4).is_err());
        // AV1 -> TS stays rejected before spawn in size mode too.
        let av1 = StreamChoice { codec: "av1".into(), ..choice.clone() };
        assert!(build_size_split_args(&av1, false, RecorderOutputFormat::Ts).is_err());
        // The segment base helpers still name final parts the same way.
        assert_eq!(segment_output_path(output, OutputContainer::Mp4, 0), Path::new("C:/rec/主播/2026 标题_part000.mp4"));
        // Time mode with an explicit container + only_audio is rejected by the
        // same validation as the non-segmented request.
        let err = build_record_args_for_request(&choice, output, true, RecorderOutputFormat::Mp4, RecorderSegmentMode::Time, 90).unwrap_err();
        assert!(err.contains("仅录制音频"), "{err}");
    }

    #[test]
    fn existing_time_segments_sort_numerically_and_ignore_foreign_names() {
        let dir = std::env::temp_dir().join(format!(
            "blt-ffmpeg-segment-scan-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base = dir.join("主播 标题.ts");
        for index in [0u32, 1, 999, 1000] {
            std::fs::write(dir.join(format!("主播 标题_part{index:03}.ts")), b"x").unwrap();
        }
        std::fs::write(dir.join("主播 标题_part000.flv"), b"x").unwrap();
        std::fs::write(dir.join("主播 标题_part001.backup.ts"), b"x").unwrap();
        let found = existing_segment_outputs(&base, OutputContainer::Ts);
        let names: Vec<_> = found
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "主播 标题_part000.ts",
                "主播 标题_part001.ts",
                "主播 标题_part999.ts",
                "主播 标题_part1000.ts",
            ]
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod recording_account_tests {
    use super::*;

    #[test]
    fn account_play_info_origin_and_redirects_are_isolated_from_media_hosts() {
        let url = url::Url::parse(&play_info_url(42, 10000)).unwrap();
        assert_eq!(url.host_str(), Some("api.live.bilibili.com"));
        assert_eq!(url.scheme(), "https");
        assert!(!url.as_str().contains("SESSDATA"));
        let response = "HTTP/1.1 302 Found\r\nLocation: https://other.example.test/play\r\n\r\n"
            .parse::<ureq::Response>().unwrap();
        assert!(matches!(decode_play_response(Ok(response)), Err(PlayInfoError::Unavailable(_))));
        let expired = ureq::Response::new(200, "OK", r#"{"code":-101}"#).unwrap();
        assert!(matches!(decode_play_response(Ok(expired)), Err(PlayInfoError::LoginExpired)));
    }
}
