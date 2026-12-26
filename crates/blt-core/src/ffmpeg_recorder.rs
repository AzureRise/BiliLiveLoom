//! FFmpeg live-recording engine helpers: Bilibili play-info selection, argv
//! building and safe file-name rendering. The supervisor lives in backend.rs.

use crate::models::{RecorderStreamCodec, RecorderStreamFormat};
use chrono::{DateTime, Local};
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const RECORD_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";
pub const RECORD_REFERER: &str = "https://live.bilibili.com/";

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

/// Fetch the public play-info payload (`data` object) for a room.
pub fn fetch_play_info(room_id: u32, qn: u32) -> Result<Value, String> {
    let url = format!(
        "https://api.live.bilibili.com/xlive/web-room/v2/index/getRoomPlayInfo?room_id={room_id}&qn={qn}&protocol=0,1&codec=0,1,2&format=0,1,2&only_audio=0"
    );
    crate::bili_api::get_json_with_referer(&url, RECORD_REFERER)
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

/// FFmpeg argv (without the executable) for a copy-code stream recording.
pub fn build_record_args(choice: &StreamChoice, output: &Path) -> Vec<String> {
    build_record_args_with_options(choice, output, false)
}

/// Same as [`build_record_args`] with unified recorder options. `only_audio`
/// maps only the audio stream(s) and skips video entirely; the container is
/// still chosen from the stream format so the result stays seekable/readable.
pub fn build_record_args_with_options(choice: &StreamChoice, output: &Path, only_audio: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(), "-loglevel".into(), "info".into(), "-nostats".into(),
        "-user_agent".into(), RECORD_USER_AGENT.into(),
        "-headers".into(), format!("Referer: {RECORD_REFERER}\r\nOrigin: https://live.bilibili.com\r\n"),
    ];
    if choice.protocol == "http_hls" {
        args.extend(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "3"].iter().map(|s| s.to_string()));
    }
    args.push("-i".into());
    args.push(choice.url.clone());
    if only_audio {
        args.extend(["-map", "0:a?", "-c", "copy"].iter().map(|s| s.to_string()));
    } else {
        args.extend(["-map", "0:v?", "-map", "0:a?", "-c", "copy"].iter().map(|s| s.to_string()));
    }
    match choice.format.as_str() {
        "flv" => args.extend(["-f", "flv"].iter().map(|s| s.to_string())),
        "ts" => args.extend(["-f", "mpegts"].iter().map(|s| s.to_string())),
        _ => args.extend(["-f", "mp4", "-movflags", "+frag_keyframe+empty_moov+separate_moof", "-min_frag_duration", "10000000"].iter().map(|s| s.to_string())),
    }
    args.push("-n".into());
    args.push(output.to_string_lossy().into_owned());
    args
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

/// Whether an active FFmpeg recording should be cut for the unified segment
/// length (minutes). 0 disables automatic time-based segmentation.
pub fn segment_time_due(elapsed_secs: i64, segment_minutes: u32) -> bool {
    segment_minutes > 0 && elapsed_secs >= i64::from(segment_minutes) * 60
}

/// Download a room cover next to the recording output. Public Bilibili CDN
/// image; best-effort, failures are reported to the caller/log only.
pub fn download_cover(url: &str, destination: &Path) -> Result<(), String> {
    let agent = ureq::AgentBuilder::new().timeout_connect(std::time::Duration::from_secs(5)).timeout(std::time::Duration::from_secs(15)).build();
    let response = agent.get(url).set("User-Agent", RECORD_USER_AGENT).set("Referer", RECORD_REFERER).call().map_err(|e| format!("下载封面失败：{e}"))?;
    if let Some(parent) = destination.parent() { std::fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
    let mut reader = response.into_reader().take(20 * 1024 * 1024 + 1);
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader, &mut bytes).map_err(|e| format!("读取封面失败：{e}"))?;
    if bytes.len() > 20 * 1024 * 1024 { return Err("封面超过 20 MiB，已跳过".into()); }
    if bytes.is_empty() { return Err("封面内容为空".into()); }
    std::fs::write(destination, bytes).map_err(|e| format!("保存封面失败：{e}"))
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
        assert!(!segment_time_due(59, 1));
        assert!(segment_time_due(60, 1));
        assert!(!segment_time_due(3599, 60));
        assert!(segment_time_due(3600, 60));
        assert!(!segment_time_due(99999, 0));
    }
}
