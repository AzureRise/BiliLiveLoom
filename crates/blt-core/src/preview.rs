//! Single-frame burn-in preview.
//!
//! Uses the same DanmakuFactory + FFmpeg/libass pipeline as the final Burn
//! task, but writes one PNG into the app data directory. The final output file
//! is never touched. No UI dependency: callable from worker threads/tests.

use crate::danmaku::{self, build_convert_args};
use crate::ffmpeg::build_preview_args;
use crate::fsutil::ensure_dir;
use crate::models::{PreviewSpec, Settings};
use crate::process::capture;
use crate::tools;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn absolute(path: &Path) -> Result<PathBuf, String> {
    std::path::absolute(path).map_err(|e| format!("无法解析路径 {}：{e}", path.display()))
}

fn short_error(text: &str) -> String {
    let joined = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    joined.chars().take(600).collect()
}

pub fn render_preview(data_dir: &Path, settings: &Settings, spec: &PreviewSpec) -> Result<String, String> {
    spec.validate()?;
    let video = absolute(Path::new(spec.video.trim()))?;
    let subtitle = absolute(Path::new(spec.subtitle.trim()))?;
    if !video.is_file() {
        return Err(format!("找不到预览视频：{}", video.display()));
    }
    if !subtitle.is_file() {
        return Err(format!("找不到弹幕/字幕文件：{}", subtitle.display()));
    }
    let resolved = tools::resolve(settings);
    let ffmpeg = resolved.ffmpeg()?.to_path_buf();
    let tmp = data_dir.join("tmp").join(format!("preview-{}", uuid::Uuid::new_v4().simple()));
    ensure_dir(&tmp).map_err(|e| format!("无法创建预览临时目录：{e}"))?;
    let result = (|| -> Result<String, String> {
        let ext = subtitle
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        let is_srt = ext == "srt";
        let subtitle_relative = if is_srt { "preview.srt" } else { "preview.ass" };
        let staged = tmp.join(subtitle_relative);
        if ext == "xml" {
            let factory = resolved.danmaku_factory()?;
            let blacklist_text = danmaku::blacklist_text(&spec.danmaku);
            let blacklist_path = tmp.join("blacklist.txt");
            if let Some(text) = &blacklist_text {
                fs::write(&blacklist_path, text).map_err(|e| format!("无法写弹幕黑名单：{e}"))?;
            }
            let args = build_convert_args(&subtitle, &staged, &spec.danmaku, blacklist_text.as_ref().map(|_| blacklist_path.as_path()))?;
            let mut cmd = Command::new(factory);
            cmd.args(&args);
            let (outcome, _stdout, stderr) = capture(cmd)?;
            if !outcome.success {
                return Err(format!(
                    "DanmakuFactory 生成预览弹幕失败（退出码 {:?}）：{}",
                    outcome.code,
                    short_error(&stderr)
                ));
            }
        } else {
            let text = fs::read_to_string(&subtitle).map_err(|e| format!("无法读取字幕文件：{e}"))?;
            let shift = spec.subtitle_offset_seconds;
            let shifted = if shift.abs() < 1e-9 {
                text
            } else if is_srt {
                danmaku::shift_srt(&text, shift)?
            } else {
                danmaku::shift_ass(&text, shift)?
            };
            // Strip a UTF-8 BOM if present; libass otherwise sees it as text.
            let shifted = shifted.strip_prefix('\u{feff}').unwrap_or(&shifted).to_string();
            fs::write(&staged, shifted).map_err(|e| format!("无法准备预览字幕：{e}"))?;
        }
        if ext == "xml" {
            // XML-generated ASS is aligned to the source clock. Apply the same
            // subtitle offset as final Burn. FFmpeg's `-copyts` preserves the
            // source clock through `-ss`, so libass scroll/fade animations are
            // evaluated at the real position in their timeline.
            let shift = spec.subtitle_offset_seconds;
            if shift.abs() >= 1e-9 {
                let text = fs::read_to_string(&staged).map_err(|e| format!("无法读取生成的 ASS：{e}"))?;
                let shifted = danmaku::shift_ass(&text, shift)?;
                fs::write(&staged, shifted).map_err(|e| format!("无法写入预览字幕：{e}"))?;
            }
        }

        let previews = data_dir.join("previews");
        ensure_dir(&previews).map_err(|e| format!("无法创建预览目录：{e}"))?;
        let output = previews.join(format!("preview-{}.png", uuid::Uuid::new_v4().simple()));
        let mut effective = spec.clone();
        effective.video = video.to_string_lossy().into_owned();
        if !spec.fonts_dir.trim().is_empty() {
            effective.fonts_dir = absolute(Path::new(spec.fonts_dir.trim()))?.to_string_lossy().into_owned();
        }
        let args = build_preview_args(&effective, subtitle_relative, &output)?;
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(&args).current_dir(&tmp);
        let (outcome, _stdout, stderr) = capture(cmd)?;
        if !outcome.success {
            let _ = fs::remove_file(&output);
            return Err(format!(
                "预览帧生成失败（退出码 {:?}）：{}",
                outcome.code,
                short_error(&stderr)
            ));
        }
        let meta = fs::metadata(&output).map_err(|_| "FFmpeg 没有生成预览帧；请检查预览时间是否超出视频时长，或字幕是否有效。".to_string())?;
        if meta.len() == 0 {
            let _ = fs::remove_file(&output);
            return Err("FFmpeg 生成的预览帧为空。".into());
        }
        Ok(output.to_string_lossy().into_owned())
    })();
    let _ = fs::remove_dir_all(&tmp);
    if result.is_ok() {
        prune_previews(&data_dir.join("previews"), 12);
    }
    result
}

fn prune_previews(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            let name = path.file_name()?.to_string_lossy();
            if !name.starts_with("preview-") || !name.ends_with(".png") {
                return None;
            }
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_validation_rejects_bad_times_and_formats() {
        let mut spec = PreviewSpec::default();
        assert!(spec.validate().is_err());
        spec.video = "C:/video.mp4".into();
        spec.subtitle = "C:/danmaku.xml".into();
        assert!(spec.validate().is_ok());
        spec.time_seconds = -1.0;
        assert!(spec.validate().is_err());
        spec.time_seconds = f64::NAN;
        assert!(spec.validate().is_err());
        spec.time_seconds = 1.0;
        spec.subtitle = "C:/notes.txt".into();
        assert!(spec.validate().is_err());
        spec.subtitle = "C:/captions.srt".into();
        assert!(spec.validate().is_ok());
    }
}
