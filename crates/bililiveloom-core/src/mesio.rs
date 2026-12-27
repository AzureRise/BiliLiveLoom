//! mesio CLI (rust-srec) live FLV recording helpers.
//!
//! mesio is invoked once per room with a resolved stream URL and writes the
//! FLV into our pre-computed output path. It has no control API: the process
//! runs until the stream ends, a stall timeout fires, or we stop it. The
//! supervisor in backend.rs owns scheduling/retries; this module only builds
//! arguments and checks compatibility.

use crate::ffmpeg_recorder::{StreamChoice, RECORD_REFERER, RECORD_USER_AGENT};
use crate::models::RecorderStreamFormat;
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

/// Mirrors mesio's `sanitize_filename` for a final, already percent-free stem.
pub fn mesio_final_stem(stem: &str) -> String {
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
    let trimmed = out.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() {
        "output".to_string()
    } else {
        cap_stem(trimmed, MAX_FILENAME_STEM_BYTES)
    }
}

fn output_dir_and_stem(path: &Path) -> (PathBuf, String) {
    (
        path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf(),
        mesio_final_stem(&path.file_stem().unwrap_or_default().to_string_lossy()),
    )
}

/// The exact path mesio's writer will open for a candidate rendered path.
pub fn final_output_path(candidate: &Path) -> PathBuf {
    let (dir, stem) = output_dir_and_stem(candidate);
    dir.join(format!("{stem}.flv"))
}

/// Like the FFmpeg supervisor's unique path, but keeps every returned stem
/// within mesio's 200-byte limit after adding a collision suffix so mesio
/// does not truncate it again and diverge from the recorded path.
pub fn unique_final_output_path(candidate: &Path) -> PathBuf {
    let (dir, base) = output_dir_and_stem(candidate);
    for index in 0..10_000u32 {
        let suffix = if index == 0 { String::new() } else { format!(" ({})", index + 1) };
        let mut stem = if base.len() + suffix.len() > MAX_FILENAME_STEM_BYTES {
            cap_stem(&base, MAX_FILENAME_STEM_BYTES - suffix.len())
        } else {
            base.clone()
        };
        stem.push_str(&suffix);
        let path = dir.join(format!("{stem}.flv"));
        if !path.exists() {
            return path;
        }
    }
    final_output_path(candidate)
}

/// mesio argv (without the executable) for a live FLV recording.
///
/// Mirrors the upstream BiliLive-Tools invocation: repair pipeline enabled,
/// no log file, aggressive stall/startup timeouts, proxy disabled (direct
/// connection), Bilibili headers, then the pre-computed output directory and
/// file stem followed by the resolved stream URL.
pub fn record_args(choice: &StreamChoice, output: &Path) -> Vec<String> {
    let dir = output.parent().unwrap_or_else(|| Path::new("."));
    let stem = output.file_stem().unwrap_or_default().to_string_lossy().into_owned();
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
        format!("--output-dir={}", dir.to_string_lossy()),
        format!("--name={stem}"),
        choice.url.clone(),
    ]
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
}
