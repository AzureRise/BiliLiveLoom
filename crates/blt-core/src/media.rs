//! FFprobe-backed metadata and the local media library scanner.

use crate::process::capture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm", "avi"];
pub const AUDIO_EXTENSIONS: &[&str] = &["mp3", "m4a", "flac", "wav", "ogg", "opus", "aac"];
pub const SUBTITLE_EXTENSIONS: &[&str] = &["ass", "ssa", "srt"];
pub const DANMAKU_EXTENSIONS: &[&str] = &["xml", "json"];
pub const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MediaInfo {
    pub path: String,
    pub name: String,
    pub extension: String,
    /// video, audio, subtitle, danmaku, image, other
    pub kind: String,
    pub size_bytes: u64,
    pub modified_epoch_ms: Option<u64>,
    pub duration_seconds: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: String,
    pub audio_codec: String,
    pub fps: Option<f64>,
    pub bit_rate: Option<u64>,
    pub probe_error: Option<String>,
}

pub fn classify_extension(ext: &str) -> &'static str {
    let ext = ext.trim_start_matches('.').to_ascii_lowercase();
    if VIDEO_EXTENSIONS.contains(&ext.as_str()) {
        "video"
    } else if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
        "audio"
    } else if SUBTITLE_EXTENSIONS.contains(&ext.as_str()) {
        "subtitle"
    } else if DANMAKU_EXTENSIONS.contains(&ext.as_str()) {
        "danmaku"
    } else if IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        "image"
    } else {
        "other"
    }
}

pub fn kind_label(kind: &str) -> &'static str {
    match kind {
        "video" => "视频",
        "audio" => "音频",
        "subtitle" => "字幕",
        "danmaku" => "弹幕",
        "image" => "图片",
        _ => "其他",
    }
}

pub fn is_supported_media(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let kind = classify_extension(&ext);
    // `.json` is only listed when its stem hints at a danmaku file.
    if ext == "json" {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        return stem.contains("danmu") || stem.contains("danmaku");
    }
    kind != "other"
}

fn parse_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_f64().map(|v| v.max(0.0) as u64)),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn parse_f64(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

fn parse_rate(value: Option<&Value>) -> Option<f64> {
    let text = value?.as_str()?;
    let mut parts = text.split('/');
    let num: f64 = parts.next()?.parse().ok()?;
    let den: f64 = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1.0);
    if den > 0.0 && num > 0.0 {
        Some(num / den)
    } else {
        None
    }
}

pub fn parse_ffprobe_json(path: &Path, text: &str, size_bytes: u64) -> Result<MediaInfo, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| format!("FFprobe 返回了无效 JSON：{e}"))?;
    let streams = value.get("streams").and_then(Value::as_array).cloned().unwrap_or_default();
    let format = value.get("format").cloned().unwrap_or(Value::Null);
    let video = streams.iter().find(|s| s.get("codec_type").and_then(Value::as_str) == Some("video"));
    let audio = streams.iter().find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"));
    let duration = parse_f64(format.get("duration"))
        .or_else(|| streams.iter().find_map(|s| parse_f64(s.get("duration"))));
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let mut info = MediaInfo {
        path: path.to_string_lossy().into_owned(),
        name: path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        kind: classify_extension(&extension).to_string(),
        extension,
        size_bytes,
        duration_seconds: duration,
        width: video.and_then(|v| parse_u64(v.get("width")).map(|n| n as u32)),
        height: video.and_then(|v| parse_u64(v.get("height")).map(|n| n as u32)),
        video_codec: video
            .and_then(|v| v.get("codec_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        audio_codec: audio
            .and_then(|v| v.get("codec_name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        fps: video.and_then(|v| parse_rate(v.get("avg_frame_rate")).or_else(|| parse_rate(v.get("r_frame_rate")))),
        bit_rate: parse_u64(format.get("bit_rate")),
        modified_epoch_ms: None,
        probe_error: None,
    };
    if info.kind == "video" || info.kind == "audio" {
        if duration.is_none() && video.is_none() && audio.is_none() {
            return Err("FFprobe 未找到可用的音视频流".into());
        }
    }
    info.modified_epoch_ms = fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    Ok(info)
}

pub fn probe_media(ffprobe: &Path, path: &Path) -> Result<MediaInfo, String> {
    let meta = fs::metadata(path).map_err(|e| format!("无法读取文件信息：{e}"))?;
    if !meta.is_file() {
        return Err("不是文件".into());
    }
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    let kind = classify_extension(&extension);
    let (outcome, stdout, stderr) = capture({
        let mut cmd = Command::new(ffprobe);
        cmd.args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path);
        cmd
    })?;
    if !outcome.success {
        return Err(if stderr.trim().is_empty() {
            format!("FFprobe 退出码 {:?}", outcome.code)
        } else {
            stderr.lines().last().unwrap_or("FFprobe 探测失败").chars().take(240).collect()
        });
    }
    let mut info = parse_ffprobe_json(path, &stdout, meta.len())?;
    info.kind = kind.to_string();
    Ok(info)
}

pub fn probe_duration(ffprobe: &Path, path: &Path) -> Result<f64, String> {
    let info = probe_media(ffprobe, path)?;
    info.duration_seconds
        .filter(|d| d.is_finite() && *d > 0.0)
        .ok_or_else(|| format!("无法读取媒体时长：{}", path.display()))
}

/// Quick file entry for non-probeable files (XML/ASS/SRT).
pub fn quick_file_info(path: &Path) -> Option<MediaInfo> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    Some(MediaInfo {
        path: path.to_string_lossy().into_owned(),
        name: path.file_name()?.to_string_lossy().into_owned(),
        kind: classify_extension(&extension).to_string(),
        extension,
        size_bytes: meta.len(),
        modified_epoch_ms: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64),
        ..Default::default()
    })
}

/// Breadth-first scan of supported files. Skips symlinks and caps the number of
/// visited directories and returned files so a mistaken drive root cannot lock
/// the application or allocate unbounded memory.
pub fn scan_directory(
    ffprobe: Option<&Path>,
    root: &Path,
    recursive: bool,
    max_files: usize,
    max_dirs: usize,
) -> Result<(Vec<MediaInfo>, String), String> {
    if !root.is_dir() {
        return Err(format!("目录不存在：{}", root.display()));
    }
    let max_files = max_files.clamp(1, 5000);
    let mut queue: VecDeque<PathBuf> = VecDeque::from([root.to_path_buf()]);
    let mut visited = 0usize;
    let mut files: Vec<PathBuf> = Vec::new();
    let mut notes = Vec::new();
    while let Some(dir) = queue.pop_front() {
        if visited >= max_dirs {
            notes.push(format!("已扫描 {max_dirs} 个目录，其余目录未展开"));
            break;
        }
        visited += 1;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                notes.push(format!("无法读取 {}：{err}", dir.display()));
                continue;
            }
        };
        let mut children = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else { continue };
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                if recursive {
                    children.push(path);
                }
            } else if file_type.is_file() && is_supported_media(&path) {
                files.push(path);
            }
        }
        children.sort();
        queue.extend(children);
    }
    files.sort();
    let truncated = files.len() > max_files;
    files.truncate(max_files);
    if truncated {
        notes.push(format!("仅显示前 {max_files} 个支持的媒体文件"));
    }
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        let kind = classify_extension(&ext);
        if matches!(kind, "video" | "audio") {
            if let Some(probe) = ffprobe {
                match probe_media(probe, &path) {
                    Ok(info) => out.push(info),
                    Err(err) => {
                        let mut info = quick_file_info(&path).unwrap_or_default();
                        info.probe_error = Some(err);
                        out.push(info);
                    }
                }
            } else {
                let mut info = quick_file_info(&path).unwrap_or_default();
                info.probe_error = Some("FFprobe 不可用，未读取时长和编码".into());
                out.push(info);
            }
        } else if let Some(info) = quick_file_info(&path) {
            out.push(info);
        }
    }
    Ok((out, notes.join("；")))
}

/// Build a sibling-friendly default output path in `output_dir`.
pub fn suggested_output(input: &Path, output_dir: &Path, suffix: &str, extension: &str) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "output".into());
    output_dir.join(format!("{stem}{suffix}.{extension}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ffprobe_fixture_with_fractional_fps() {
        let dir = std::env::temp_dir();
        let fake = dir.join("fixture.mp4");
        let text = r#"{
          "streams": [
            {"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"avg_frame_rate":"30000/1001","duration":"12.5"},
            {"codec_type":"audio","codec_name":"aac","duration":"12.4"}
          ],
          "format": {"duration":"12.5","bit_rate":"4200000"}
        }"#;
        let info = parse_ffprobe_json(&fake, text, 1024).unwrap();
        assert_eq!(info.width, Some(1920));
        assert_eq!(info.video_codec, "h264");
        assert_eq!(info.audio_codec, "aac");
        assert!((info.fps.unwrap() - 29.97).abs() < 0.01);
        assert!((info.duration_seconds.unwrap() - 12.5).abs() < f64::EPSILON);
    }

    #[test]
    fn extension_classification_is_case_insensitive() {
        assert_eq!(classify_extension("MP4"), "video");
        assert_eq!(classify_extension("XML"), "danmaku");
        assert_eq!(classify_extension("srt"), "subtitle");
        assert_eq!(classify_extension("exe"), "other");
    }

    #[test]
    fn scan_skips_unsupported_and_respects_limit() {
        let dir = std::env::temp_dir().join(format!("blt-scan-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("nested")).unwrap();
        fs::write(dir.join("a.xml"), b"<i/>").unwrap();
        fs::write(dir.join("b.txt"), b"no").unwrap();
        fs::write(dir.join("nested/c.ass"), b"[Script Info]").unwrap();
        let (non_recursive, _) = scan_directory(None, &dir, false, 50, 50).unwrap();
        assert_eq!(non_recursive.len(), 1);
        let (recursive, _) = scan_directory(None, &dir, true, 50, 50).unwrap();
        assert_eq!(recursive.len(), 2);
        let (limited, note) = scan_directory(None, &dir, true, 1, 50).unwrap();
        assert_eq!(limited.len(), 1);
        assert!(note.contains("仅显示"));
        let _ = fs::remove_dir_all(&dir);
    }
}
