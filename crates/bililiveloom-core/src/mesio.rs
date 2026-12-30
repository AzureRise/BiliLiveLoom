//! mesio CLI (rust-srec) live FLV recording helpers.
//!
//! mesio is invoked once per room with a resolved stream URL and writes FLV
//! into our pre-computed output path. It has no control API: the process runs
//! until the stream ends, a stall timeout fires, or we stop it. The supervisor
//! in backend.rs owns scheduling/retries; this module only builds arguments,
//! checks compatibility and predicts/enumerates output paths.
//!
//! Scope and output contract:
//! - mesio can only record FLV here: the target must be explicit FLV or `Auto`,
//!   and the chosen source must be FLV (`choice.format == "flv"`). TS/MKV/MP4
//!   targets, HLS/fMP4 sources and `only_audio` are rejected; mesio cannot
//!   remux or strip video.
//! - Without limits the single-file name is `<stem>.flv` ([`record_args`] keeps
//!   that legacy behavior).
//! - Time limits (`RecorderSegmentMode::Time`) use `--fix -d <seconds>s` with
//!   `--name=<base>_part%i`. mesio expands `%i` to the zero-based part index
//!   (`000`, `001`, …), so parts are exactly `<base>_partNNN.flv`; that is the
//!   only URL-mode naming that lets the host predict every emitted path without
//!   parsing logs. `-d` is keyframe-granular: a part ends at the first keyframe
//!   at/after the threshold, so a 5 s limit can produce 6 s parts. It is not a
//!   hard duration cap. `--fix` is required for `-d` to take effect.
//! - mesio's stem sanitization runs after template expansion and caps the stem
//!   at 200 UTF-8 bytes. [`mesio_segment_stem`] therefore reserves room for
//!   `_part` plus any `u32` index (10 digits), so the part suffix can never be
//!   truncated away. Predict parts with [`segment_output_path`] /
//!   [`segment_output_paths`], discover existing ones with
//!   [`existing_segment_outputs`], and reserve a collision-free base with
//!   [`unique_segment_output_path`] (mesio otherwise renames a colliding part
//!   by appending `-dupNNNN`, e.g. `title_part000-dup0001.flv`).
//! - Size limits do not use mesio's `-m`: it is not a hard cap (a 250 KB limit
//!   produced ~402–408 KB parts in phase-0 because rotation is keyframe-aligned
//!   and every part carries a large metadata/index area). Instead
//!   [`record_args_streaming`] runs the repair/download pipeline with
//!   `-O stdout` (no `-o/--name/-d/-m`), and the supervisor feeds that FLV
//!   stream into the host FLV-pipe splitter, exactly like FFmpeg Size mode.
//!   A phase-1 spike verified valid live FLV on stdout with logs only on
//!   stderr (20.023 s H.264/AAC, 300/863 frames, incremental output, raw bytes
//!   identical to the source; hard-kill output is a valid partial FLV whose
//!   truncated final tag the splitter discards). Native mesio Size therefore
//!   produces `<base>_partNNN.flv` parts under our naming rules.
//! - Local-file repair ignores `--name` and writes `<input stem>_pNNN.flv`; it
//!   is not routed through the URL-mode naming helpers.

use crate::ffmpeg_recorder::{StreamChoice, RECORD_REFERER, RECORD_USER_AGENT};
use crate::models::{RecorderOutputFormat, RecorderSegmentMode, RecorderStreamFormat};
use std::path::{Path, PathBuf};

/// Fail fast when the FLV media stream stops producing tags. mesio defaults to
/// 90s, which is far longer than a live room usually takes to notice a stall.
pub const MESIO_STALL_TIMEOUT: &str = "8s";
/// Startup timeout in seconds for connect/playlist fetch.
pub const MESIO_STARTUP_TIMEOUT: &str = "8";

/// mesio selects the container from the stream; our supervisor only supports
/// its FLV output (the domain path and per-room format expectations are FLV).
pub fn supports_stream_format(format: RecorderStreamFormat) -> bool {
    matches!(format, RecorderStreamFormat::Auto | RecorderStreamFormat::Flv | RecorderStreamFormat::FlvOnly)
}

/// mesio's writer runs the final stem through a percent-template expansion
/// (both `expand_name_url` and `expand_filename_template`: `%u`, `%i`, date
/// tokens, `%%`) and then `sanitize_filename`. A title containing `%i` or a
/// stem longer than 200 UTF-8 bytes would be renamed behind our back, so we
/// reproduce that final transformation here and record the same path.
const MAX_FILENAME_STEM_BYTES: usize = 200;
const TRUNCATION_MARKER: &str = "...";
const SEGMENT_INFIX: &str = "_part";
/// `%i` renders with at least three digits (`{index:03}`); reserving ten digits
/// covers every index a `u32` sequence counter can reach.
const SEGMENT_INDEX_DIGITS: usize = 10;
/// Longest base stem that still leaves room for `_part` + any index within
/// mesio's 200-byte final-stem cap after template expansion.
const SEGMENT_STEM_BYTES: usize = MAX_FILENAME_STEM_BYTES - SEGMENT_INFIX.len() - SEGMENT_INDEX_DIGITS;

fn floor_boundary(text: &str, max: usize) -> usize {
    let mut end = max.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn cap_stem(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let keep = limit.saturating_sub(TRUNCATION_MARKER.len());
    let mut out = text[..floor_boundary(text, keep)].to_string();
    out.push_str(TRUNCATION_MARKER);
    out
}

/// Percent-neutralization and invalid-character replacement shared by the
/// single-file and segmented stem sanitizers.
fn clean_stem(stem: &str) -> String {
    // A literal ASCII `%` must not reach mesio's template engine (`%%u`
    // would still be eaten by expand_name_url's `%u` replacement first).
    let no_template: String = stem.chars().map(|c| if c == '%' { '％' } else { c }).collect();
    let mut out = String::with_capacity(no_template.len());
    for c in no_template.chars() {
        if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c < ' ' {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    out
}

/// Mirrors mesio's `sanitize_filename` for a final, already percent-free stem,
/// capping it at `limit` UTF-8 bytes (on a character boundary) with `...`.
fn sanitize_stem(stem: &str, limit: usize) -> String {
    let out = clean_stem(stem);
    let trimmed = out.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "output".to_string()
    } else {
        cap_stem(trimmed, limit)
    }
}

/// Like [`sanitize_stem`] but for the base of `<base>_part%i`. mesio trims
/// leading/trailing dots and spaces of the *expanded* stem; the appended part
/// suffix makes the base's trailing characters internal, so only leading ones
/// are trimmed here. Keeping trailing dots also keeps a `...` cap marker stable
/// when a returned candidate path is turned back into its segment base.
fn sanitize_segment_stem(stem: &str, limit: usize) -> String {
    let out = clean_stem(stem);
    let trimmed = out.trim_start_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "output".to_string()
    } else {
        cap_stem(trimmed, limit)
    }
}

/// Mirrors mesio's `sanitize_filename` for a final, already percent-free stem.
pub fn mesio_final_stem(stem: &str) -> String {
    sanitize_stem(stem, MAX_FILENAME_STEM_BYTES)
}

/// Base stem for a segmented recording (`--name=<stem>_part%i`). It is
/// sanitized/neutralized like [`mesio_final_stem`] but capped so that the
/// expanded `<stem>_partNNN` always stays within mesio's 200-byte final-stem
/// limit, whatever index is reached. Without this reservation a long title loses
/// its part suffix (and later parts collide) when mesio truncates the expanded
/// name.
pub fn mesio_segment_stem(stem: &str) -> String {
    sanitize_segment_stem(stem, SEGMENT_STEM_BYTES)
}

fn output_dir_and_stem(path: &Path) -> (PathBuf, String) {
    (
        path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
        mesio_final_stem(&path.file_stem().unwrap_or_default().to_string_lossy()),
    )
}

fn segment_dir_and_stem(path: &Path) -> (PathBuf, String) {
    (
        path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
        mesio_segment_stem(&path.file_stem().unwrap_or_default().to_string_lossy()),
    )
}

/// The exact path mesio's writer will open for a candidate rendered path in
/// single-file mode. For time-segmented recordings use [`segment_output_path`].
pub fn final_output_path(candidate: &Path) -> PathBuf {
    let (dir, stem) = output_dir_and_stem(candidate);
    dir.join(format!("{stem}.flv"))
}

/// Like the FFmpeg supervisor's unique path, but keeps every returned stem
/// within mesio's 200-byte limit after adding a collision suffix, and returns a
/// stem that mesio's sanitizer leaves unchanged. mesio sanitizes the name we
/// pass a second time; a `...` truncation marker is itself trailing dots and
/// would be trimmed by that pass, so the selected stem drops trailing
/// dots/spaces up front. Otherwise mesio would open a different path than the
/// one returned here.
pub fn unique_final_output_path(candidate: &Path) -> PathBuf {
    let (dir, base) = output_dir_and_stem(candidate);
    let trimmed = base.trim_end_matches(|c| c == '.' || c == ' ');
    let base = if trimmed.is_empty() { "output".to_string() } else { trimmed.to_string() };
    for index in 0..10_000u32 {
        let suffix = if index == 0 { String::new() } else { format!(" ({})", index + 1) };
        let mut stem = if base.len() + suffix.len() > MAX_FILENAME_STEM_BYTES {
            cap_stem(&base, MAX_FILENAME_STEM_BYTES - suffix.len())
        } else {
            base.clone()
        };
        stem.push_str(&suffix);
        let path = dir.join(format!("{stem}.flv"));
        // Reserve the same-base danmaku XML path together with the video (R7):
        // never reuse a base whose `.xml` already exists.
        if !path.exists() && !path.with_extension("xml").exists() {
            return path;
        }
    }
    final_output_path(candidate)
}

/// Value for mesio's `--name` option in time-segmented mode. mesio always
/// appends the container extension itself, so the template ends with `%i`
/// (never `.flv`).
pub fn segment_name_template(candidate: &Path) -> String {
    let (_, base) = segment_dir_and_stem(candidate);
    format!("{base}{SEGMENT_INFIX}%i")
}

/// Predicted path of mesio part `index`: `<parent>/<base>_partNNN.flv`, where
/// `NNN` is zero-based and zero-padded to at least three digits. `candidate` is
/// the single-file output path the supervisor would have used; its file stem
/// (after [`mesio_segment_stem`]) is the base.
pub fn segment_output_path(candidate: &Path, index: u32) -> PathBuf {
    let (dir, base) = segment_dir_and_stem(candidate);
    dir.join(format!("{base}{SEGMENT_INFIX}{index:03}.flv"))
}

/// Predicted paths for mesio part indices `0..count`. The actual number of
/// parts is only known when the recording ends.
pub fn segment_output_paths(candidate: &Path, count: u32) -> Vec<PathBuf> {
    (0..count).map(|index| segment_output_path(candidate, index)).collect()
}

/// Existing segment files for this base, ordered by part index. Files produced
/// by a colliding base (`-dupNNNN`) and non-matching names are ignored. Indices
/// need not be contiguous (for example after the supervisor has moved finalized
/// parts). A listed path may still be the part mesio is currently writing: the
/// directory alone does not tell whether a part is finalized.
pub fn existing_segment_outputs(candidate: &Path) -> Vec<PathBuf> {
    let (dir, base) = segment_dir_and_stem(candidate);
    let prefix = format!("{base}{SEGMENT_INFIX}");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue; };
        let Some(rest) = name.strip_prefix(&prefix) else { continue; };
        let Some(digits) = rest.strip_suffix(".flv") else { continue; };
        let Ok(index) = digits.parse::<u32>() else { continue; };
        // Accept exactly the rendering mesio's `{index:03}` produces (`000`,
        // `001`, ..., `999`, `1000`, ...), so `-dup0001` and malformed names
        // cannot be mistaken for parts.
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

/// Whether an entry that would collide with `base`'s segmented output exists:
/// `<base>_part*` (including `-dupNNNN` variants) or the single-file
/// `<base>.flv`. Names are compared case-insensitively (Windows semantics;
/// conservative on case-sensitive filesystems).
fn segment_base_in_use(dir: &Path, base: &str) -> bool {
    let part_prefix = format!("{base}{SEGMENT_INFIX}").to_lowercase();
    let single = format!("{base}.flv").to_lowercase();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { return false; };
        let name = name.to_lowercase();
        name.starts_with(&part_prefix) || name == single
    })
}

/// Like [`unique_final_output_path`], but for segmented naming: returns a
/// single-file-shaped candidate whose segment base is unused in its directory
/// and whose stem keeps room for the part suffix. The caller passes the returned
/// path to `record_args_with_options` in `Time` mode (which derives the same
/// base again) and predicts parts with [`segment_output_path`]. Pre-existing
/// part files would otherwise make mesio append `-dupNNNN` to the part name.
pub fn unique_segment_output_path(candidate: &Path) -> PathBuf {
    let (dir, base) = segment_dir_and_stem(candidate);
    for index in 0..10_000u32 {
        let suffix = if index == 0 { String::new() } else { format!(" ({})", index + 1) };
        let mut stem = if base.len() + suffix.len() > SEGMENT_STEM_BYTES {
            cap_stem(&base, SEGMENT_STEM_BYTES - suffix.len())
        } else {
            base.clone()
        };
        stem.push_str(&suffix);
        if !segment_base_in_use(&dir, &stem) {
            return dir.join(format!("{stem}.flv"));
        }
    }
    dir.join(format!("{base}.flv"))
}

fn record_args_with_name(
    choice: &StreamChoice,
    dir: &Path,
    name: &str,
    segment_seconds: Option<u64>,
) -> Vec<String> {
    let mut args = base_stream_args();
    args.push(format!("--output-dir={}", dir.to_string_lossy()));
    args.push(format!("--name={name}"));
    if let Some(seconds) = segment_seconds {
        // `-d` only rotates when `--fix` is active; every invocation here has it.
        args.extend(["-d".to_string(), format!("{seconds}s")]);
    }
    args.push(choice.url.clone());
    args
}

/// Pipeline guards and request headers shared by the file and streaming modes:
/// repair enabled, no log file, aggressive stall/startup timeouts, direct
/// connection and Bilibili's browser headers.
fn base_stream_args() -> Vec<String> {
    vec![
        "--fix".into(),
        "--disable-log-file".into(),
        "--flv-stall-timeout".into(),
        MESIO_STALL_TIMEOUT.into(),
        "--hls-max-stall".into(),
        MESIO_STALL_TIMEOUT.into(),
        "--connect-timeout".into(),
        MESIO_STARTUP_TIMEOUT.into(),
        "--hls-playlist-fetch-timeout".into(),
        MESIO_STARTUP_TIMEOUT.into(),
        "--no-proxy".into(),
        "-H".into(),
        format!("User-Agent: {RECORD_USER_AGENT}"),
        "-H".into(),
        format!("Referer: {RECORD_REFERER}"),
    ]
}

/// Whether a direct mesio argument is exposed for the rotation mode. `Off` and
/// `Time` (`-d`) use files; `Size` and `TimeOrSize` stream FLV to stdout for the host
/// splitter ([`record_args_streaming`]).
pub fn supports_segment_mode(mode: RecorderSegmentMode) -> bool {
    matches!(
        mode,
        RecorderSegmentMode::Off | RecorderSegmentMode::Time | RecorderSegmentMode::Size | RecorderSegmentMode::TimeOrSize
    )
}

/// mesio argv (without the executable) for streaming repaired FLV to stdout.
/// Used by the size splitter: no `--output-dir`, `--name`, `-d` or `-m`, so
/// mesio writes media only to stdout; its logs stay on stderr. Only the
/// FLV-source, non-audio-only scope of [`validate_record_request`] is accepted
/// (pass `Auto`/`Flv` as the target). The supervisor names parts itself.
pub fn record_args_streaming(choice: &StreamChoice) -> Result<Vec<String>, String> {
    validate_record_request(choice, false, RecorderOutputFormat::Flv)?;
    let mut args = base_stream_args();
    args.extend(["-O".to_string(), "stdout".to_string()]);
    args.push(choice.url.clone());
    Ok(args)
}

/// Validate a mesio recording request before spawn. mesio can only produce FLV
/// from an FLV source here: TS/MKV/MP4 targets, `only_audio`, and HLS/fMP4
/// sources are rejected. `Auto` is accepted only within that FLV-only scope.
pub fn validate_record_request(
    choice: &StreamChoice,
    only_audio: bool,
    target: RecorderOutputFormat,
) -> Result<(), String> {
    match target {
        RecorderOutputFormat::Auto | RecorderOutputFormat::Flv => {}
        other => {
            return Err(format!(
                "mesio 只能输出 FLV 容器，不能转为 {}；请改用 FFmpeg 引擎，或把输出格式设为 FLV/自动",
                other.label()
            ));
        }
    }
    if only_audio {
        return Err("mesio 不支持仅录制音频（没有仅音频参数，也不能从混合流中去除视频）；请改用 FFmpeg 引擎或关闭仅录制音频".into());
    }
    if choice.format != "flv" {
        return Err(format!(
            "mesio 当前只支持 FLV 直播源，解析到的是 {}；HLS/fMP4 的原生输出容器与命名不在支持范围内",
            choice.format
        ));
    }
    Ok(())
}

/// Format-aware mesio argv (without the executable) for a live FLV recording
/// request. `output` is the single-file output path for `Off` and the base for
/// `Time`.
///
/// * `Off` — single-file `--name=<output file stem>`, identical to legacy
///   [`record_args`] and producing [`final_output_path`] after mesio sanitizes
///   it. Pass a path already selected by [`unique_final_output_path`] (or
///   [`final_output_path`]); a stem containing `%` is rejected because mesio
///   would expand it as a template token.
/// * `Time` — `--name=<base>_part%i -d <segment_minutes * 60>s`, producing the
///   paths from [`segment_output_path`]. `segment_minutes` must be 1–1440. The
///   duration threshold is keyframe-granular and therefore approximate.
/// * `Size` — the stdout-pipe argv of [`record_args_streaming`]: mesio writes
///   repaired FLV to stdout for the host splitter (`output` is the base the
///   supervisor names parts from, not an argument to mesio). `-m` is never
///   used.
///
/// Returns an error for the invalid formats/requests listed on
/// [`validate_record_request`].
pub fn record_args_with_options(
    choice: &StreamChoice,
    output: &Path,
    only_audio: bool,
    target: RecorderOutputFormat,
    segment_mode: RecorderSegmentMode,
    segment_minutes: u32,
) -> Result<Vec<String>, String> {
    validate_record_request(choice, only_audio, target)?;
    match segment_mode {
        RecorderSegmentMode::Off => {
            let dir = output.parent().unwrap_or_else(|| Path::new("."));
            let stem = output.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if stem.contains('%') {
                return Err("mesio 会把名称里的 % 当作模板展开（%i/%u/日期等）；请先通过 unique_final_output_path（或 final_output_path）生成已净化的输出路径".into());
            }
            Ok(record_args_with_name(choice, dir, &stem, None))
        }
        RecorderSegmentMode::Time => {
            if !(1..=1440).contains(&segment_minutes) {
                return Err("录制分段的时长阈值需在 1–1440 分钟之间".into());
            }
            let (dir, _) = segment_dir_and_stem(output);
            let name = segment_name_template(output);
            Ok(record_args_with_name(
                choice,
                &dir,
                &name,
                Some(u64::from(segment_minutes) * 60),
            ))
        }
        RecorderSegmentMode::Size | RecorderSegmentMode::TimeOrSize => record_args_streaming(choice),
    }
}

/// mesio argv (without the executable) for a live FLV recording.
///
/// Mirrors the upstream BiliLive-Tools invocation: repair pipeline enabled,
/// no log file, aggressive stall/startup timeouts, proxy disabled (direct
/// connection), Bilibili headers, then the pre-computed output directory and
/// file stem followed by the resolved stream URL.
///
/// Legacy single-file entry point: it passes the output stem through verbatim
/// (callers that need mesio's sanitizing should use [`unique_final_output_path`]
/// or the format-aware [`record_args_with_options`]) and emits no limit flags.
pub fn record_args(choice: &StreamChoice, output: &Path) -> Vec<String> {
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    let stem = output.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    record_args_with_name(choice, dir, &stem, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice() -> StreamChoice {
        StreamChoice {
            url: "https://a.example/live/avc.flv?k=1".into(),
            protocol: "http_stream".into(),
            format: "flv".into(),
            codec: "avc".into(),
            qn: 10000,
        }
    }

    #[test]
    fn args_pin_output_path_headers_and_stall_guards() {
        let args = record_args(&choice(), Path::new("C:/rec/主播/2026 标题.flv"));
        assert_eq!(args[0], "--fix");
        assert!(args.contains(&"--disable-log-file".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "--flv-stall-timeout" && w[1] == MESIO_STALL_TIMEOUT));
        assert!(args.windows(2).any(|w| w[0] == "--connect-timeout" && w[1] == MESIO_STARTUP_TIMEOUT));
        assert!(args.contains(&"--no-proxy".to_string()));
        assert!(args.contains(&"--output-dir=C:/rec/主播".to_string()));
        assert!(args.contains(&"--name=2026 标题".to_string()));
        assert_eq!(args.last().unwrap(), &choice().url);
        assert!(args.windows(2).any(|w| w[0] == "-H" && w[1].starts_with("User-Agent: Mozilla/")));
        assert!(args.windows(2).any(|w| w[0] == "-H" && w[1] == "Referer: https://live.bilibili.com/"));
    }

    #[test]
    fn only_flv_formats_are_accepted_and_percent_is_neutralized() {
        assert!(supports_stream_format(RecorderStreamFormat::Auto));
        assert!(supports_stream_format(RecorderStreamFormat::Flv));
        assert!(supports_stream_format(RecorderStreamFormat::FlvOnly));
        assert!(!supports_stream_format(RecorderStreamFormat::Fmp4));
        assert!(!supports_stream_format(RecorderStreamFormat::HlsOnly));
    }

    #[test]
    fn final_path_matches_mesio_template_and_sanitize_rules() {
        // Percent tokens from titles/rules are neutralized before mesio sees them.
        let path = final_output_path(Path::new("C:/rec/100%i%u.flv"));
        assert_eq!(path, Path::new("C:/rec/100％i％u.flv"));
        // Invalid characters, leading/trailing dots/spaces are sanitized like mesio.
        assert_eq!(mesio_final_stem("..a<b>. "), "a_b_");
        assert_eq!(mesio_final_stem(" ... "), "output");
        // A long CJK title (>200 UTF-8 bytes) is capped exactly like mesio: 197 bytes + "...".
        let long = "标".repeat(100);
        let stem = mesio_final_stem(&long);
        assert!(stem.len() <= 200);
        assert!(stem.ends_with("..."));
        assert_eq!(stem, format!("{}...", "标".repeat(65)));
    }

    #[test]
    fn unique_mesio_paths_stay_within_the_limit_and_avoid_collisions() {
        let dir = std::env::temp_dir().join(format!("blt-mesio-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = dir.join(format!("{}.flv", "标".repeat(100)));
        let first = unique_final_output_path(&candidate);
        assert!(first.file_stem().unwrap().to_string_lossy().len() <= 200);
        std::fs::write(&first, b"x").unwrap();
        let second = unique_final_output_path(&candidate);
        assert_ne!(first, second);
        let stem = second.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.as_bytes().len() <= 200, "{stem}");
        assert!(stem.ends_with(" (2)"), "{stem}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_single_file_path_is_stable_when_mesio_sanitizes_it_again() {
        let dir = std::env::temp_dir().join(format!("blt-mesio-stable-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = dir.join(format!("{}.flv", "标".repeat(100)));
        let stable = unique_final_output_path(&candidate);
        let stem = stable.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.len() <= 200 && !stem.ends_with('.'), "{stem}");
        // mesio sanitizes the name we pass; this stem must survive unchanged so
        // the file mesio opens is exactly the path returned here.
        assert_eq!(mesio_final_stem(&stem), stem);
        assert_eq!(final_output_path(&stable), stable);
        let off = record_args_with_options(
            &choice(),
            &stable,
            false,
            RecorderOutputFormat::Auto,
            RecorderSegmentMode::Off,
            90,
        )
        .unwrap();
        assert_eq!(record_args(&choice(), &stable), off);
        // A raw % would be expanded as a template token by mesio: the new
        // builder rejects it and the sanitizing helper neutralizes it.
        let raw = dir.join("100%i.flv");
        let err = record_args_with_options(&choice(), &raw, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Off, 90).unwrap_err();
        assert!(err.contains('%') && err.contains("unique_final_output_path"), "{err}");
        let safe = unique_final_output_path(&raw);
        assert_eq!(safe, dir.join("100％i.flv"));
        let safe_off = record_args_with_options(&choice(), &safe, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Off, 90).unwrap();
        assert!(safe_off.contains(&"--name=100％i".to_string()), "{safe_off:?}");
        // Time mode sanitizes the base itself, so it needs no such pre-step.
        let timed = record_args_with_options(&choice(), &raw, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Time, 90).unwrap();
        assert!(timed.contains(&"--name=100％i_part%i".to_string()), "{timed:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn format_aware_args_accept_only_flv_and_reject_other_requests() {
        let flv = choice();
        let output = Path::new("C:/rec/主播/2026 标题.flv");
        for target in [RecorderOutputFormat::Auto, RecorderOutputFormat::Flv] {
            let args = record_args_with_options(&flv, output, false, target, RecorderSegmentMode::Off, 90).unwrap();
            assert!(args.contains(&"--fix".to_string()), "{target:?}: {args:?}");
            assert!(args.contains(&"--disable-log-file".to_string()));
            assert!(args.contains(&"--name=2026 标题".to_string()), "{target:?}: {args:?}");
            assert!(!args.iter().any(|a| a == "-d" || a == "-m" || a == "--max-size"), "{target:?}: {args:?}");
            assert_eq!(args.last().unwrap(), &flv.url);
        }
        for target in [RecorderOutputFormat::Ts, RecorderOutputFormat::Mkv, RecorderOutputFormat::Mp4] {
            let err = record_args_with_options(&flv, output, false, target, RecorderSegmentMode::Off, 90).unwrap_err();
            assert!(err.contains("FLV") && err.contains("FFmpeg"), "{target:?}: {err}");
        }
        let err = record_args_with_options(&flv, output, true, RecorderOutputFormat::Flv, RecorderSegmentMode::Off, 90).unwrap_err();
        assert!(err.contains("仅录制音频"), "{err}");
        // Auto only means FLV here: HLS/fMP4 sources are outside mesio's scope.
        for format in ["ts", "fmp4"] {
            let other = StreamChoice { format: format.into(), protocol: "http_hls".into(), ..flv.clone() };
            for target in [RecorderOutputFormat::Auto, RecorderOutputFormat::Flv] {
                let err = record_args_with_options(&other, Path::new("C:/rec/a.flv"), false, target, RecorderSegmentMode::Off, 90).unwrap_err();
                assert!(err.contains("FLV 直播源") && err.contains(format), "{format}/{target:?}: {err}");
            }
        }
    }

    #[test]
    fn time_args_use_percent_i_and_predict_every_part_path() {
        let choice = choice();
        let output = Path::new("C:/rec/主播/2026 标题.flv");
        let args = record_args_with_options(&choice, output, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Time, 90).unwrap();
        assert!(args.contains(&"--fix".to_string()), "mesio needs --fix for -d to rotate: {args:?}");
        assert!(args.contains(&"--disable-log-file".to_string()));
        assert!(args.contains(&"--name=2026 标题_part%i".to_string()), "{args:?}");
        assert!(args.windows(2).any(|w| w[0] == "-d" && w[1] == "5400s"), "{args:?}");
        assert!(!args.iter().any(|a| a == "-m" || a == "--max-size" || a == "--max-duration"), "{args:?}");
        let url_at = args.iter().position(|a| a == &choice.url).unwrap();
        let d_at = args.iter().position(|a| a == "-d").unwrap();
        assert!(d_at < url_at && url_at == args.len() - 1, "{args:?}");
        // The extension must not be part of the template: mesio appends .flv.
        assert!(!args.iter().any(|a| a.contains("2026 标题.flv_part") || a.contains("2026 标题_part%i.flv")), "{args:?}");
        assert_eq!(segment_name_template(output), "2026 标题_part%i");
        assert_eq!(
            segment_output_paths(output, 3),
            vec![
                PathBuf::from("C:/rec/主播/2026 标题_part000.flv"),
                PathBuf::from("C:/rec/主播/2026 标题_part001.flv"),
                PathBuf::from("C:/rec/主播/2026 标题_part002.flv"),
            ]
        );
        assert_eq!(segment_output_path(output, 0), Path::new("C:/rec/主播/2026 标题_part000.flv"));
        assert_eq!(segment_output_path(output, 7), Path::new("C:/rec/主播/2026 标题_part007.flv"));
        assert_eq!(segment_output_path(output, 999), Path::new("C:/rec/主播/2026 标题_part999.flv"));
        assert_eq!(segment_output_path(output, 1000), Path::new("C:/rec/主播/2026 标题_part1000.flv"));
        // Off keeps the single-file legacy shape and agrees with record_args for clean stems.
        let off = record_args_with_options(&choice, output, false, RecorderOutputFormat::Auto, RecorderSegmentMode::Off, 90).unwrap();
        assert_eq!(off, record_args(&choice, output));
        assert!(off.contains(&"--name=2026 标题".to_string()));
        assert!(!off.iter().any(|a| a == "-d"), "{off:?}");
    }

    #[test]
    fn size_mode_streams_to_stdout_and_never_uses_the_m_flag() {
        let choice = choice();
        let output = Path::new("C:/rec/a.flv");
        let args = record_args_with_options(&choice, output, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Size, 90).unwrap();
        assert_eq!(args, record_args_streaming(&choice).unwrap());
        assert!(args.windows(2).any(|w| w[0] == "-O" && w[1] == "stdout"), "{args:?}");
        assert!(args.contains(&"--fix".to_string()));
        assert!(args.contains(&"--disable-log-file".to_string()));
        assert!(args.windows(2).any(|w| w[0] == "--flv-stall-timeout" && w[1] == MESIO_STALL_TIMEOUT));
        assert!(args.windows(2).any(|w| w[0] == "-H" && w[1].starts_with("User-Agent: ")));
        assert!(!args.iter().any(|a| a == "-m" || a == "--max-size" || a == "-d" || a == "-o"), "{args:?}");
        assert!(!args.iter().any(|a| a.starts_with("--name") || a.starts_with("--output-dir")), "{args:?}");
        assert_eq!(args.last().unwrap(), &choice.url);
        // A non-FLV source, HLS, or audio-only target still cannot be served by
        // mesio's streaming mode; those requests fall back through routing.
        let hls = StreamChoice { format: "ts".into(), protocol: "http_hls".into(), ..choice.clone() };
        assert!(record_args_streaming(&hls).is_err());
        assert!(supports_segment_mode(RecorderSegmentMode::Size));
        assert!(supports_segment_mode(RecorderSegmentMode::Off));
        assert!(supports_segment_mode(RecorderSegmentMode::Time));
        // Minutes follow the settings' valid range; zero is never a threshold.
        assert!(record_args_with_options(&choice, output, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Time, 0).is_err());
        assert!(record_args_with_options(&choice, output, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Time, 1441).is_err());
        assert!(record_args_with_options(&choice, output, false, RecorderOutputFormat::Flv, RecorderSegmentMode::Time, 1440).is_ok());
    }

    #[test]
    fn segment_stems_leave_room_for_the_index_and_never_truncate_the_suffix() {
        // mesio expands %i and then sanitizes/caps the whole stem at 200 bytes,
        // so the base must reserve room for the suffix for every index.
        let long = "标".repeat(100);
        let candidate_text = format!("C:/rec/{long}.flv");
        let candidate = Path::new(&candidate_text);
        let template = segment_name_template(candidate);
        assert!(template.ends_with("_part%i"), "{template}");
        let base = template.strip_suffix("_part%i").unwrap();
        assert!(base.len() <= 185, "{} bytes", base.len());
        assert_eq!(base, mesio_segment_stem(&long));
        for index in [0u32, 7, 999, 1000, 999_999, u32::MAX] {
            let file = segment_output_path(candidate, index).file_name().unwrap().to_string_lossy().into_owned();
            let stem = file.strip_suffix(".flv").unwrap();
            assert_eq!(stem, format!("{base}_part{index:03}"), "index {index}");
            assert!(stem.len() <= 200, "index {index}: {} bytes", stem.len());
        }
        // Percent tokens from titles are neutralized; only our %i remains.
        assert_eq!(segment_name_template(Path::new("C:/rec/100%i%u.flv")), "100％i％u_part%i");
        assert_eq!(segment_output_path(Path::new("C:/rec/100%i%u.flv"), 5), Path::new("C:/rec/100％i％u_part005.flv"));
        // Invalid characters and surrounding dots/spaces follow mesio's sanitizer.
        assert_eq!(segment_name_template(Path::new("C:/rec/a<b>c|d?.flv")), "a_b_c_d__part%i");
        assert_eq!(mesio_segment_stem(" ... "), "output");
        assert_eq!(mesio_final_stem(" ... "), "output");
        // A base at the old 200-byte limit would make mesio truncate
        // "…_part000" to "…_par..." (verified with mesio 0.9.3); the reserved
        // limit keeps the suffix instead.
        let nearly_full = mesio_segment_stem(&"a".repeat(300));
        assert_eq!(nearly_full.len(), 185, "{nearly_full}");
        assert_eq!(
            segment_output_path(Path::new(&format!("C:/rec/{}.flv", "a".repeat(300))), 0).file_name().unwrap().to_string_lossy().len(),
            185 + "_part".len() + 3 + ".flv".len()
        );
        // A capped base that ends in "..." survives a path round-trip: the
        // suffix follows the dots in the expanded name, so mesio keeps them.
        let capped_path = Path::new("C:/rec/").join(format!("{nearly_full}.flv"));
        assert_eq!(mesio_segment_stem(&capped_path.file_stem().unwrap().to_string_lossy()), nearly_full);
        assert_eq!(segment_name_template(&capped_path), format!("{nearly_full}_part%i"));
    }

    #[test]
    fn existing_segment_outputs_enumerate_only_percent_i_parts() {
        let dir = std::env::temp_dir().join(format!("blt-mesio-seg-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = dir.join("标题.flv");
        let p0 = segment_output_path(&candidate, 0);
        let p1 = segment_output_path(&candidate, 1);
        let p2 = segment_output_path(&candidate, 2);
        let p3 = segment_output_path(&candidate, 3);
        for path in [&p0, &p1, &p3] {
            std::fs::write(path, b"x").unwrap();
        }
        // Not parts of this template: dup-renamed, the no-%i naming scheme,
        // another extension and an unrelated file.
        std::fs::write(dir.join("标题_part000-dup0001.flv"), b"x").unwrap();
        std::fs::write(dir.join("标题-001.flv"), b"x").unwrap();
        std::fs::write(dir.join("标题_part002.mp4"), b"x").unwrap();
        std::fs::write(dir.join("other.flv"), b"x").unwrap();
        // A gap is preserved: parts may have been moved by the supervisor.
        assert_eq!(existing_segment_outputs(&candidate), vec![p0.clone(), p1.clone(), p3.clone()]);
        std::fs::write(&p2, b"x").unwrap();
        assert_eq!(existing_segment_outputs(&candidate), vec![p0, p1, p2, p3]);
        assert!(existing_segment_outputs(&dir.join("missing-base.flv")).is_empty());
        assert!(segment_output_paths(&candidate, 0).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unique_segment_base_avoids_existing_parts_and_reserves_suffix_room() {
        let dir = std::env::temp_dir().join(format!("blt-mesio-seg-unique-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let candidate = dir.join("title.flv");
        let first = unique_segment_output_path(&candidate);
        assert_eq!(first, candidate);
        assert_eq!(segment_output_path(&first, 0), dir.join("title_part000.flv"));
        // An existing part (mesio 0.9.3 would write title_part000-dup0001.flv).
        std::fs::write(dir.join("title_part000.flv"), b"x").unwrap();
        let second = unique_segment_output_path(&candidate);
        assert_eq!(second, dir.join("title (2).flv"));
        assert_eq!(segment_output_path(&second, 0), dir.join("title (2)_part000.flv"));
        // A colliding dup variant for the new base also counts.
        std::fs::write(dir.join("title (2)_part001-dup0001.flv"), b"x").unwrap();
        let third = unique_segment_output_path(&candidate);
        assert_eq!(third, dir.join("title (3).flv"));
        // The single-file name is avoided for segmented runs too.
        std::fs::write(dir.join("title (3).flv"), b"x").unwrap();
        assert_eq!(unique_segment_output_path(&candidate), dir.join("title (4).flv"));
        // A long candidate is capped for the part suffix and the prediction
        // round-trips through the returned base.
        let long = dir.join(format!("{}.flv", "标".repeat(100)));
        let path = unique_segment_output_path(&long);
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(stem.len() <= 185, "{} bytes", stem.len());
        assert_eq!(segment_name_template(&path), format!("{stem}_part%i"));
        let part = segment_output_path(&path, 999);
        assert_eq!(part.file_name().unwrap().to_string_lossy(), format!("{stem}_part999.flv"));
        assert!(part.file_stem().unwrap().to_string_lossy().len() <= 200);
        // A long base that collides is shortened again before the suffix.
        std::fs::write(segment_output_path(&path, 0), b"x").unwrap();
        let next = unique_segment_output_path(&long);
        let next_stem = next.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(next_stem.len() <= 185, "{} bytes", next_stem.len());
        assert!(next_stem.ends_with(" (2)"), "{next_stem}");
        assert_ne!(segment_output_path(&next, 0), part);
        std::fs::remove_dir_all(&dir).ok();
    }
}
