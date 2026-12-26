//! DanmakuFactory invocation, subtitle timing shifts, and native hot-progress art.

use crate::fsutil::write_atomic;
use crate::models::{DanmakuOptions, HotProgressSpec, blacklist_rules, parse_hex_color};
use std::fs;
use std::path::Path;

pub fn build_convert_args(
    input: &Path,
    output: &Path,
    options: &DanmakuOptions,
    blacklist_path: Option<&Path>,
) -> Result<Vec<String>, String> {
    options.validate()?;
    let mut args: Vec<String> = Vec::new();
    args.push("-i".into());
    args.push("xml".into());
    args.push(input.to_string_lossy().into_owned());
    args.push("-o".into());
    args.push("ass".into());
    args.push(output.to_string_lossy().into_owned());
    args.push("--ignore-warnings".into());
    args.push("--force".into());
    args.push("--resolution".into());
    args.push(format!("{}x{}", options.resolution[0], options.resolution[1]));
    args.push("--fontname".into());
    args.push(options.font_name.clone());
    args.push("--fontsize".into());
    args.push(options.font_size.to_string());
    args.push("--scrolltime".into());
    args.push(format_number(options.scroll_time));
    args.push("--fixtime".into());
    args.push(format_number(options.fixed_time));
    args.push("--density".into());
    args.push(options.density.to_string());
    args.push("--displayarea".into());
    args.push(format_number(options.display_area));
    args.push("--scrollarea".into());
    args.push(format_number(options.scroll_area));
    args.push("--opacity".into());
    args.push(options.opacity.to_string());
    args.push("--outline".into());
    args.push(format_number(options.outline));
    args.push("--shadow".into());
    args.push(format_number(options.shadow));
    args.push("--bold".into());
    args.push(if options.bold { "TRUE" } else { "FALSE" }.into());
    args.push("--saveblocked".into());
    args.push(if options.save_blocked { "TRUE" } else { "FALSE" }.into());
    if let Some(path) = blacklist_path {
        args.push("--blacklist".into());
        args.push(path.to_string_lossy().into_owned());
        args.push("--blacklist-regex".into());
        args.push(if options.blacklist_regex { "TRUE" } else { "FALSE" }.into());
    }
    Ok(args)
}

pub fn format_number(value: f64) -> String {
    if (value - value.round()).abs() < 1e-9 {
        format!("{}", value.round() as i64)
    } else {
        let text = format!("{value:.4}");
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub fn blacklist_text(options: &DanmakuOptions) -> Option<String> {
    let rules: Vec<&str> = blacklist_rules(&options.blacklist).collect();
    if rules.is_empty() {
        None
    } else {
        Some(rules.join("\n"))
    }
}

/// Escape a literal path for use inside an FFmpeg filtergraph option value.
/// We pass paths as separate argv entries (never through a shell); this second
/// escaping layer is only for libavfilter's parser.
pub fn escape_filter_value(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 8);
    for ch in path.replace('\\', "/").chars() {
        match ch {
            ':' | '\'' | ',' | ';' | '[' | ']' | '=' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn parse_ass_time(text: &str) -> Option<i64> {
    // H:MM:SS.cc (centiseconds). Hours may exceed one digit in long recordings.
    let mut parts = text.trim().split(':');
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec_part = parts.next()?.trim();
    let (s, cs) = match sec_part.split_once('.') {
        Some((s, frac)) => {
            let mut frac = frac.to_string();
            while frac.len() < 2 {
                frac.push('0');
            }
            frac.truncate(2);
            (s.parse::<i64>().ok()?, frac.parse::<i64>().ok()?)
        }
        None => (sec_part.parse::<i64>().ok()?, 0),
    };
    Some(((h * 60 + m) * 60 + s) * 100 + cs)
}

fn format_ass_time(centis: i64) -> String {
    let centis = centis.max(0);
    let cs = centis % 100;
    let total_s = centis / 100;
    format!("{}:{:02}:{:02}.{:02}", total_s / 3600, (total_s % 3600) / 60, total_s % 60, cs)
}

fn ass_format_indices(line: &str) -> Option<(usize, usize)> {
    let rest = line.split_once(':')?.1.trim();
    let cols: Vec<&str> = rest.split(',').map(str::trim).collect();
    let start = cols.iter().position(|c| c.eq_ignore_ascii_case("Start"))?;
    let end = cols.iter().position(|c| c.eq_ignore_ascii_case("End"))?;
    Some((start, end))
}

/// Shift the Start/End fields of ASS events without touching their Text payload.
/// Positive values delay subtitles; negative values advance them. Events ending
/// at or before zero are dropped, and negative starts clamp to zero.
pub fn shift_ass(text: &str, offset_seconds: f64) -> Result<String, String> {
    if !offset_seconds.is_finite() || offset_seconds.abs() > 3600.0 {
        return Err("字幕偏移需为 ±3600 秒内的有限数值".into());
    }
    let offset_cs = (offset_seconds * 100.0).round() as i64;
    let mut in_events = false;
    let mut saw_events = false;
    let mut format: Option<(usize, usize)> = None;
    let mut out = String::with_capacity(text.len() + 64);
    let ends_with_newline = text.ends_with('\n');
    let lines: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
    for (idx, line) in lines.iter().enumerate() {
        if idx == lines.len() - 1 && line.is_empty() && ends_with_newline {
            break;
        }
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[Events]");
            if in_events {
                saw_events = true;
                format = None;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if in_events && trimmed.to_ascii_lowercase().starts_with("format:") {
            format = ass_format_indices(line);
        }
        let is_event = in_events
            && ["Dialogue:", "Comment:", "Picture:", "Sound:", "Movie:", "Command:"]
                .iter()
                .any(|prefix| trimmed.to_ascii_lowercase().starts_with(&prefix.to_ascii_lowercase()));
        if is_event && offset_cs != 0 {
            let (start_col, end_col) = format.ok_or_else(|| {
                "ASS 的 [Events] 段缺少 Start/End 的 Format 定义，无法安全偏移字幕".to_string()
            })?;
            let colon = line.find(':').unwrap_or(0);
            let prefix = &line[..=colon];
            let body = line[colon + 1..].trim_start();
            let fields: Vec<&str> = body.splitn(10, ',').collect();
            let need = start_col.max(end_col);
            if fields.len() <= need {
                return Err(format!("ASS 事件列数不足，无法偏移：{}", &line.chars().take(80).collect::<String>()));
            }
            let start_cs = parse_ass_time(fields[start_col].trim())
                .ok_or_else(|| format!("无法解析 ASS 开始时间“{}”", fields[start_col].trim()))?;
            let end_cs = parse_ass_time(fields[end_col].trim())
                .ok_or_else(|| format!("无法解析 ASS 结束时间“{}”", fields[end_col].trim()))?;
            let new_start = (start_cs + offset_cs).max(0);
            let new_end = end_cs + offset_cs;
            if new_end <= 0 || new_end <= new_start {
                continue;
            }
            // Keep the original Text and other columns intact; write new timestamps
            // directly at their mapped positions.
            out.push_str(prefix);
            out.push(' ');
            for (i, value) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if i == start_col {
                    out.push_str(&format_ass_time(new_start));
                } else if i == end_col {
                    out.push_str(&format_ass_time(new_end));
                } else {
                    out.push_str(value);
                }
            }
            out.push('\n');
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !saw_events && offset_cs != 0 {
        return Err("文件中没有 [Events] 段，无法按 ASS 事件偏移".into());
    }
    // Preserve the common no-trailing-newline input shape.
    if !ends_with_newline {
        out.pop();
    }
    Ok(out)
}

fn parse_srt_time(text: &str) -> Option<i64> {
    let text = text.trim();
    let (hms, ms) = text.split_once(',')?;
    let mut parts = hms.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let s: i64 = parts.next()?.parse().ok()?;
    let ms: i64 = ms.parse().ok()?;
    Some(((h * 60 + m) * 60 + s) * 1000 + ms)
}

fn format_srt_time(ms: i64) -> String {
    let ms = ms.max(0);
    let milli = ms % 1000;
    let total = ms / 1000;
    format!("{:02}:{:02}:{:02},{:03}", total / 3600, (total % 3600) / 60, total % 60, milli)
}

/// Shift an SRT file's time ranges. Text payloads are left byte-for-byte intact.
pub fn shift_srt(text: &str, offset_seconds: f64) -> Result<String, String> {
    if !offset_seconds.is_finite() || offset_seconds.abs() > 3600.0 {
        return Err("字幕偏移需为 ±3600 秒内的有限数值".into());
    }
    let offset_ms = (offset_seconds * 1000.0).round() as i64;
    if offset_ms == 0 {
        return Ok(text.to_string());
    }
    // Normalise CRLF / lone CR first. Splitting on "\n\n" directly would treat
    // an entire Windows-authored SRT as one block and leave every cue after the
    // first one unchanged.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = normalized.as_str();
    let blocks: Vec<&str> = text.split("\n\n").collect();
    let mut out_blocks = Vec::new();
    for block in blocks {
        let lines: Vec<&str> = block.lines().collect();
        if lines.is_empty() {
            continue;
        }
        let Some(time_idx) = lines.iter().position(|l| l.contains("-->")) else {
            out_blocks.push(block.to_string());
            continue;
        };
        let Some((start_s, end_s)) = lines[time_idx].split_once("-->") else {
            out_blocks.push(block.to_string());
            continue;
        };
        let end_clean = end_s.trim().split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_srt_time(start_s), parse_srt_time(end_clean)) else {
            return Err(format!("无法解析 SRT 时间行：{}", lines[time_idx]));
        };
        let ns = (start + offset_ms).max(0);
        let ne = end + offset_ms;
        if ne <= 0 || ne <= ns {
            continue;
        }
        let mut new_lines = lines.clone();
        let line = format!("{} --> {}", format_srt_time(ns), format_srt_time(ne));
        new_lines[time_idx] = &line;
        out_blocks.push(new_lines.join("\n"));
    }
    // Keep a trailing blank line shape similar to the input.
    let mut out = out_blocks.join("\n\n");
    if text.ends_with("\n\n") {
        out.push_str("\n\n");
    } else if text.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Hot progress
// ---------------------------------------------------------------------------

/// Extract integer-second danmaku timestamps from Bilibili XML without a DOM.
pub fn xml_danmaku_times(text: &str) -> Vec<f64> {
    let mut times = Vec::new();
    let bytes = text.as_bytes();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find("<d ") {
        let tag_start = cursor + rel;
        let tag_end = text[tag_start..].find('>').map(|i| tag_start + i).unwrap_or(bytes.len());
        let tag = &text[tag_start..tag_end.min(text.len())];
        if let Some(p_at) = tag.find("p=").or_else(|| tag.find("p =")) {
            let after = &tag[p_at..];
            let quote = after.chars().find(|c| *c == '"' || *c == '\'');
            if let Some(q) = quote {
                if let Some(first_q) = after.find(q) {
                    let val = &after[first_q + 1..];
                    let time_text = val.split(',').next().unwrap_or("");
                    if let Ok(sec) = time_text.trim().parse::<f64>() {
                        if sec.is_finite() && sec >= 0.0 {
                            times.push(sec.floor());
                        }
                    }
                }
            }
        }
        cursor = tag_end.saturating_add(1);
        if cursor >= text.len() {
            break;
        }
    }
    times
}

pub fn ass_event_times(text: &str) -> Vec<f64> {
    let mut times = Vec::new();
    let mut in_events = false;
    let mut start_col = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = trimmed.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if trimmed.to_ascii_lowercase().starts_with("format:") {
            if let Some((start, _)) = ass_format_indices(trimmed) {
                start_col = Some(start);
            }
            continue;
        }
        if trimmed.to_ascii_lowercase().starts_with("dialogue:") {
            let Some(col) = start_col else { continue };
            let Some(body) = trimmed.split_once(':').map(|(_, b)| b) else { continue };
            let fields: Vec<&str> = body.split(',').collect();
            if let Some(text) = fields.get(col) {
                if let Some(cs) = parse_ass_time(text) {
                    times.push((cs / 100) as f64);
                }
            }
        }
    }
    times
}

/// Extract floored second timestamps from an XML danmaku file or ASS subtitle.
pub fn activity_times(input: &Path) -> Result<Vec<f64>, String> {
    let text = fs::read_to_string(input).map_err(|e| format!("无法读取 {}：{e}", input.display()))?;
    let ext = input
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "xml" => Ok(xml_danmaku_times(&text)),
        "ass" | "ssa" => Ok(ass_event_times(&text)),
        "srt" => Ok(text.lines().filter_map(|line| {
            let (start, _) = line.split_once("-->")?;
            parse_srt_time(start.trim()).map(|ms| ms.max(0) as f64 / 1000.0)
        }).collect()),
        _ => Err("高能进度只接受 B 站 .xml 弹幕、.ass/.ssa 或 .srt 字幕作为输入".into()),
    }
}

/// Reproduce the reference algorithm: floor timestamps, bucket with
/// `step = max(interval, duration / width)`, normalise by the peak, and draw the
/// same polyline in two colours into the top and bottom halves of a transparent
/// PNG. A 2× coverage mask supplies antialiasing without a GPU canvas.
pub fn render_hot_progress(spec: &HotProgressSpec, times: &[f64]) -> Result<Vec<u8>, String> {
    let width = spec.width as usize;
    let height = spec.height as usize;
    if !(100..=8000).contains(&spec.width) || !(20..=1000).contains(&spec.height) {
        return Err("高能进度尺寸超出范围".into());
    }
    let duration = spec.duration_seconds;
    if !duration.is_finite() || duration <= 0.0 {
        return Err("高能进度时长必须大于 0".into());
    }
    if !spec.interval_seconds.is_finite() || spec.interval_seconds <= 0.0 {
        return Err("采样间隔必须大于 0".into());
    }
    let step = spec.interval_seconds.max(duration / width as f64);
    let bucket_count = ((duration / step).ceil() as usize).max(1);
    let mut counts = vec![0u32; bucket_count];
    let mut peak = 0u32;
    for time in times {
        if *time >= 0.0 && *time < duration {
            let idx = ((*time / step).floor() as usize).min(bucket_count - 1);
            counts[idx] = counts[idx].saturating_add(1);
            peak = peak.max(counts[idx]);
        }
    }
    let top = parse_hex_color(&spec.color)?;
    let fill = parse_hex_color(&spec.fill_color)?;
    let ss: u32 = if width <= 2600 { 2 } else { 1 };
    let sw = width * ss as usize;
    let sh = height * 2 * ss as usize;
    // Premultiplied floating RGBA at supersampled resolution.
    let mut canvas = vec![[0f32; 4]; sw * sh];
    if peak > 0 {
        let y = |i: usize| -> f32 {
            let h = height as f32;
            h - 0.5 - (counts[i] as f32 / peak as f32) * (h - 1.0)
        };
        let dx = ((step / duration) as f32) * width as f32;
        let mut points: Vec<(f32, f32)> = Vec::with_capacity(counts.len() * 4 + 4);
        points.push((0.0, y(0)));
        for i in 0..counts.len().saturating_sub(1) {
            // Upstream: quadraticCurveTo(i*dx, y(i), (i+0.5)*dx, avg(y(i), y(i+1))).
            let p0 = (i as f32 * dx, y(i));
            let c = (i as f32 * dx, y(i));
            let p1 = ((i as f32 + 0.5) * dx, (y(i) + y(i + 1)) * 0.5);
            for s in 1..=6 {
                let t = s as f32 / 6.0;
                let mt = 1.0 - t;
                let px = mt * mt * p0.0 + 2.0 * mt * t * c.0 + t * t * p1.0;
                let py = mt * mt * p0.1 + 2.0 * mt * t * c.1 + t * t * p1.1;
                points.push((px, py));
            }
        }
        let last = counts.len() - 1;
        let last_x = last as f32 * dx;
        points.push((last_x, y(last)));
        points.push((width as f32, y(last)));
        for half in 0..2usize {
            let rgb = if half == 0 { top } else { fill };
            let y_offset = if half == 0 { 0.0 } else { height as f32 };
            for pair in points.windows(2) {
                let (x0, y0) = (pair[0].0 * ss as f32, (pair[0].1 + y_offset) * ss as f32);
                let (x1, y1) = (pair[1].0 * ss as f32, (pair[1].1 + y_offset) * ss as f32);
                let min_x = x0.min(x1).floor().max(0.0) as i32 - 2;
                let max_x = x0.max(x1).ceil().min((sw - 1) as f32) as i32 + 2;
                let min_y = y0.min(y1).floor().max(0.0) as i32 - 2;
                let max_y = y0.max(y1).ceil().min((sh - 1) as f32) as i32 + 2;
                let vx = x1 - x0;
                let vy = y1 - y0;
                let len2 = (vx * vx + vy * vy).max(1e-6);
                let radius = 1.05 * ss as f32;
                for py in min_y..=max_y {
                    for px in min_x..=max_x {
                        if px < 0 || py < 0 || px >= sw as i32 || py >= sh as i32 {
                            continue;
                        }
                        let fx = px as f32 + 0.5;
                        let fy = py as f32 + 0.5;
                        let t = (((fx - x0) * vx + (fy - y0) * vy) / len2).clamp(0.0, 1.0);
                        let cx = x0 + t * vx;
                        let cy = y0 + t * vy;
                        let dist2 = (fx - cx) * (fx - cx) + (fy - cy) * (fy - cy);
                        if dist2 <= radius * radius {
                            let idx = py as usize * sw + px as usize;
                            // Replace with the half's ink. The two halves do not overlap.
                            canvas[idx] = [
                                rgb[0] as f32,
                                rgb[1] as f32,
                                rgb[2] as f32,
                                255.0,
                            ];
                        }
                    }
                }
            }
        }
    }
    let out_w = width;
    let out_h = height * 2;
    let mut rgba = vec![0u8; out_w * out_h * 4];
    for oy in 0..out_h {
        for ox in 0..out_w {
            let mut acc = [0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let p = canvas[(oy * ss as usize + sy as usize) * sw + (ox * ss as usize + sx as usize)];
                    for c in 0..4 {
                        acc[c] += p[c];
                    }
                }
            }
            let n = (ss * ss) as f32;
            let a = acc[3] / n;
            let o = (oy * out_w + ox) * 4;
            if a > 0.5 {
                // Input pixels are premultiplied by alpha=255.
                rgba[o] = (acc[0] / n).round().clamp(0.0, 255.0) as u8;
                rgba[o + 1] = (acc[1] / n).round().clamp(0.0, 255.0) as u8;
                rgba[o + 2] = (acc[2] / n).round().clamp(0.0, 255.0) as u8;
                rgba[o + 3] = a.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, spec.width, spec.height * 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| format!("PNG 编码失败：{e}"))?;
        writer.write_image_data(&rgba).map_err(|e| format!("PNG 写入失败：{e}"))?;
        writer.finish().map_err(|e| format!("PNG 收尾失败：{e}"))?;
    }
    Ok(out)
}

/// Generate the PNG bytes for a hot-progress spec.
pub fn generate_hot_progress(spec: &HotProgressSpec) -> Result<Vec<u8>, String> {
    let times = activity_times(Path::new(&spec.input))?;
    render_hot_progress(spec, &times)
}

/// Generate and publish a hot-progress PNG, enforcing the overwrite flag.
pub fn write_hot_progress(spec: &HotProgressSpec) -> Result<u64, String> {
    let output = Path::new(&spec.output);
    crate::fsutil::check_destination(output, spec.overwrite)?;
    let bytes = generate_hot_progress(spec)?;
    write_atomic(output, &bytes).map_err(|e| format!("写入 PNG 失败：{e}"))?;
    Ok(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::DanmakuOptions;

    #[test]
    fn convert_args_include_style_and_blacklist_flags() {
        let mut opts = DanmakuOptions::default();
        opts.blacklist = "引战\n^广告".into();
        opts.blacklist_regex = true;
        opts.bold = true;
        let args = build_convert_args(Path::new("a b.xml"), Path::new("输出.ass"), &opts, Some(Path::new("black.txt"))).unwrap();
        let joined = args.join(" ");
        assert!(joined.contains("-i xml a b.xml"));
        assert!(joined.contains("-o ass 输出.ass"));
        assert!(joined.contains("--resolution 1920x1080"));
        assert!(joined.contains("--fontname Microsoft YaHei"));
        assert!(joined.contains("--blacklist black.txt --blacklist-regex TRUE"));
        assert!(joined.contains("--bold TRUE"));
    }

    #[test]
    fn ass_shift_preserves_text_commas_and_reordered_columns() {
        let ass = "[Script Info]\nTitle: t\n\n[Events]\nFormat: Layer, End, Start, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:03.50,0:00:02.00,Default,,0,0,0,,你好, 世界, 保留\nComment: 0,0:00:01.00,0:00:00.50,Default,,0,0,0,,drop\n";
        let shifted = shift_ass(ass, 1.25).unwrap();
        assert!(shifted.contains("Dialogue: 0,0:00:04.75,0:00:03.25,Default,,0,0,0,,你好, 世界, 保留"));
        assert!(shifted.contains("Comment: 0,0:00:02.25,0:00:01.75,Default,,0,0,0,,drop"));
    }

    #[test]
    fn negative_ass_shift_clamps_to_zero() {
        let ass = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,a\nDialogue: 0,0:00:10.00,0:00:11.00,Default,,0,0,0,,b\n";
        let shifted = shift_ass(ass, -1.5).unwrap();
        assert!(shifted.contains("Dialogue: 0,0:00:00.00,0:00:00.50,Default,,0,0,0,,a"));
        assert!(shifted.contains("Dialogue: 0,0:00:08.50,0:00:09.50,Default,,0,0,0,,b"));
    }

    #[test]
    fn srt_shift_keeps_text_and_drops_expired_cues() {
        let srt = "1\n00:00:00,500 --> 00:00:02,000\nhello, world\n\n2\n00:00:05,000 --> 00:00:06,000\nlater\n";
        let shifted = shift_srt(srt, 1.0).unwrap();
        assert!(shifted.contains("00:00:01,500 --> 00:00:03,000\nhello, world"));
        assert!(shifted.contains("00:00:06,000 --> 00:00:07,000\nlater"));
        let earlier = shift_srt(srt, -1.0).unwrap();
        // A partially overlapping cue is clamped to zero, not dropped.
        assert!(earlier.contains("00:00:00,000 --> 00:00:01,000\nhello, world"));
        assert!(earlier.contains("00:00:04,000 --> 00:00:05,000"));
        let dropped = shift_srt("1\n00:00:00,200 --> 00:00:00,800\ngone\n\n", -1.0).unwrap();
        assert!(!dropped.contains("gone"));
        let crlf = "1\r\n00:00:01,000 --> 00:00:02,000\r\nfirst\r\n\r\n2\r\n00:00:05,000 --> 00:00:06,000\r\nsecond\r\n";
        let shifted = shift_srt(crlf, 2.0).unwrap();
        assert!(shifted.contains("00:00:03,000 --> 00:00:04,000\nfirst"));
        assert!(shifted.contains("00:00:07,000 --> 00:00:08,000\nsecond"));
    }

    #[test]
    fn xml_times_parse_both_p_attribute_positions() {
        let xml = r#"<i><d p="2.1,1,25,16777215,1,0,abc,1">a</d><d id="x" p='7.9,1,25'>b</d></i>"#;
        assert_eq!(xml_danmaku_times(xml), vec![2.0, 7.0]);
    }

    #[test]
    fn hot_progress_has_transparent_background_and_two_layers() {
        let dir = std::env::temp_dir().join(format!("blt-hot-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let xml = dir.join("sample.xml");
        fs::write(&xml, r#"<i><d p="1.0,1,25,0,0,0,0,0">a</d><d p="1.2,1,25,0,0,0,0,0">b</d><d p="5.0,1,25,0,0,0,0,0">c</d></i>"#).unwrap();
        let png_path = dir.join("hot.png");
        let spec = HotProgressSpec {
            input: xml.to_string_lossy().into_owned(),
            output: png_path.to_string_lossy().into_owned(),
            width: 240,
            height: 40,
            interval_seconds: 1.0,
            duration_seconds: 10.0,
            color: "#f9f5f3".into(),
            fill_color: "#333333".into(),
            overwrite: false,
        };
        let bytes = generate_hot_progress(&spec).unwrap();
        assert!(bytes.len() > 200);
        let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap_or(1)];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (240, 80));
        assert_eq!(info.color_type, png::ColorType::Rgba);
        let pixels = &buf[..info.buffer_size()];
        assert!(pixels.chunks_exact(4).any(|p| p[3] == 0), "background must be transparent");
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 0 && p[0] == 0xf9), "top layer must be visible");
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 0 && p[0] == 0x33), "bottom fill layer must be visible");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_paths_escape_separators() {
        assert_eq!(escape_filter_value(r"C:\Users\a b\字体,一"), r"C\:/Users/a b/字体\,一");
    }
}
