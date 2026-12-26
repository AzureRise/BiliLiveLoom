//! Deterministic FFmpeg argument builders. These are pure functions so golden
//! tests can verify every pipeline without a GPU or a media fixture.

use crate::danmaku::escape_filter_value;
use crate::models::{
    AudioCodec, AudioExtractSpec, BurnSpec, ClipSpec, EncodeOptions, HotProgressOverlayOptions, MergeSpec,
    PreviewSpec, QualityMode, RepairSpec, TranscodeSpec, extension_lower,
};
use std::path::Path;

pub const COMMON_HEAD: &[&str] = &[
    "-hide_banner",
    "-nostdin",
    "-y",
    "-loglevel",
    "warning",
    "-nostats",
    "-progress",
    "pipe:1",
];

fn s(v: impl Into<String>) -> String {
    v.into()
}

fn push_common(args: &mut Vec<String>) {
    args.extend(COMMON_HEAD.iter().map(|v| v.to_string()));
}

fn is_mp4_family(output: &str) -> bool {
    matches!(extension_lower(output).as_str(), "mp4" | "mov" | "m4v")
}

fn push_audio(args: &mut Vec<String>, audio: AudioCodec, custom_kbps: u32) {
    match audio {
        AudioCodec::None => args.push("-an".into()),
        AudioCodec::Copy => {
            args.push("-c:a".into());
            args.push("copy".into());
        }
        other => {
            args.push("-c:a".into());
            args.push(other.ffmpeg_name().into());
            if let Some(rate) = if custom_kbps > 0 { Some(custom_kbps) } else { other.bitrate_kbps() } {
                args.push("-b:a".into());
                args.push(format!("{rate}k"));
            }
        }
    }
}

fn resolution_filter(resolution: [u32; 2]) -> String {
    let [w, h] = resolution;
    format!(
        "scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2:color=black"
    )
}

/// Append video/audio encoder arguments. `filters_present` disables zero-copy
/// QSV decode because the software filter chain needs downloaded frames.
fn push_encode(
    args: &mut Vec<String>,
    encode: &EncodeOptions,
    output: &str,
    extra_filter: Option<&str>,
    allow_hw_decode: bool,
) -> Result<(), String> {
    encode.validate()?;
    let mut filters: Vec<String> = Vec::new();
    if let Some([w, h]) = encode.resolution {
        filters.push(resolution_filter([w, h]));
    }
    if let Some(extra) = extra_filter {
        if !extra.trim().is_empty() {
            filters.push(extra.to_string());
        }
    }
    if !filters.is_empty() {
        args.push("-vf".into());
        args.push(filters.join(","));
    }
    let _ = allow_hw_decode;
    push_video_codec(args, encode, output)
}

fn push_video_codec(args: &mut Vec<String>, encode: &EncodeOptions, output: &str) -> Result<(), String> {
    if encode.encoder.is_copy() {
        args.push("-c:v".into());
        args.push("copy".into());
        push_audio(args, AudioCodec::Copy, 0);
        if is_mp4_family(output) {
            args.push("-movflags".into());
            args.push("+faststart".into());
        }
        return Ok(());
    }
    args.push("-c:v".into());
    args.push(encode.encoder.ffmpeg_name().into());
    if encode.encoder.is_10bit() {
        args.push("-pix_fmt".into());
        args.push("yuv420p10le".into());
    }
    match encode.quality {
        QualityMode::Crf { value } => {
            if encode.encoder.is_qsv() {
                args.push("-global_quality".into());
                args.push(value.to_string());
            } else if encode.encoder.is_nvenc() {
                // NVENC quality mode: VBR + constant-quality target and no
                // target bitrate ceiling (FFmpeg's documented CQ recipe).
                for flag in ["-rc", "vbr", "-cq"] {
                    args.push(flag.into());
                }
                args.push(value.to_string());
                args.push("-b:v".into());
                args.push("0".into());
            } else if encode.encoder.is_amf() {
                // AMF constant quantisation: use the same QP for I/P (and B
                // where supported) frames so the UI's CRF-like value applies
                // uniformly to all frame types.
                for flag in ["-rc", "cqp", "-qp_i"] {
                    args.push(flag.into());
                }
                args.push(value.to_string());
                args.push("-qp_p".into());
                args.push(value.to_string());
                args.push("-qp_b".into());
                args.push(value.to_string());
            } else {
                args.push("-crf".into());
                args.push(value.to_string());
            }
        }
        QualityMode::Bitrate { kbps } => {
            if encode.encoder.is_amf() {
                args.push("-rc".into());
                args.push("cbr".into());
            }
            args.push("-b:v".into());
            args.push(format!("{kbps}k"));
        }
    }
    if !encode.preset.trim().is_empty() {
        // AMF calls its speed/quality selector "-quality"; other encoders use
        // FFmpeg's generic "-preset".
        args.push(if encode.encoder.is_amf() { "-quality".into() } else { "-preset".into() });
        args.push(encode.preset.clone());
    }
    push_audio(args, encode.audio, encode.audio_bitrate_kbps);
    if encode.fps > 0 {
        args.push("-r".into());
        args.push(encode.fps.to_string());
    }
    if is_mp4_family(output) {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    Ok(())
}

fn push_qsv_decode(args: &mut Vec<String>, encode: &EncodeOptions, filters_present: bool) {
    if encode.hardware_decode && encode.encoder.is_qsv() && !filters_present && !encode.encoder.is_copy() {
        args.extend(
            [
                "-init_hw_device",
                "qsv=hw",
                "-filter_hw_device",
                "hw",
                "-hwaccel",
                "qsv",
                "-hwaccel_output_format",
                "qsv",
            ]
            .iter()
            .map(|v| v.to_string()),
        );
    }
}

fn push_trim(args: &mut Vec<String>, start: f64, duration: Option<f64>) {
    if start > 0.0 {
        args.push("-ss".into());
        args.push(format!("{start:.3}"));
    }
    if let Some(d) = duration {
        args.push("-t".into());
        args.push(format!("{d:.3}"));
    }
}

fn push_optional_trim(args: &mut Vec<String>, start: f64, duration: Option<f64>) {
    if start > 0.0 || duration.is_some() {
        push_trim(args, start, duration);
    }
}

pub fn build_transcode_args(spec: &TranscodeSpec, output: &Path) -> Result<Vec<String>, String> {
    spec.encode.validate()?;
    let mut args = Vec::new();
    push_common(&mut args);
    let has_filter = spec.encode.resolution.is_some();
    push_qsv_decode(&mut args, &spec.encode, has_filter);
    if spec.trim_start > 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", spec.trim_start));
    }
    args.push("-i".into());
    args.push(spec.input.clone());
    if let Some(d) = spec.trim_duration {
        args.push("-t".into());
        args.push(format!("{d:.3}"));
    }
    args.push("-map".into());
    args.push("0:v:0".into());
    if spec.encode.audio != AudioCodec::None {
        args.push("-map".into());
        args.push("0:a:0?".into());
    }
    push_encode(&mut args, &spec.encode, &s(output.to_string_lossy()), None, true)?;
    args.push(s(output.to_string_lossy()));
    Ok(args)
}

pub fn build_burn_args(
    spec: &BurnSpec,
    output: &Path,
    subtitle_relative: &str,
) -> Result<Vec<String>, String> {
    spec.encode.validate()?;
    if spec.encode.encoder.is_copy() {
        return Err("弹幕压制必须重新编码视频，不能使用仅封装".into());
    }
    if !(0.0..=3600.0).contains(&spec.subtitle_offset_seconds.abs()) || !spec.subtitle_offset_seconds.is_finite() {
        return Err("字幕偏移需在 ±3600 秒之间".into());
    }
    let ext = extension_lower(&spec.subtitle);
    let mut filter = if ext == "srt" {
        format!("subtitles=filename={subtitle_relative}")
    } else {
        format!("ass=filename={subtitle_relative}")
    };
    if !spec.fonts_dir.trim().is_empty() {
        filter.push_str(":fontsdir=");
        filter.push_str(&escape_filter_value(spec.fonts_dir.trim()));
    }
    let mut args = Vec::new();
    push_common(&mut args);
    args.push("-i".into());
    args.push(spec.input.clone());
    args.push("-map".into());
    args.push("0:v:0".into());
    if spec.encode.audio != AudioCodec::None {
        args.push("-map".into());
        args.push("0:a:0?".into());
    }
    push_encode(
        &mut args,
        &spec.encode,
        &s(output.to_string_lossy()),
        Some(&filter),
        false,
    )?;
    // Output-side trim keeps the ASS clock aligned with the original source
    // timestamps while publishing only the selected range.
    push_optional_trim(&mut args, spec.trim_start, spec.trim_duration);
    args.push(s(output.to_string_lossy()));
    Ok(args)
}

/// Number of progress animation frames upstream uses for the overlay xfade.
pub fn burn_overlay_steps(width: u32, duration: f64, interval: f64) -> Result<u32, String> {
    if !duration.is_finite() || duration <= 0.0 {
        return Err("无法读取视频时长，不能生成高能进度叠加".into());
    }
    if !(100..=8000).contains(&width) {
        return Err(format!("视频宽度 {width} 超出高能进度支持范围（100–8000）"));
    }
    if !interval.is_finite() || interval <= 0.0 {
        return Err("高能进度采样间隔必须大于 0".into());
    }
    let steps = (width as f64)
        .min(duration.ceil())
        .min(100.0_f64.max((duration / interval).ceil()))
        .max(1.0);
    Ok(steps as u32)
}

/// Burn-in FFmpeg args with an animated hot-progress bar at the bottom.
/// Mirrors the upstream filter chain: the double-height PNG is split into an
/// unplayed (top) and played (bottom) layer, wiped left-to-right, then its
/// frame timestamps are stretched to the clip duration and overlaid.
pub fn build_burn_overlay_args(
    spec: &BurnSpec,
    output: &Path,
    subtitle_relative: &str,
    progress_relative: &str,
    video_width: u32,
    video_duration: f64,
    progress_start_seconds: f64,
) -> Result<Vec<String>, String> {
    spec.encode.validate()?;
    if spec.encode.encoder.is_copy() {
        return Err("弹幕压制必须重新编码视频，不能使用仅封装".into());
    }
    if !(0.0..=3600.0).contains(&spec.subtitle_offset_seconds.abs()) || !spec.subtitle_offset_seconds.is_finite() {
        return Err("字幕偏移需在 ±3600 秒之间".into());
    }
    let overlay: &HotProgressOverlayOptions = spec.hot_progress_overlay.as_ref().ok_or("未启用高能进度叠加")?;
    overlay.validate()?;
    if !progress_start_seconds.is_finite() || progress_start_seconds < 0.0 {
        return Err("高能进度叠加起点必须为非负有限秒数".into());
    }
    let steps = burn_overlay_steps(video_width, video_duration, overlay.interval_seconds)?;
    // `steps` controls activity-bucket density in the PNG; it is often tiny
    // for short clips (e.g. 2 for 1.2s). Use at least 30 wipe frames and
    // divide the timeline by wipe_frames+1 so xfade's final fully-wiped
    // frame N=wipe_frames is emitted BEFORE the clip ends (100% reachable).
    let wipe_frames = steps.max(30);
    let ext = extension_lower(&spec.subtitle);
    let mut subtitle_filter = if ext == "srt" {
        format!("subtitles=filename={subtitle_relative}")
    } else {
        format!("ass=filename={subtitle_relative}")
    };
    if !spec.fonts_dir.trim().is_empty() {
        subtitle_filter.push_str(":fontsdir=");
        subtitle_filter.push_str(&escape_filter_value(spec.fonts_dir.trim()));
    }
    let mut base_filters: Vec<String> = Vec::new();
    if let Some([w, h]) = spec.encode.resolution {
        base_filters.push(resolution_filter([w, h]));
    }
    base_filters.push(subtitle_filter);
    let progress_setpts = if progress_start_seconds > 0.0 {
        format!("N*{duration}/{wipe_frames}/TB+{progress_start_seconds:.6}/TB", duration = format!("{video_duration:.6}"), wipe_frames = wipe_frames + 1)
    } else {
        format!("N*{duration}/{wipe_frames}/TB", duration = format!("{video_duration:.6}"), wipe_frames = wipe_frames + 1)
    };
    let graph = format!(
        "[1:v]format=gbrap,loop=loop=-1:size=1,split[hp_top][hp_bot];\
[hp_top]crop=iw:ih/2:0:0[hp_unplayed];\
[hp_bot]crop=iw:ih/2:0:ih/2[hp_played];\
[hp_unplayed][hp_played]xfade=transition=wiperight:duration=1,settb=AVTB,setpts={progress_setpts}[hp_progress];\
[0:v:0]{base}[hp_vbase];[hp_vbase][hp_progress]overlay=0:H-h:shortest=1:eval=init[vout]",
        progress_setpts = progress_setpts,
        base = base_filters.join(","),
    );
    let mut args = Vec::new();
    push_common(&mut args);
    args.push("-i".into());
    args.push(spec.input.clone());
    args.push("-framerate".into());
    args.push(wipe_frames.to_string());
    args.push("-i".into());
    args.push(progress_relative.to_string());
    args.push("-filter_complex".into());
    args.push(graph);
    args.push("-map".into());
    args.push("[vout]".into());
    if spec.encode.audio != AudioCodec::None {
        args.push("-map".into());
        args.push("0:a:0?".into());
    }
    push_video_codec(&mut args, &spec.encode, &s(output.to_string_lossy()))?;
    // Output-side trim keeps the ASS clock aligned with the original source
    // timestamps while publishing only the selected range.
    push_optional_trim(&mut args, spec.trim_start, spec.trim_duration);
    args.push(s(output.to_string_lossy()));
    Ok(args)
}

/// One-frame preview args. `subtitle_relative` is relative to the child
/// process's temporary working directory. `-copyts` preserves source
/// timestamps through input seeking so libass sees the real clock (otherwise
/// scroll/fade animation progress would restart from frame zero).
pub fn build_preview_args(
    spec: &PreviewSpec,
    subtitle_relative: &str,
    output_png: &Path,
) -> Result<Vec<String>, String> {
    spec.validate()?;
    let ext = extension_lower(&spec.subtitle);
    let mut filter = if ext == "srt" {
        format!("subtitles=filename={subtitle_relative}")
    } else {
        format!("ass=filename={subtitle_relative}")
    };
    if !spec.fonts_dir.trim().is_empty() {
        filter.push_str(":fontsdir=");
        filter.push_str(&escape_filter_value(spec.fonts_dir.trim()));
    }
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostdin".into(),
        "-y".into(),
        "-loglevel".into(),
        "error".into(),
        "-ss".into(),
        format!("{:.3}", spec.time_seconds),
        "-copyts".into(),
        // Keep `-copyts` (needed for libass animation clocks) but normalise a
        // container's non-zero start_time so subtitle time 0 still means the
        // first frame of the source for preview purposes.
        "-start_at_zero".into(),
        "-i".into(),
        spec.video.trim().into(),
        "-map".into(),
        "0:v:0".into(),
        "-an".into(),
        "-sn".into(),
        "-dn".into(),
        "-frames:v".into(),
        "1".into(),
        "-vf".into(),
        filter,
        "-c:v".into(),
        "png".into(),
        "-f".into(),
        "image2".into(),
        output_png.to_string_lossy().into_owned(),
    ];
    Ok(args)
}

pub fn build_audio_extract_args(spec: &AudioExtractSpec, output: &Path) -> Result<Vec<String>, String> {
    if !spec.input.trim().is_empty() {
        // Input existence is checked in the worker.
    } else {
        return Err("输入文件不能为空".into());
    }
    let ext = extension_lower(&s(output.to_string_lossy()));
    if ext != spec.format.extension() {
        return Err(format!(
            "{} 输出需使用 .{} 扩展名",
            spec.format.label(),
            spec.format.extension()
        ));
    }
    if let Some((lo, hi)) = spec.format.bitrate_bounds() {
        let rate = spec.bitrate_kbps.unwrap_or_else(|| spec.format.default_bitrate());
        if !(lo..=hi).contains(&rate) {
            return Err(format!("音频码率需在 {lo}–{hi} kbps 之间"));
        }
    } else if spec.bitrate_kbps.is_some() {
        return Err("FLAC 无损格式不设置码率".into());
    }
    let mut args = Vec::new();
    push_common(&mut args);
    args.push("-i".into());
    args.push(spec.input.clone());
    args.extend(["-vn", "-sn", "-dn", "-map", "0:a:0", "-c:a", spec.format.codec()].iter().map(|v| v.to_string()));
    if let Some(rate) = spec.bitrate_kbps {
        args.push("-b:a".into());
        args.push(format!("{rate}k"));
    }
    if matches!(spec.format, crate::models::AudioFormat::Aac) {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push(s(output.to_string_lossy()));
    Ok(args)
}

pub fn build_merge_args(
    spec: &MergeSpec,
    list_file: &Path,
    output: &Path,
) -> Result<Vec<String>, String> {
    if spec.inputs.len() < 2 {
        return Err("至少需要两个输入文件".into());
    }
    let mut args = Vec::new();
    push_common(&mut args);
    args.extend(["-f", "concat", "-safe", "0", "-i"].iter().map(|v| v.to_string()));
    args.push(s(list_file.to_string_lossy()));
    args.push("-map".into());
    args.push("0:v:0".into());
    let audio = spec.encode.as_ref().map(|e| e.audio).unwrap_or(AudioCodec::Copy);
    if audio != AudioCodec::None {
        args.push("-map".into());
        args.push("0:a:0?".into());
    }
    if let Some(encode) = &spec.encode {
        push_encode(
            &mut args,
            encode,
            &s(output.to_string_lossy()),
            None,
            false,
        )?;
    } else {
        args.extend(["-c", "copy"].iter().map(|v| v.to_string()));
        if is_mp4_family(&s(output.to_string_lossy())) {
            args.push("-movflags".into());
            args.push("+faststart".into());
        }
    }
    args.push(s(output.to_string_lossy()));
    Ok(args)
}

pub fn build_repair_args(spec: &RepairSpec, output: &Path) -> Vec<String> {
    let mut args = Vec::new();
    push_common(&mut args);
    args.extend(
        [
            "-fflags", "+genpts", "-err_detect", "ignore_err", "-i", spec.input.as_str(), "-map", "0",
            "-c", "copy", "-avoid_negative_ts", "make_zero",
        ]
        .iter()
        .map(|v| v.to_string()),
    );
    if is_mp4_family(&s(output.to_string_lossy())) {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push(s(output.to_string_lossy()));
    args
}

pub fn build_clip_args(spec: &ClipSpec, output: &Path) -> Result<Vec<String>, String> {
    if !spec.start_seconds.is_finite() || spec.start_seconds < 0.0 {
        return Err("切片起点需为 ≥0 的秒数".into());
    }
    if let Some(d) = spec.duration_seconds {
        if !d.is_finite() || d <= 0.0 {
            return Err("切片时长需大于 0 秒".into());
        }
    }
    let mut args = Vec::new();
    push_common(&mut args);
    if let Some(encode) = &spec.encode {
        encode.validate()?;
        push_qsv_decode(&mut args, encode, encode.resolution.is_some());
    }
    if spec.start_seconds > 0.0 {
        args.push("-ss".into());
        args.push(format!("{:.3}", spec.start_seconds));
    }
    args.push("-i".into());
    args.push(spec.input.clone());
    if let Some(d) = spec.duration_seconds {
        args.push("-t".into());
        args.push(format!("{d:.3}"));
    }
    args.push("-map".into());
    args.push("0:v:0".into());
    let audio = spec.encode.as_ref().map(|e| e.audio).unwrap_or(AudioCodec::Copy);
    if audio != AudioCodec::None {
        args.push("-map".into());
        args.push("0:a:0?".into());
    }
    if let Some(encode) = &spec.encode {
        push_encode(&mut args, encode, &s(output.to_string_lossy()), None, false)?;
    } else {
        args.extend(["-c", "copy", "-avoid_negative_ts", "make_zero"].iter().map(|v| v.to_string()));
        if is_mp4_family(&s(output.to_string_lossy())) {
            args.push("-movflags".into());
            args.push("+faststart".into());
        }
    }
    args.push(s(output.to_string_lossy()));
    Ok(args)
}

/// Parse one line of FFmpeg `-progress pipe:1` output into (seconds, speed).
pub fn parse_progress_line(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once('=')?;
    Some((key.trim(), value.trim()))
}

/// Effective output duration for progress calculation.
pub fn effective_duration(source_duration: Option<f64>, start: f64, duration: Option<f64>) -> Option<f64> {
    if let Some(d) = duration {
        return Some(d.max(0.001));
    }
    source_duration.map(|total| (total - start.max(0.0)).max(0.001))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{AudioFormat, DanmakuOptions, Encoder, QualityMode};

    fn encode(encoder: Encoder, quality: QualityMode) -> EncodeOptions {
        EncodeOptions {
            encoder,
            quality,
            audio: AudioCodec::Aac,
            preset: encoder.default_preset().into(),
            resolution: None,
            hardware_decode: false,
            fps: 0,
            audio_bitrate_kbps: 0,
        }
    }

    #[test]
    fn qsv_transcode_matches_expected_core_flags() {
        let mut e = encode(Encoder::HevcQsv, QualityMode::Crf { value: 25 });
        e.hardware_decode = true;
        e.preset = "medium".into();
        let spec = TranscodeSpec {
            input: "C:/录播/a b.flv".into(),
            output: "out.mp4".into(),
            encode: e,
            trim_start: 0.0,
            trim_duration: None,
            overwrite: false,
        };
        let args = build_transcode_args(&spec, Path::new("tmp/task.mp4")).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("-init_hw_device qsv=hw -filter_hw_device hw -hwaccel qsv -hwaccel_output_format qsv"));
        assert!(joined.contains("-i C:/录播/a b.flv -map 0:v:0 -map 0:a:0? -c:v hevc_qsv -global_quality 25 -preset medium -c:a aac -b:a 192k"));
        assert!(joined.contains("-movflags +faststart"));
        assert!(joined.ends_with("tmp/task.mp4"));
    }

    #[test]
    fn cpu_crf_uses_crf_not_global_quality() {
        let spec = TranscodeSpec {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            encode: encode(Encoder::H264, QualityMode::Crf { value: 20 }),
            trim_start: 1.5,
            trim_duration: Some(2.0),
            overwrite: false,
        };
        let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-ss 1.500 -i in.mp4 -t 2.000"));
        assert!(joined.contains("-c:v libx264 -crf 20 -preset veryfast"));
        assert!(!joined.contains("global_quality"));
    }

    #[test]
    fn ten_bit_cpu_encoders_emit_pix_fmt_and_keep_codec_specific_quality_ranges() {
        let mut hevc = encode(Encoder::Hevc10, QualityMode::Crf { value: 28 });
        hevc.preset = "medium".into();
        let spec = TranscodeSpec { input: "in.mp4".into(), output: "out.mp4".into(), encode: hevc.clone(), trim_start: 0.0, trim_duration: None, overwrite: false };
        let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-c:v libx265 -pix_fmt yuv420p10le -crf 28 -preset medium"), "{joined}");
        assert!(hevc.encoder.is_10bit() && hevc.encoder.is_av1() == false && !hevc.encoder.is_qsv() && !hevc.encoder.is_nvenc() && !hevc.encoder.is_amf());
        hevc.quality = QualityMode::Crf { value: 52 };
        assert!(hevc.validate().is_err(), "libx265 CRF stays capped at 51");
        hevc.quality = QualityMode::Crf { value: 28 };
        hevc.hardware_decode = true;
        assert!(hevc.validate().is_err(), "10-bit CPU encoders must not accept the QSV-only decode switch");

        let mut av1 = encode(Encoder::Av1TenBit, QualityMode::Crf { value: 30 });
        av1.preset = "8".into();
        let spec = TranscodeSpec { input: "in.mp4".into(), output: "out.mp4".into(), encode: av1.clone(), trim_start: 0.0, trim_duration: None, overwrite: false };
        let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-c:v libsvtav1 -pix_fmt yuv420p10le -crf 30 -preset 8"), "{joined}");
        assert!(av1.encoder.is_10bit() && av1.encoder.is_av1());
        av1.quality = QualityMode::Crf { value: 63 };
        av1.validate().unwrap();
        av1.quality = QualityMode::Crf { value: 64 };
        assert!(av1.validate().is_err());
        assert!(Encoder::ALL.iter().any(|(e, label)| *e == Encoder::Hevc10 && label.contains("10-bit")));
        assert!(Encoder::ALL.iter().any(|(e, label)| *e == Encoder::Av1TenBit && label.contains("10-bit")));
        assert!(!Encoder::Copy.is_10bit());
    }

    #[test]
    fn nvenc_quality_uses_vbr_cq_zero_ceiling_and_expected_names() {
        for (encoder, name) in [
            (Encoder::H264Nvenc, "h264_nvenc"),
            (Encoder::HevcNvenc, "hevc_nvenc"),
            (Encoder::Av1Nvenc, "av1_nvenc"),
        ] {
            let mut options = encode(encoder, QualityMode::Crf { value: 24 });
            options.preset = "p5".into();
            options.validate().unwrap();
            let spec = TranscodeSpec {
                input: "in.mp4".into(), output: "out.mp4".into(), encode: options.clone(),
                trim_start: 0.0, trim_duration: None, overwrite: false,
            };
            let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
            assert!(joined.contains(&format!("-c:v {name} -rc vbr -cq 24 -b:v 0 -preset p5 -c:a aac -b:a 192k")), "{joined}");
            assert!(!joined.contains("global_quality"), "{joined}");
            options.quality = QualityMode::Bitrate { kbps: 6000 };
            options.validate().unwrap();
            let spec = TranscodeSpec { encode: options, ..spec };
            let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
            assert!(joined.contains(&format!("-c:v {name} -b:v 6000k -preset p5")), "{joined}");
            assert!(!joined.contains("-cq "), "{joined}");
        }
    }

    #[test]
    fn nvenc_validation_rejects_out_of_range_quality_preset_and_qsv_decode() {
        let mut options = encode(Encoder::Av1Nvenc, QualityMode::Crf { value: 51 });
        options.validate().unwrap();
        options.quality = QualityMode::Crf { value: 52 };
        assert!(options.validate().unwrap_err().contains("NVENC"), "quality > 51 must be rejected");
        options.quality = QualityMode::Bitrate { kbps: 5000 };
        options.preset = "medium".into();
        assert!(options.validate().is_err(), "CPU preset is not valid for NVENC");
        options.preset = "p3".into();
        options.hardware_decode = true;
        assert!(options.validate().unwrap_err().contains("QSV"), "NVENC must not silently accept QSV-only decode");
        options.hardware_decode = false;
        options.validate().unwrap();
        assert_eq!(Encoder::ALL.len(), 14);
        assert!(Encoder::ALL.last().unwrap().0.is_copy(), "copy must stay last so allow_copy slicing hides it");
    }

    #[test]
    fn custom_fps_and_audio_bitrate_are_emitted_while_zero_keeps_codec_defaults() {
        let spec = |options| TranscodeSpec {
            input: "in.mp4".into(), output: "out.mp4".into(), encode: options,
            trim_start: 0.0, trim_duration: None, overwrite: false,
        };
        let mut custom = encode(Encoder::H264, QualityMode::Crf { value: 23 });
        custom.preset = "medium".into();
        custom.fps = 60;
        custom.audio_bitrate_kbps = 320;
        custom.validate().unwrap();
        let joined = build_transcode_args(&spec(custom), Path::new("out-tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-c:a aac -b:a 320k -r 60 -movflags +faststart"), "{joined}");
        let mut defaults = encode(Encoder::H264, QualityMode::Crf { value: 23 });
        defaults.preset = "medium".into();
        defaults.validate().unwrap();
        let joined = build_transcode_args(&spec(defaults), Path::new("out-tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-c:a aac -b:a 192k -movflags +faststart"), "{joined}");
        assert!(!joined.contains(" -r "), "fps=0 must not force an output frame rate: {joined}");
        let mut opus = encode(Encoder::Hevc, QualityMode::Crf { value: 25 });
        opus.audio = AudioCodec::Opus;
        opus.validate().unwrap();
        let joined = build_transcode_args(&spec(opus), Path::new("out-tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-c:a libopus -b:a 160k"), "zero custom bitrate keeps Opus default: {joined}");
    }

    #[test]
    fn fps_and_custom_audio_bitrate_validation_rejects_invalid_combinations() {
        let mut options = encode(Encoder::H264, QualityMode::Crf { value: 23 });
        options.fps = 240;
        options.audio_bitrate_kbps = 512;
        options.validate().unwrap();
        options.fps = 241;
        assert!(options.validate().unwrap_err().contains("输出帧率"), "fps above 240 must fail");
        options.fps = 30;
        options.audio_bitrate_kbps = 31;
        assert!(options.validate().unwrap_err().contains("音频码率"), "audio bitrate below 32 must fail");
        options.audio_bitrate_kbps = 513;
        assert!(options.validate().unwrap_err().contains("音频码率"), "audio bitrate above 512 must fail");
        options.audio_bitrate_kbps = 320;
        options.audio = AudioCodec::Copy;
        assert!(options.validate().unwrap_err().contains("原音轨"), "copy audio must not carry a custom bitrate");
        options.audio = AudioCodec::None;
        assert!(options.validate().unwrap_err().contains("原音轨"), "no audio must not carry a custom bitrate");
        options.audio = AudioCodec::Aac;
        options.audio_bitrate_kbps = 0;
        let mut copy = encode(Encoder::Copy, QualityMode::Crf { value: 23 });
        copy.audio = AudioCodec::Copy;
        copy.fps = 30;
        assert!(copy.validate().unwrap_err().contains("仅封装"), "copy mode must reject fps changes");
        copy.fps = 0;
        copy.validate().unwrap();
    }

    #[test]
    fn amf_quality_and_bitrate_use_amf_rate_control_and_quality_option() {
        for (encoder, name) in [(Encoder::H264Amf, "h264_amf"), (Encoder::HevcAmf, "hevc_amf")] {
            let mut options = encode(encoder, QualityMode::Crf { value: 26 });
            options.preset = "balanced".into();
            options.validate().unwrap();
            let spec = TranscodeSpec {
                input: "in.mp4".into(), output: "out.mp4".into(), encode: options.clone(),
                trim_start: 0.0, trim_duration: None, overwrite: false,
            };
            let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
            assert!(joined.contains(&format!("-c:v {name} -rc cqp -qp_i 26 -qp_p 26 -qp_b 26 -quality balanced -c:a aac -b:a 192k")), "{joined}");
            assert!(!joined.contains("-preset "), "AMF must use -quality, not -preset: {joined}");
            assert!(!joined.contains("-crf ") && !joined.contains("-global_quality"), "{joined}");
            options.quality = QualityMode::Bitrate { kbps: 4500 };
            options.preset = "speed".into();
            options.validate().unwrap();
            let spec = TranscodeSpec { encode: options, ..spec };
            let joined = build_transcode_args(&spec, Path::new("out-tmp.mp4")).unwrap().join(" ");
            assert!(joined.contains(&format!("-c:v {name} -rc cbr -b:v 4500k -quality speed -c:a aac -b:a 192k")), "{joined}");
            assert!(!joined.contains("-cq ") && !joined.contains("-qp_i "), "{joined}");
        }
    }

    #[test]
    fn amf_validation_rejects_quality_above_51_and_cpu_presets() {
        let mut options = encode(Encoder::H264Amf, QualityMode::Crf { value: 51 });
        options.preset = "balanced".into();
        options.validate().unwrap();
        options.quality = QualityMode::Crf { value: 52 };
        let err = options.validate().unwrap_err();
        assert!(err.contains("0–51") && err.contains("CRF"), "AMF quality must be capped at 51: {err}");
        options.quality = QualityMode::Bitrate { kbps: 4000 };
        options.preset = "medium".into();
        assert!(options.validate().is_err(), "CPU preset must not be accepted for AMF");
        options.preset = "quality".into();
        options.hardware_decode = true;
        assert!(options.validate().unwrap_err().contains("QSV"), "AMF must not accept the QSV-only decode switch");
        options.hardware_decode = false;
        options.validate().unwrap();
        // No AMF AV1 variant was added yet; AV1 CPU remains a separate encoder.
        assert!(!Encoder::ALL.iter().any(|(e, _)| e.is_amf() && e.is_av1()));
    }

    #[test]
    fn burn_filter_is_relative_and_trim_is_output_side() {
        let mut e = encode(Encoder::H264, QualityMode::Crf { value: 23 });
        e.preset = "medium".into();
        e.resolution = Some([1280, 720]);
        let spec = BurnSpec {
            input: "C:/in.mp4".into(),
            subtitle: "C:/in.xml".into(),
            output: "out.mp4".into(),
            encode: e,
            danmaku: DanmakuOptions::default(),
            subtitle_offset_seconds: 0.0,
            trim_start: 3.0,
            trim_duration: Some(4.0),
            fonts_dir: r"C:\字体 目录".into(),
            overwrite: false,
        
            hot_progress_overlay: None,};
        let args = build_burn_args(&spec, Path::new("out-tmp.mp4"), "sub.ass").unwrap().join(" ");
        assert!(args.contains("-vf scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2:color=black,ass=filename=sub.ass:fontsdir=C\\:/字体 目录"));
        let trim_at = args.find("-ss 3.000 -t 4.000").unwrap();
        assert!(trim_at > args.find("-c:v libx264").unwrap());
        assert!(!args.contains("-hwaccel"));
    }

    #[test]
    fn burn_overlay_uses_upstream_xfade_wipe_and_keeps_encoder_flags() {
        let mut e = encode(Encoder::H264, QualityMode::Crf { value: 23 });
        e.preset = "medium".into();
        e.resolution = Some([1280, 720]);
        let mut spec = BurnSpec {
            input: "C:/in.mp4".into(),
            subtitle: "C:/in.xml".into(),
            output: "out.mp4".into(),
            encode: e,
            danmaku: DanmakuOptions::default(),
            subtitle_offset_seconds: 0.0,
            trim_start: 3.0,
            trim_duration: Some(4.0),
            fonts_dir: r"C:\字体 目录".into(),
            overwrite: false,
            hot_progress_overlay: Some(HotProgressOverlayOptions { interval_seconds: 10.0, height: 60, ..Default::default() }),
        };
        spec.hot_progress_overlay.as_ref().unwrap().validate().unwrap();
        assert_eq!(burn_overlay_steps(640, 4.5, 10.0).unwrap(), 5, "short clip steps = ceil(duration) capped by width");
        assert_eq!(burn_overlay_steps(1920, 4521.0, 10.0).unwrap(), 453, "long clip steps = max(100, ceil(duration/interval)) capped by width");
        let args = build_burn_overlay_args(&spec, Path::new("out-tmp.mp4"), "sub.ass", "hot_progress.png", 1280, 4.5, 0.0).unwrap().join(" ");
        assert!(args.contains("-framerate 30 -i hot_progress.png"));
        assert!(args.contains("-filter_complex [1:v]format=gbrap,loop=loop=-1:size=1,split[hp_top][hp_bot];[hp_top]crop=iw:ih/2:0:0[hp_unplayed];[hp_bot]crop=iw:ih/2:0:ih/2[hp_played]"), "{args}");
        assert!(args.contains("xfade=transition=wiperight:duration=1,settb=AVTB,setpts=N*4.500000/31/TB[hp_progress]"), "{args}");
        assert!(args.contains("[0:v:0]scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2:color=black,ass=filename=sub.ass:fontsdir=C\\:/字体 目录[hp_vbase]"));
        assert!(args.contains("overlay=0:H-h:shortest=1:eval=init[vout]"));
        assert!(args.contains("-map [vout] -map 0:a:0? -c:v libx264"), "{args}");
        assert!(!args.contains(" -vf "), "overlay must use filter_complex only: {args}");
        assert!(args.contains("-ss 3.000 -t 4.000"));
        let shifted = build_burn_overlay_args(&spec, Path::new("out-tmp.mp4"), "sub.ass", "hot_progress.png", 1280, 4.5, 10.0).unwrap().join(" ");
        assert!(shifted.contains("setpts=N*4.500000/31/TB+10.000000/TB[hp_progress]"), "{shifted}");
        assert!(build_burn_overlay_args(&spec, Path::new("out-tmp.mp4"), "sub.ass", "hot_progress.png", 1280, 4.5, -1.0).is_err());
        assert!(build_burn_overlay_args(&spec, Path::new("out-tmp.mp4"), "sub.ass", "hot_progress.png", 80, 4.5, 0.0).is_err());
        spec.hot_progress_overlay.as_mut().unwrap().interval_seconds = 0.0;
        assert!(spec.hot_progress_overlay.as_ref().unwrap().validate().unwrap_err().contains("采样间隔"));
        spec.hot_progress_overlay.as_mut().unwrap().interval_seconds = 10.0;
        spec.hot_progress_overlay.as_mut().unwrap().color = "red".into();
        assert!(spec.hot_progress_overlay.as_ref().unwrap().validate().is_err(), "colors are validated as hex");
    }

    #[test]
    fn audio_formats_validate_extension_and_bitrate() {
        let base = AudioExtractSpec {
            input: "in.mp4".into(),
            output: "out.m4a".into(),
            format: AudioFormat::Aac,
            bitrate_kbps: Some(192),
            overwrite: false,
        };
        let args = build_audio_extract_args(&base, Path::new("out.m4a")).unwrap().join(" ");
        assert!(args.contains("-vn -sn -dn -map 0:a:0 -c:a aac -b:a 192k -movflags +faststart"));
        let mut bad = base.clone();
        bad.output = "out.mp3".into();
        assert!(build_audio_extract_args(&bad, Path::new("out.mp3")).is_err());
        let mut flac = base.clone();
        flac.format = AudioFormat::Flac;
        flac.output = "out.flac".into();
        flac.bitrate_kbps = None;
        assert!(build_audio_extract_args(&flac, Path::new("out.flac")).unwrap().join(" ").contains("-c:a flac"));
    }

    #[test]
    fn clip_copy_uses_fast_seek_and_copy() {
        let spec = ClipSpec {
            input: "a.mp4".into(),
            output: "b.mp4".into(),
            start_seconds: 12.0,
            duration_seconds: Some(3.5),
            encode: None,
            overwrite: false,
        };
        let joined = build_clip_args(&spec, Path::new("tmp.mp4")).unwrap().join(" ");
        assert!(joined.contains("-ss 12.000 -i a.mp4 -t 3.500"));
        assert!(joined.contains("-c copy -avoid_negative_ts make_zero -movflags +faststart"));
    }

    #[test]
    fn progress_and_effective_duration() {
        assert_eq!(parse_progress_line("out_time_us=1500000"), Some(("out_time_us", "1500000")));
        assert_eq!(effective_duration(Some(100.0), 10.0, None), Some(90.0));
        assert_eq!(effective_duration(Some(100.0), 10.0, Some(5.0)), Some(5.0));
    }
}
