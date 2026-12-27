//! BililiveRecorder v2 CLI integration (local HTTP + GraphQL API).
//!
//! The v3 `brec` engine has been removed. The v2 CLI (`BililiveRecorder.Cli.exe`)
//! is a .NET apphost that serves a local Kestrel HTTP API under `/api/*` and
//! `/graphql`, while recording into the workspace directory given to `run`.

use crate::backend::resolve_recorder_timing;
use crate::models::{RecorderRoom, RecorderStreamCodec, Settings};
use crate::process::hide_console;
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RecorderClient {
    base: String,
    agent: ureq::Agent,
}

impl RecorderClient {
    pub fn new(port: u16) -> Self {
        let timeout = Duration::from_secs(8);
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(800))
            .timeout(timeout)
            .build();
        Self { base: format!("http://127.0.0.1:{port}"), agent }
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let url = format!("{}{}", self.base, path);
        let call = match method {
            "GET" => self.agent.get(&url),
            "POST" => self.agent.post(&url),
            "PUT" => self.agent.put(&url),
            "PATCH" => self.agent.request("PATCH", &url),
            "DELETE" => self.agent.delete(&url),
            _ => return Err(format!("不支持的录播姬请求方法：{method}")),
        };
        let response = if let Some(body) = body {
            call.set("Content-Type", "application/json").send_json(body.clone())
        } else {
            call.call()
        };
        match response {
            Ok(resp) => {
                let text = resp.into_string().unwrap_or_default();
                if text.trim().is_empty() {
                    Ok(Value::Null)
                } else {
                    serde_json::from_str(&text).map_err(|e| format!("录播姬 v2 接口返回了无效 JSON：{e}"))
                }
            }
            Err(ureq::Error::Status(code, resp)) => {
                let text = resp.into_string().unwrap_or_default();
                let message = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| {
                        v.get("error")
                            .or_else(|| v.get("message"))
                            .or_else(|| v.get("title"))
                            .or_else(|| v.get("detail"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| text.chars().take(300).collect());
                Err(format!("录播姬 v2 接口 HTTP {code}：{message}"))
            }
            Err(err) => Err(format!("无法连接录播姬 v2 本地接口 {}：{err}", self.base)),
        }
    }

    fn graphql(&self, query: &str) -> Result<Value, String> {
        let value = self.request("POST", "/graphql", Some(&json!({"query": query})))?;
        if let Some(errors) = value.get("errors").and_then(Value::as_array) {
            let message = errors
                .iter()
                .filter_map(|e| e.get("message").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("；");
            return Err(format!("录播姬 v2 接口报错：{message}"));
        }
        value.get("data").cloned().ok_or_else(|| "录播姬 v2 接口缺少 data 字段".into())
    }

    fn mutate(&self, body: &str) -> Result<(), String> {
        self.graphql(&format!("mutation {{ {body} }}")).map(|_| ())
    }

    pub fn ping(&self) -> bool {
        // `/api/version` is a tiny REST endpoint available since early v2 releases.
        self.request("GET", "/api/version", None).is_ok()
    }

    pub fn version(&self) -> Option<String> {
        let value = self.request("GET", "/api/version", None).ok()?;
        match (value.get("major").and_then(Value::as_str), value.get("minor").and_then(Value::as_str), value.get("patch").and_then(Value::as_str)) {
            (Some(major), Some(minor), Some(patch)) => Some(format!("录播姬 v{major}.{minor}.{patch}")),
            _ => value.get("semVer").and_then(Value::as_str).map(|s| format!("录播姬 v{s}")),
        }
    }

    pub fn rooms(&self) -> Result<Vec<RecorderRoom>, String> {
        let value = self.request("GET", "/api/room", None)?;
        parse_rooms(&value)
    }

    pub fn global_config(&self) -> Result<Value, String> {
        self.request("GET", "/api/config/global", None)
    }

    fn set_config_fields(&self, fields: &[String]) -> Result<(), String> {
        if fields.is_empty() {
            return Ok(());
        }
        self.mutate(&format!(
            "setConfig(config: {{{}}}) {{ __typename }}",
            fields.join(", ")
        ))
    }

    /// Push unified recording settings into BililiveRecorder v2's global config.
    /// Only fields we know the v2 release supports are sent; untouched settings
    /// remain at their v2 defaults. The caller restarts the engine on changes.
    pub fn apply_global_config(&self, settings: &Settings) -> Result<(), String> {
        let mut fields: Vec<String> = Vec::new();
        let quality = v2_recording_quality(settings);
        fields.push(opt_str("optionalRecordingQuality", &quality));
        fields.push(opt_str("optionalFileNameRecordTemplate", &v2_name_template(&settings.recorder_name_rule)));
        let raw = settings.recorder_record_mode.eq_ignore_ascii_case("raw");
        fields.push(opt_enum("optionalRecordMode", if raw { "RAW_DATA" } else { "STANDARD" }));
        fields.push(opt_bool("optionalSaveStreamCover", settings.recorder_save_cover));
        fields.push(opt_bool("optionalRecordDanmaku", settings.recorder_danmaku));
        fields.push(opt_bool("optionalRecordDanmakuRaw", settings.recorder_danmaku_raw));
        fields.push(opt_bool("optionalRecordDanmakuSuperChat", settings.recorder_danmaku_superchat));
        fields.push(opt_bool("optionalRecordDanmakuGift", settings.recorder_danmaku_gift));
        fields.push(opt_bool("optionalRecordDanmakuGuard", settings.recorder_danmaku_guard));
        fields.push(opt_bool("optionalFlvProcessorSplitOnScriptTag", settings.recorder_flv_split_on_script_tag));
        fields.push(opt_bool("optionalFlvProcessorDisableSplitOnH264AnnexB", settings.recorder_flv_disable_split_annex_b));
        fields.push(opt_bool("optionalFlvWriteMetadata", settings.recorder_flv_write_metadata));
        fields.push(opt_str("optionalTitleFilterPatterns", &v2_title_filter_patterns(&settings.recorder_title_keywords)));
        let timing = resolve_recorder_timing(settings);
        fields.push(opt_u32("optionalTimingCheckInterval", timing.interval_secs.clamp(5, 3600) as u32));
        self.set_config_fields(&fields).map_err(|e| format!("应用录播姬 v2 录制参数失败：{e}"))?;
        Ok(())
    }

    pub fn add_or_update_room(&self, room_id: u32, auto_record: bool) -> Result<(), String> {
        if room_id == 0 {
            return Err("直播间号必须大于 0".into());
        }
        if self.rooms()?.iter().any(|r| r.room_id == room_id) {
            return self.set_auto_record(room_id, auto_record);
        }
        self.mutate(&format!(
            "addRoom(roomId: {room_id}, autoRecord: {auto_record}) {{ objectId }}"
        ))
    }

    pub fn set_auto_record(&self, room_id: u32, auto_record: bool) -> Result<(), String> {
        self.room(room_id)?;
        self.mutate(&format!(
            "setRoomConfig(roomId: {room_id}, config: {{ autoRecord: {auto_record} }}) {{ objectId }}"
        ))
    }

    pub fn remove_room(&self, room_id: u32) -> Result<(), String> {
        self.room(room_id)?;
        self.mutate(&format!("removeRoom(roomId: {room_id}) {{ objectId }}"))
    }

    pub fn refresh_room(&self, room_id: u32) -> Result<(), String> {
        self.room(room_id)?;
        self.mutate(&format!("refreshRoomInfo(roomId: {room_id}) {{ objectId }}"))
    }

    pub fn start_recording(&self, room_id: u32) -> Result<(), String> {
        self.room(room_id)?;
        self.mutate(&format!("startRecording(roomId: {room_id}) {{ objectId }}"))
    }

    pub fn stop_recording(&self, room_id: u32) -> Result<(), String> {
        self.room(room_id)?;
        self.mutate(&format!("stopRecording(roomId: {room_id}) {{ objectId }}"))
    }

    fn room(&self, room_id: u32) -> Result<RecorderRoom, String> {
        self.rooms()?
            .into_iter()
            .find(|r| r.room_id == room_id)
            .ok_or_else(|| format!("录播姬 v2 中尚未添加直播间 {room_id}"))
    }

    /// Append our WebHook endpoint to v2's `webHookUrls` string without
    /// overwriting endpoints configured by other tools. v2 `webHookUrls`
    /// delivers legacy `EventType`/`EventData` payloads, which our normalizer
    /// already accepts.
    pub fn configure_webhook(&self, hook_url: &str) -> Result<(), String> {
        let config = self.global_config()?;
        let existing = config
            .get("optionalWebHookUrls")
            .and_then(|v| v.get("value"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let merged = merge_webhook_url(existing, hook_url);
        self.set_config_fields(&[opt_str("optionalWebHookUrls", &merged)])
            .map_err(|e| format!("写入录播姬 v2 WebHook 地址失败：{e}"))
    }
}

fn quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into())
}
fn opt_str(field: &str, value: &str) -> String {
    format!("{field}: {{ hasValue: true, value: {} }}", quote(value))
}
fn opt_bool(field: &str, value: bool) -> String {
    format!("{field}: {{ hasValue: true, value: {value} }}")
}
fn opt_u32(field: &str, value: u32) -> String {
    format!("{field}: {{ hasValue: true, value: {value} }}")
}
fn opt_enum(field: &str, value: &str) -> String {
    // value is always one of our static enum names, never user input.
    format!("{field}: {{ hasValue: true, value: {value} }}")
}

/// Merge a newline-separated endpoint list, preserving unrelated endpoints and
/// any already configured endpoint. Returns a newline-joined string.
pub fn merge_webhook_url(existing: &str, hook_url: &str) -> String {
    let hook_url = hook_url.trim();
    let mut urls: Vec<String> = existing
        .lines()
        .flat_map(|line| line.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        // Replace our own previous loopback recorder endpoint(s) from an
        // earlier port; never touch endpoints configured by other tools.
        .filter(|u| {
            let u = u.trim_end_matches('/');
            !((u.starts_with("http://127.0.0.1:") || u.starts_with("http://localhost:"))
                && (u.ends_with("/webhook/bililiverecorder") || u.ends_with("/webhook/biloliverecorder")))
        })
        .map(str::to_string)
        .collect();
    if !urls.iter().any(|u| u == hook_url) {
        urls.push(hook_url.to_string());
    }
    urls.join("\n")
}

fn v2_codec_names(codec: RecorderStreamCodec) -> (&'static [&'static str], bool) {
    match codec {
        RecorderStreamCodec::Auto => (&["avc", "hevc"], false),
        RecorderStreamCodec::Avc => (&["avc", "hevc"], false),
        RecorderStreamCodec::Hevc => (&["hevc", "avc"], false),
        RecorderStreamCodec::Av1 => (&["av1", "avc", "hevc"], false),
        RecorderStreamCodec::AvcOnly => (&["avc"], true),
        RecorderStreamCodec::HevcOnly => (&["hevc"], true),
        RecorderStreamCodec::Av1Only => (&["av1"], true),
    }
}

/// Convert unified quality/codec preferences to v2's `recordingQuality` list.
/// Unknown combinations simply fall back inside v2; only-codec modes never add
/// other codecs.
pub fn v2_recording_quality(settings: &Settings) -> String {
    let (codecs, only) = v2_codec_names(settings.recorder_stream_codec);
    let mut entries: Vec<String> = codecs.iter().map(|c| format!("{c}{}", settings.recorder_quality)).collect();
    if !only {
        for fallback in ["avc10000", "avc400", "avc250", "avc150", "avc80"] {
            if !entries.iter().any(|e| e == fallback) && settings.recorder_quality != fallback.trim_start_matches("avc").parse::<u32>().unwrap_or(0) {
                entries.push(fallback.to_string());
            }
        }
    }
    entries.join(",")
}

fn liquid_date(format: &str) -> String {
    format!("{{{{ \"now\" | time_zone: \"Asia/Shanghai\" | format_date: \"{format}\" }}}}")
}

/// Translate the single-brace unified naming rule to a BililiveRecorder v2
/// Liquid template. Unsupported tokens are preserved as literal text. v2
/// requires a filename template ending in a media extension, so `.flv` is
/// appended when the rule has no explicit extension.
pub fn v2_name_template(rule: &str) -> String {
    let chars: Vec<char> = rule.replace('\\', "/").chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' {
            if let Some(rel) = chars[i + 1..].iter().position(|c| *c == '}') {
                let end = i + 1 + rel;
                let token: String = chars[i + 1..end].iter().collect();
                let replacement = match token.as_str() {
                    "platform" => Some("bilibili".to_string()),
                    "channelId" | "roomId" => Some("{{ roomId }}".to_string()),
                    "owner" | "user" | "remarks" | "name" => Some("{{ name | unescape }}".to_string()),
                    "title" => Some("{{ title | unescape }}".to_string()),
                    "year" => Some(liquid_date("yyyy")),
                    "month" => Some(liquid_date("MM")),
                    "date" | "day" => Some(liquid_date("dd")),
                    "hour" => Some(liquid_date("HH")),
                    "min" => Some(liquid_date("mm")),
                    "sec" => Some(liquid_date("ss")),
                    "ms" => Some(liquid_date("fff")),
                    _ => None,
                };
                if let Some(replacement) = replacement {
                    out.push_str(&replacement);
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    let lower = out.to_ascii_lowercase();
    if !lower.ends_with(".flv") && !lower.ends_with(".mp4") && !lower.ends_with(".ts") && !lower.ends_with(".mkv") {
        out.push_str(".flv");
    }
    out
}

/// Build v2 `titleFilterPatterns` (one regex per line) from the unified keyword
/// box. Comma-separated keywords become escaped literal alternatives; a
/// `/pattern/flags` expression keeps its inner pattern (common upstream syntax).
pub fn v2_title_filter_patterns(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if raw.starts_with('/') {
        if let Some(last) = raw.rfind('/') {
            if last > 0 {
                return raw[1..last].to_string();
            }
        }
    }
    raw.split([',', '，'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.chars()
                .map(|c| if "\\^$.|?*+()[]{}".contains(c) { format!("\\{c}") } else { c.to_string() })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_rooms(value: &Value) -> Result<Vec<RecorderRoom>, String> {
    let rooms = value.as_array().ok_or_else(|| "录播姬 v2 房间数据不是数组".to_string())?;
    Ok(rooms
        .iter()
        .filter_map(|r| {
            let room_id = r.get("roomId").and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok())?;
            Some(RecorderRoom {
                id: r.get("objectId").and_then(Value::as_str).unwrap_or("").to_string(),
                room_id,
                short_id: r.get("shortId").and_then(Value::as_u64).unwrap_or(0) as u32,
                uid: r.get("uid").and_then(Value::as_u64).unwrap_or(0),
                group_id: None,
                name: r.get("name").and_then(Value::as_str).unwrap_or("").to_string(),
                title: r.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
                parent_area_name: r.get("areaNameParent").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
                area_name: r.get("areaNameChild").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string),
                is_streaming: r.get("streaming").and_then(Value::as_bool).unwrap_or(false),
                is_recording: r.get("recording").and_then(Value::as_bool).unwrap_or(false),
                auto_record: r.get("autoRecord").and_then(Value::as_bool).unwrap_or(false),
                danmaku_status: if r.get("danmakuConnected").and_then(Value::as_bool).unwrap_or(false) { "connected".into() } else { String::new() },
            })
        })
        .collect())
}

pub fn run_args(workspace: &Path, port: u16) -> Vec<String> {
    vec![
        "run".into(),
        workspace.to_string_lossy().into_owned(),
        "--bind".into(),
        format!("http://127.0.0.1:{port}"),
    ]
}

/// Spawn BililiveRecorder v2 CLI detached from our stdio. Verbose .NET logs go
/// to `recorder-engine.log`, never into an unread pipe that could block it.
pub fn spawn_recorder(
    binary: &Path,
    workspace: &Path,
    port: u16,
    log_path: &Path,
) -> Result<Child, String> {
    fs::create_dir_all(workspace).map_err(|e| format!("无法创建录制工作目录：{e}"))?;
    let config_path = workspace.join("config.json");
    let mut migrate = false;
    if let Ok(existing) = fs::read_to_string(&config_path) {
        if existing.contains("\"brecConfig\"") || existing.contains("\"groups\"") && existing.contains("\"rooms\"") && !existing.contains("\"version\"") {
            migrate = true;
        }
    }
    if migrate {
        let backup = workspace.join(format!("config.v3-backup-{}.json", chrono::Local::now().format("%Y%m%d%H%M%S")));
        let _ = fs::rename(&config_path, &backup);
    }
    if !config_path.exists() {
        fs::write(&config_path, r#"{"version":3,"global":{},"rooms":[]}"#)
            .map_err(|e| format!("无法初始化录播姬 v2 工作区配置：{e}"))?;
    }
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| format!("无法创建录播姬日志：{e}"))?;
    let log_err = log.try_clone().map_err(|e| format!("无法复制日志句柄：{e}"))?;
    let mut cmd = Command::new(binary);
    cmd.args(run_args(workspace, port))
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    hide_console(&mut cmd);
    cmd.spawn().map_err(|e| format!("无法启动录播姬 v2 {}：{e}", binary.display()))
}

pub fn stop_child_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill.exe")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Tail the last `max_lines` lines from a UTF-8-lossy log file.
pub fn read_log_tail(path: &Path, max_lines: usize) -> Vec<String> {
    let Ok(mut file) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    let _ = file.read_to_end(&mut bytes);
    let start = bytes.len().saturating_sub(64 * 1024);
    let text = String::from_utf8_lossy(&bytes[start..]);
    let mut lines: Vec<String> = text.lines().map(|l| l.chars().take(300).collect()).collect();
    if lines.len() > max_lines {
        lines = lines.split_off(lines.len() - max_lines);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::RecorderEngine;

    #[test]
    fn rooms_parser_accepts_v2_rest_projection() {
        let value = json!([{
            "objectId":"4b3470fa-a6f8-4683-a44d-c3c5a253a38c","roomId":5440,"autoRecord":true,
            "shortId":1,"name":"主播","uid":9,"title":"标题","areaNameParent":"生活","areaNameChild":"聊天",
            "recording":false,"streaming":true,"danmakuConnected":true
        }]);
        let rooms = parse_rooms(&value).unwrap();
        assert_eq!(rooms[0].room_id, 5440);
        assert_eq!(rooms[0].id, "4b3470fa-a6f8-4683-a44d-c3c5a253a38c");
        assert!(rooms[0].is_streaming && rooms[0].auto_record && !rooms[0].is_recording);
    }

    #[test]
    fn run_args_bind_loopback_only() {
        let args = run_args(Path::new("C:/data/recordings"), 23571);
        assert_eq!(args[0], "run");
        assert_eq!(args[1], "C:/data/recordings");
        assert_eq!(args[2], "--bind");
        assert_eq!(args[3], "http://127.0.0.1:23571");
    }

    #[test]
    fn webhook_merge_preserves_other_tools_and_is_idempotent() {
        let merged = merge_webhook_url("http://other.local/hook\nhttp://127.0.0.1:23572/webhook/bililiverecorder", "http://127.0.0.1:23572/webhook/bililiverecorder");
        assert_eq!(merged, "http://other.local/hook\nhttp://127.0.0.1:23572/webhook/bililiverecorder");
        let added = merge_webhook_url("http://other.local/hook", "http://127.0.0.1:23572/webhook/bililiverecorder");
        assert_eq!(added.lines().count(), 2);
        assert!(added.contains("http://other.local/hook"));
        assert!(added.ends_with("/webhook/bililiverecorder"));
    }

    #[test]
    fn v2_template_translates_unified_tokens_and_quality_prefers_codec() {
        let template = v2_name_template("{owner}/{year}-{month}-{date} {hour}-{min}-{sec}-{title}");
        assert!(template.contains("{{ roomId }}") == false);
        assert!(template.contains("{{ name | unescape }}"));
        assert!(template.contains("format_date: \"yyyy\""));
        assert!(template.ends_with("{{ title | unescape }}.flv"));
        let mut settings = Settings::default();
        settings.recorder_quality = 25000;
        settings.recorder_stream_codec = RecorderStreamCodec::Av1Only;
        assert_eq!(v2_recording_quality(&settings), "av125000");
        settings.recorder_stream_codec = RecorderStreamCodec::Hevc;
        let q = v2_recording_quality(&settings);
        assert!(q.starts_with("hevc25000,avc25000"));
        assert_eq!(v2_title_filter_patterns("重播, 回放"), "重播\n回放");
        assert_eq!(v2_title_filter_patterns("/回放|录播/i"), "回放|录播");
    }

    #[test]
    fn recorder_engine_label_is_v2_not_v3() {
        assert_eq!(RecorderEngine::Bililive.label(), "录播姬 v2（BililiveRecorder CLI）");
        assert!(!RecorderEngine::Bililive.label().to_ascii_lowercase().contains("v3"));
    }

    #[test]
    fn mesio_is_a_managed_process_engine_distinct_from_bililive() {
        assert!(RecorderEngine::Mesio.is_managed_process());
        assert!(RecorderEngine::Ffmpeg.is_managed_process());
        assert!(!RecorderEngine::Bililive.is_managed_process());
        assert!(RecorderEngine::Mesio.label().starts_with("mesio"));
        assert_eq!(RecorderEngine::ALL.len(), 4);
        assert_eq!(crate::recording::EngineKind::from(RecorderEngine::Mesio), crate::recording::EngineKind::Mesio);
    }

    #[test]
    fn bililive_flv_is_a_managed_flv_only_engine_with_its_own_kind() {
        let engine = RecorderEngine::BililiveFlv;
        assert!(engine.is_managed_process());
        assert!(engine.is_flv_only());
        assert!(!RecorderEngine::Bililive.is_flv_only());
        assert!(!RecorderEngine::Ffmpeg.is_flv_only());
        assert!(engine.label().contains("FLV"));
        assert_eq!(crate::recording::EngineKind::from(engine), crate::recording::EngineKind::BililiveFlv);
    }
}
