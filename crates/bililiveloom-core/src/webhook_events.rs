//! Normalise both BililiveRecorder v3 envelopes and legacy v2 WebHook payloads.

use crate::models::{WebhookEvent, now};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::path::Path;

fn field<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(found) = value.get(*key) {
            if !found.is_null() {
                return Some(found);
            }
        }
    }
    None
}

fn text(value: &Value, keys: &[&str]) -> Option<String> {
    field(value, keys)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn u64_value(value: &Value, keys: &[&str]) -> Option<u64> {
    match field(value, keys)? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_i64().and_then(|v| u64::try_from(v).ok())),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn f64_value(value: &Value, keys: &[&str]) -> Option<f64> {
    match field(value, keys)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn parse_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let text = value?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.with_timezone(&Utc))
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .ok()
                .map(|n| n.and_utc())
        })
}

fn v3_type(raw: &str) -> &str {
    match raw {
        "stream.started" => "StreamStarted",
        "stream.ended" => "StreamEnded",
        "recording.started" => "SessionStarted",
        "recording.stopped" => "SessionEnded",
        "recording.output.opened" => "FileOpening",
        "recording.output.closed" => "FileClosed",
        other => other,
    }
}

/// Accept v3 (`version: 3`, `type`, `id`, `room`, `data`) and v2
/// (`EventType`, `EventId`, `EventData`) payloads. Unknown v3 subtypes are kept
/// verbatim so they remain visible in the event ledger.
pub fn normalize_webhook(payload: Value) -> Result<WebhookEvent, String> {
    let received_at = now();
    let is_v3 = payload.get("version").and_then(Value::as_u64) == Some(3)
        || (payload.get("type").is_some() && payload.get("EventType").is_none());
    if is_v3 {
        let raw_type = payload
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "v3 事件缺少 type".to_string())?
            .to_string();
        let event_type = v3_type(&raw_type).to_string();
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 240)
            .ok_or_else(|| "v3 事件缺少合法 id".to_string())?
            .to_string();
        let occurred_at = parse_time(payload.get("occurredAt"));
        let room = payload.get("room").cloned().unwrap_or(Value::Null);
        let data = payload.get("data").cloned().unwrap_or(Value::Null);
        let room_id = u64_value(&room, &["number", "roomId", "room_id"])
            .or_else(|| u64_value(&data, &["RoomId", "roomId", "room_id"]))
            .and_then(|v| u32::try_from(v).ok());
        let relative = text(&data, &["RelativePath", "relativePath", "relative_path"]);
        let session_id = text(&data, &["SessionId", "sessionId", "session_id"]);
        Ok(WebhookEvent {
            id,
            event_type,
            raw_type,
            occurred_at,
            received_at,
            room_id,
            room_name: text(&room, &["name", "Name"]).unwrap_or_default(),
            title: text(&room, &["title", "Title"]).unwrap_or_default(),
            session_id,
            relative_path: relative,
            absolute_path: None,
            records_root: None,
            file_size: u64_value(&data, &["FileSize", "fileSize", "Bytes", "bytes", "Size"]),
            duration_seconds: f64_value(
                &data,
                &["Duration", "duration", "MediaDurationSeconds", "mediaDurationSeconds", "ObservedDurationSeconds"],
            ),
            raw: payload,
        })
    } else {
        let raw_type = payload
            .get("EventType")
            .or_else(|| payload.get("eventType"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "WebHook 缺少 EventType".to_string())?
            .to_string();
        let event_type = v3_type(&raw_type).to_string();
        let id = payload
            .get("EventId")
            .or_else(|| payload.get("eventId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 240)
            .ok_or_else(|| "WebHook 缺少合法 EventId".to_string())?
            .to_string();
        let occurred_at = parse_time(payload.get("EventTimestamp").or_else(|| payload.get("eventTimestamp")));
        let data = payload
            .get("EventData")
            .or_else(|| payload.get("eventData"))
            .cloned()
            .unwrap_or(Value::Null);
        let room_id = u64_value(&data, &["RoomId", "roomId", "room_id"]).and_then(|v| u32::try_from(v).ok());
        Ok(WebhookEvent {
            id,
            event_type,
            raw_type,
            occurred_at,
            received_at,
            room_id,
            room_name: text(&data, &["Name", "name", "roomName"]).unwrap_or_default(),
            title: text(&data, &["Title", "title"]).unwrap_or_default(),
            session_id: text(&data, &["SessionId", "sessionId", "session_id"]),
            relative_path: text(&data, &["RelativePath", "relativePath", "relative_path"]),
            absolute_path: None,
            records_root: None,
            file_size: u64_value(&data, &["FileSize", "fileSize", "Bytes", "bytes"]),
            duration_seconds: f64_value(&data, &["Duration", "duration", "MediaDurationSeconds"]),
            raw: payload,
        })
    }
}

fn parse_webhook_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(parsed) = parse_time(Some(value)) {
        return Some(parsed);
    }
    let raw = value.as_i64()?;
    let seconds = if raw > 100_000_000_000 { raw / 1000 } else { raw };
    DateTime::<Utc>::from_timestamp(seconds, 0)
}

/// Split a path reported by a custom/blrec WebHook into:
/// - `relative_path`: workspace-relative path when inside `records_dir` (used
///   by the existing recorder pipeline), otherwise the raw reported path kept
///   for display/session grouping;
/// - `absolute_path`: normalized absolute candidate used (only if policy
///   allows) by automation file actions.
fn classify_webhook_path(raw: &str, records_dir: &std::path::Path) -> (Option<String>, Option<String>) {
    let raw = raw.trim();
    if raw.is_empty() {
        return (None, None);
    }
    let candidate = std::path::PathBuf::from(raw);
    let absolute = if candidate.is_absolute() { candidate } else { records_dir.join(&candidate) };
    let inside_relative = absolute
        .strip_prefix(records_dir)
        .ok()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .filter(|s| !s.is_empty());
    let relative_path = inside_relative.unwrap_or_else(|| raw.to_string());
    let absolute_path = absolute.is_absolute().then(|| absolute.to_string_lossy().into_owned());
    (Some(relative_path), absolute_path)
}

/// Deterministic fallback id for providers whose payload has no event id.
/// Re-delivering the same JSON produces the same id, so the existing
/// `live.events` idempotency check does not process it twice. A random UUID
/// would turn provider retries into duplicate automation tasks.
fn stable_event_id(prefix: &str, parts: &[&str]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        ctx.update(part.as_bytes());
        ctx.update(&[0]);
    }
    let digest = ctx.finish();
    let hex: String = digest.as_ref().iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("{prefix}-{hex}")
}

/// Compatibility normalizer for upstream's `/webhook/custom` contract:
/// `event` must be FileOpening/FileClosed/FileError, `filePath` and `roomId`
/// are required; opening/closing also need `time`, `title`, `username`.
pub fn normalize_custom_webhook(payload: Value, records_dir: &std::path::Path) -> Result<WebhookEvent, String> {
    let received_at = now();
    let event_type = payload
        .get("event")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "custom WebHook 缺少 event".to_string())?
        .to_string();
    if !matches!(event_type.as_str(), "FileOpening" | "FileClosed" | "FileError") {
        return Err("custom WebHook 的 event 只支持 FileOpening / FileClosed / FileError".into());
    }
    let file_path = text(&payload, &["filePath", "file_path", "path"])
        .ok_or_else(|| "custom WebHook 缺少 filePath".to_string())?;
    let room_id = u64_value(&payload, &["roomId", "room_id", "room"])
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v != 0)
        .ok_or_else(|| "custom WebHook 缺少合法 roomId".to_string())?;
    let title = text(&payload, &["title"]).unwrap_or_default();
    let username = text(&payload, &["username", "userName", "uname"]).unwrap_or_default();
    let time_present = payload.get("time").filter(|v| !v.is_null());
    let occurred_at = parse_webhook_time(time_present);
    if matches!(event_type.as_str(), "FileOpening" | "FileClosed") {
        if time_present.is_none() || occurred_at.is_none() {
            return Err("custom WebHook 缺少合法的 time（需 ISO 时间或 Unix 时间戳）".into());
        }
        if title.is_empty() || username.is_empty() {
            return Err("custom WebHook 的 FileOpening/FileClosed 事件需要 title 与 username".into());
        }
    }
    let raw_time = payload.get("time").map(|v| v.to_string()).unwrap_or_default();
    let room_text = room_id.to_string();
    let id = text(&payload, &["id", "eventId", "event_id"])
        .filter(|id| id.len() <= 240)
        .unwrap_or_else(|| stable_event_id("custom", &[&event_type, &room_text, &file_path, &raw_time, &title, &username]));
    let (relative_path, absolute_path) = classify_webhook_path(&file_path, records_dir);
    Ok(WebhookEvent {
        id,
        event_type: event_type.clone(),
        raw_type: event_type,
        occurred_at,
        received_at,
        room_id: Some(room_id),
        room_name: username,
        title,
        session_id: text(&payload, &["sessionId", "session_id"]),
        relative_path,
        absolute_path,
        records_root: None,
        file_size: u64_value(&payload, &["fileSize", "file_size", "size"]),
        duration_seconds: f64_value(&payload, &["duration", "durationSeconds", "duration_seconds"]),
        raw: payload,
    })
}

/// Compatibility normalizer for blrec's `/webhook/blrec` contract:
/// VideoFileCreatedEvent -> FileOpening, VideoFileCompletedEvent -> FileClosed,
/// with `data.room_id`, `data.path` and `date`. Optional `title`/`username`
/// fields are honored; the backend may enrich missing Bilibili room metadata
/// from the public room API.
pub fn normalize_blrec_webhook(payload: Value, records_dir: &std::path::Path) -> Result<WebhookEvent, String> {
    let received_at = now();
    let raw_type = payload
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "blrec WebHook 缺少 type".to_string())?
        .to_string();
    let event_type = match raw_type.as_str() {
        "VideoFileCompletedEvent" => "FileClosed",
        "VideoFileCreatedEvent" => "FileOpening",
        _ => return Err(format!("blrec WebHook 暂只支持 VideoFileCreatedEvent / VideoFileCompletedEvent，收到 {raw_type}")),
    };
    let data = payload.get("data").filter(|v| v.is_object()).ok_or_else(|| "blrec WebHook 缺少 data 对象".to_string())?;
    let room_id = u64_value(data, &["room_id", "roomId"])
        .and_then(|v| u32::try_from(v).ok())
        .filter(|v| *v != 0)
        .ok_or_else(|| "blrec WebHook 缺少合法 data.room_id".to_string())?;
    let file_path = text(data, &["path", "filePath", "file_path"])
        .ok_or_else(|| "blrec WebHook 缺少 data.path".to_string())?;
    let occurred_at = parse_webhook_time(payload.get("date").or_else(|| payload.get("time")));
    let raw_date = payload.get("date").or_else(|| payload.get("time")).map(|v| v.to_string()).unwrap_or_default();
    let room_text = room_id.to_string();
    let id = text(&payload, &["id", "eventId", "event_id"])
        .filter(|id| id.len() <= 240)
        .unwrap_or_else(|| stable_event_id("blrec", &[&raw_type, &room_text, &file_path, &raw_date]));
    let room_name = text(&payload, &["room_name", "roomName", "username", "uname"])
        .or_else(|| text(data, &["room_name", "roomName", "username", "uname"]))
        .unwrap_or_default();
    let title = text(&payload, &["title", "room_title"])
        .or_else(|| text(data, &["title", "room_title"]))
        .unwrap_or_default();
    let (relative_path, absolute_path) = classify_webhook_path(&file_path, records_dir);
    Ok(WebhookEvent {
        id,
        event_type: event_type.to_string(),
        raw_type,
        occurred_at,
        received_at,
        room_id: Some(room_id),
        room_name,
        title,
        session_id: text(data, &["session_id", "sessionId"]),
        relative_path,
        absolute_path,
        records_root: None,
        file_size: u64_value(data, &["size", "file_size", "fileSize"]),
        duration_seconds: f64_value(data, &["duration", "duration_seconds", "durationSeconds"]),
        raw: payload,
    })
}

/// A validated provider payload after normalisation.
///
/// DDTV and oneLiveRec only report a file once it is complete. Their adapters
/// synthesize both the `FileOpening` and `FileClosed` ledger events from that
/// single completion payload, so one HTTP request can yield two events.
/// `notice` explains a valid payload that intentionally yields no event (for
/// example a DDTV `StartRecording` that does not reference a media file yet).
#[derive(Debug, Clone, Default)]
pub struct WebhookBatch {
    pub events: Vec<WebhookEvent>,
    pub notice: Option<String>,
}

impl WebhookBatch {
    pub fn one(event: WebhookEvent) -> Self {
        Self {
            events: vec![event],
            notice: None,
        }
    }

    pub fn ignored(notice: impl Into<String>) -> Self {
        Self {
            events: Vec::new(),
            notice: Some(notice.into()),
        }
    }
}

/// Normalise a path fragment for the DDTV file lookup: Windows and POSIX
/// separators collapse to `/`, empty and `.` components are dropped and the
/// comparison is case-insensitive.
fn normalize_path_for_match(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
        .to_lowercase()
}

/// BiliLive-Tools' `getDDTVTrueFile` picks the last video entry whose path
/// contains `LiveChatListener.File` (`entry.includes(listener)`). Keep the
/// substring semantics (the listener is usually a path without its media
/// extension) but anchor the match: it must start at a path-component boundary
/// and the remaining characters must not continue an alphanumeric file name.
/// That keeps intended hits such as `.../seg` → `.../seg_fix.mp4` while
/// refusing accidental prefix hits such as `a` matching `abc`. Empty input
/// never matches.
fn normalized_path_matches(entry: &str, listener: &str) -> bool {
    if entry.is_empty() || listener.is_empty() {
        return false;
    }
    let mut from = 0usize;
    while let Some(offset) = entry[from..].find(listener) {
        let start = from + offset;
        let end = start + listener.len();
        let before_is_boundary = start == 0 || entry[..start].ends_with('/');
        let after_is_boundary = entry[end..]
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric())
            .unwrap_or(true);
        if before_is_boundary && after_is_boundary {
            return true;
        }
        from = start + entry[start..].chars().next().map(char::len_utf8).unwrap_or(1);
        if from >= entry.len() {
            break;
        }
    }
    false
}

/// Provider timestamps vary between ISO strings, naive wall-clock strings and
/// Unix seconds/milliseconds. Naive strings are interpreted as UTC so results
/// never depend on the host timezone. Unparseable values are reported as
/// absent; callers decide which approximation to use instead.
fn parse_provider_time(value: Option<&Value>) -> Option<DateTime<Utc>> {
    let value = value?;
    if let Some(parsed) = parse_time(Some(value)) {
        return Some(parsed);
    }
    if let Some(text) = value.as_str().map(str::trim).filter(|text| !text.is_empty()) {
        for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y/%m/%d %H:%M:%S%.f"] {
            if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(text, format) {
                return Some(naive.and_utc());
            }
        }
        if let Ok(raw) = text.parse::<i64>() {
            return unix_to_utc(raw);
        }
        return None;
    }
    value.as_i64().and_then(unix_to_utc)
}

fn unix_to_utc(raw: i64) -> Option<DateTime<Utc>> {
    if raw <= 0 {
        return None;
    }
    if raw > 100_000_000_000 {
        DateTime::<Utc>::from_timestamp(raw / 1000, ((raw % 1000) * 1_000_000) as u32)
    } else {
        DateTime::<Utc>::from_timestamp(raw, 0)
    }
}

/// Best-effort start-time approximation for synthesized `FileOpening` events
/// when the provider has no start timestamp. Paths are untrusted payload input:
/// UNC paths are skipped so the single WebHook thread never touches a network
/// share just to approximate a timestamp. Missing files and filesystems that do
/// not expose a creation time fall through to the receive time. The result is
/// always an approximation, never an engine-reported start time.
fn file_creation_time(path: &Path) -> Option<DateTime<Utc>> {
    let text = path.to_string_lossy();
    let trimmed = text.trim_start();
    // Only probe local drive-letter absolute paths. UNC paths (`\\server`,
    // `//server`), root-relative paths (`/server`, `\server`) and the mixed
    // `/\server\share` form all resolve to an SMB share on Windows. The WebHook
    // listener is reachable from any local process (and potentially a browser
    // on the local network), and ingestion runs on its single thread, so an
    // untrusted payload must never make it open a network share (NTLM leak /
    // stalling all providers). Verbatim and device namespaces are rejected for
    // the same reason. Mapped drives and junctions remain a local-machine
    // configuration concern and are documented as such.
    let bytes = trimmed.as_bytes();
    let drive_absolute = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    if !drive_absolute {
        return None;
    }
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    metadata.created().ok().map(DateTime::<Utc>::from)
}

fn checked_text(value: &Value, keys: &[&str], label: &str) -> Result<String, String> {
    match field(value, keys) {
        None => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.trim().to_string()),
        Some(_) => Err(format!("{label} 需为字符串")),
    }
}

fn loose_text(value: &Value, keys: &[&str], label: &str) -> Result<String, String> {
    match field(value, keys) {
        None => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.trim().to_string()),
        Some(Value::Number(number)) => Ok(number.to_string()),
        Some(_) => Err(format!("{label} 需为字符串或数字")),
    }
}

fn ddtv_title(data: &Value, label: &str) -> Result<String, String> {
    match data.get("Title") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.trim().to_string()),
        Some(Value::Object(_)) => match data.get("Title").and_then(|title| title.get("Value")) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(text)) => Ok(text.trim().to_string()),
            Some(_) => Err(format!("{label} 的 Value 需为字符串")),
        },
        Some(_) => Err(format!("{label} 需为对象（含 Value）或字符串")),
    }
}

fn optional_metadata_text(payload: &Value, data: &Value, keys: &[&str], label: &str) -> Result<String, String> {
    if field(payload, keys).is_some() {
        return checked_text(payload, keys, label);
    }
    checked_text(data, keys, label)
}

/// Resolve the real DDTV video path from `data.DownInfo`.
///
/// `pending_if_missing` is used for `StartRecording`: a missing `DownInfo`,
/// `LiveChatListener`, listener file or `VideoFile` list means the recorder has
/// not reported a concrete file yet, so the caller ignores the payload instead
/// of failing it. Wrong JSON types are always validation errors, even for
/// `StartRecording`. Only the first matching structure is inspected; one
/// request resolves at most one video file (the last matching entry), matching
/// the reference behavior even when the payload lists several segments.
fn resolve_ddtv_video(data: &Value, pending_if_missing: bool) -> Result<Option<String>, String> {
    let missing = |message: &str| -> Result<Option<String>, String> {
        if pending_if_missing { Ok(None) } else { Err(message.to_string()) }
    };
    let Some(down) = data.get("DownInfo") else {
        return missing("DDTV WebHook 缺少 data.DownInfo 对象（RecordingEnd 需要录制文件信息）");
    };
    if down.is_null() {
        return missing("DDTV WebHook 缺少 data.DownInfo 对象（RecordingEnd 需要录制文件信息）");
    }
    if !down.is_object() {
        return Err("DDTV WebHook 的 data.DownInfo 需为对象".into());
    }
    let Some(listener) = down.get("LiveChatListener") else {
        return missing("DDTV WebHook 缺少 data.DownInfo.LiveChatListener 对象（请确认 DDTV 已启用弹幕录制且版本兼容）");
    };
    if listener.is_null() {
        return missing("DDTV WebHook 缺少 data.DownInfo.LiveChatListener 对象（请确认 DDTV 已启用弹幕录制且版本兼容）");
    }
    if !listener.is_object() {
        return Err("DDTV WebHook 的 data.DownInfo.LiveChatListener 需为对象".into());
    }
    let listener_file = match listener.get("File") {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Null) | None => {
            return missing("DDTV WebHook 缺少 data.DownInfo.LiveChatListener.File 文件路径");
        }
        Some(_) => return Err("DDTV WebHook 的 data.DownInfo.LiveChatListener.File 需为字符串".into()),
    };
    let listener_norm = normalize_path_for_match(&listener_file);
    if listener_norm.is_empty() {
        return missing("DDTV WebHook 的 data.DownInfo.LiveChatListener.File 为空，无法匹配录制文件");
    }
    let Some(downloads) = down.get("DownloadFileList") else {
        return missing("DDTV WebHook 缺少 data.DownInfo.DownloadFileList 对象");
    };
    if downloads.is_null() {
        return missing("DDTV WebHook 缺少 data.DownInfo.DownloadFileList 对象");
    }
    if !downloads.is_object() {
        return Err("DDTV WebHook 的 data.DownInfo.DownloadFileList 需为对象".into());
    }
    let Some(videos) = downloads.get("VideoFile") else {
        return missing("DDTV WebHook 缺少 data.DownInfo.DownloadFileList.VideoFile 数组");
    };
    if videos.is_null() {
        return missing("DDTV WebHook 缺少 data.DownInfo.DownloadFileList.VideoFile 数组");
    }
    let videos = videos
        .as_array()
        .ok_or_else(|| "DDTV WebHook 的 data.DownInfo.DownloadFileList.VideoFile 需为字符串数组".to_string())?;
    let mut entries: Vec<(String, String)> = Vec::with_capacity(videos.len());
    for (index, entry) in videos.iter().enumerate() {
        let raw = entry.as_str().ok_or_else(|| {
            format!("DDTV WebHook 的 data.DownInfo.DownloadFileList.VideoFile 第 {} 项需为字符串", index + 1)
        })?;
        let normalized = normalize_path_for_match(raw);
        if !normalized.is_empty() {
            entries.push((normalized, raw.trim().to_string()));
        }
    }
    // Reference semantics: search from the end and use the last entry whose
    // normalized path contains the listener. `DanmuFile` is not resolved here;
    // the original payload (including the danmu path) is kept in `raw`.
    let selected = entries
        .iter()
        .rev()
        .find(|(normalized, _)| normalized_path_matches(normalized, &listener_norm))
        .map(|(_, raw)| raw.clone());
    match selected {
        Some(video) => Ok(Some(video)),
        None if pending_if_missing => Ok(None),
        None => Err(format!(
            "DDTV WebHook 未能在 data.DownInfo.DownloadFileList.VideoFile 中找到与 LiveChatListener.File（{listener_file}）匹配的录制文件"
        )),
    }
}

/// Normalizer for DDTV's `/webhook/ddtv` contract (same payload shape as
/// BiliLive-Tools): a `RecordingEnd` / `StartRecording` command whose
/// `data.DownInfo.LiveChatListener.File` (the listener path, usually without
/// the media extension) selects the real video from
/// `data.DownInfo.DownloadFileList.VideoFile`. The last matching entry wins,
/// mirroring `getDDTVTrueFile`; matching normalizes Windows separators and
/// case and refuses empty / accidental prefix matches.
///
/// DDTV has no separate "opening" signal, so a resolved file yields a
/// synthesized `FileOpening` and `FileClosed`. The opening time is
/// `DownInfo.StartTime` when parseable, else the file's creation time when it
/// exists locally, else the receive time; the closing time is the receive
/// time. No sleep or network/metadata lookup happens here. A `StartRecording`
/// without a resolvable file is a no-op notice (the later `RecordingEnd` is the
/// event that carries the completed file); a `RecordingEnd` without a
/// resolvable file is a validation error. One request yields at most one pair;
/// other entries in `DownloadFileList` are ignored.
///
/// IDs are derived from the command, room, selected file and raw `StartTime`
/// plus the synthesized kind, so identical redelivery is idempotent, the
/// opening and closing events never collide, and `StartRecording` /
/// `RecordingEnd` for the same file stay distinct.
pub fn normalize_ddtv_webhook(payload: Value, records_dir: &Path) -> Result<WebhookBatch, String> {
    let received_at = now();
    let object = payload
        .as_object()
        .ok_or_else(|| "DDTV WebHook 请求体需为 JSON 对象".to_string())?;
    let cmd = match object.get("cmd") {
        Some(Value::String(cmd)) if !cmd.trim().is_empty() => cmd.trim().to_string(),
        Some(Value::String(_)) | Some(Value::Null) | None => return Err("DDTV WebHook 缺少 cmd".into()),
        Some(_) => return Err("DDTV WebHook 的 cmd 需为字符串".into()),
    };
    if !matches!(cmd.as_str(), "RecordingEnd" | "StartRecording") {
        return Err(format!("DDTV WebHook 仅支持 cmd=RecordingEnd / StartRecording，收到 {cmd}"));
    }
    let data = object
        .get("data")
        .ok_or_else(|| "DDTV WebHook 缺少 data 对象".to_string())?;
    if data.is_null() {
        return Err("DDTV WebHook 缺少 data 对象".into());
    }
    if !data.is_object() {
        return Err("DDTV WebHook 的 data 需为对象".into());
    }
    let room_id = u64_value(data, &["RoomId", "roomId", "room_id"])
        .and_then(|value| u32::try_from(value).ok())
        .filter(|room| *room != 0)
        .ok_or_else(|| "DDTV WebHook 缺少合法 data.RoomId".to_string())?;
    let room_name = checked_text(data, &["Name", "name"], "DDTV WebHook 的 data.Name")?;
    let title = ddtv_title(data, "DDTV WebHook 的 data.Title")?;
    let pending_if_missing = cmd == "StartRecording";
    let Some(video) = resolve_ddtv_video(data, pending_if_missing)? else {
        return Ok(WebhookBatch::ignored(format!(
            "DDTV {cmd} 事件尚无可用录制文件（DownInfo.LiveChatListener/DownloadFileList 未就绪或没有匹配项），已忽略；不会伪造录制文件"
        )));
    };
    let start_value = data.get("DownInfo").and_then(|down| down.get("StartTime"));
    let start_time = parse_provider_time(start_value);
    let raw_start = start_value.map(Value::to_string).unwrap_or_default();
    let (relative_path, absolute_path) = classify_webhook_path(&video, records_dir);
    let absolute = absolute_path.as_deref().map(Path::new);
    let opened_at = start_time
        .or_else(|| absolute.and_then(file_creation_time))
        .unwrap_or(received_at);
    let session_id = Some(format!("ddtv-{room_id}-{}", opened_at.format("%Y%m%d")));
    let room_text = room_id.to_string();
    let video_text = video.trim();
    let opening_id = stable_event_id("ddtv", &["FileOpening", &cmd, &room_text, video_text, &raw_start]);
    let closing_id = stable_event_id("ddtv", &["FileClosed", &cmd, &room_text, video_text, &raw_start]);
    let build = |id: String, event_type: &str, occurred_at: DateTime<Utc>| WebhookEvent {
        id,
        event_type: event_type.to_string(),
        raw_type: cmd.clone(),
        occurred_at: Some(occurred_at),
        received_at,
        room_id: Some(room_id),
        room_name: room_name.clone(),
        title: title.clone(),
        session_id: session_id.clone(),
        relative_path: relative_path.clone(),
        absolute_path: absolute_path.clone(),
        records_root: None,
        file_size: None,
        duration_seconds: None,
        raw: payload.clone(),
    };
    Ok(WebhookBatch {
        events: vec![build(opening_id, "FileOpening", opened_at), build(closing_id, "FileClosed", received_at)],
        notice: None,
    })
}

/// Normalizer for oneLiveRec's `/webhook/oneliverec` contract. Only the
/// `video_transmux_finish` event is accepted and `data.output` is required.
/// Like BiliLive-Tools we synthesize `FileOpening` + `FileClosed` from that
/// completion event, but synchronously: no ffprobe/tag inspection, metadata
/// probing or 1 s + 5 s sleeps run on the WebHook thread. oneLiveRec does not
/// provide the title or streamer name; optional `title` / `username` (also
/// accepted under `data`) are honored and otherwise stay empty.
///
/// The close time is the payload `ts` when parseable, else the receive time.
/// The opening time is the output file's creation time when it exists locally,
/// else the receive time; there is no engine start timestamp in the payload.
/// Both are approximations for synthesized events. `data.channel` maps to a
/// Bilibili room number when it is numeric; non-numeric channels (or a missing
/// channel, e.g. non-Bilibili platforms) are kept room-less. IDs include the
/// provider event id (when present), raw `ts`, platform/channel/input/output
/// and the synthesized kind, so retries dedupe both events while different
/// files, timestamps or provider ids never collide.
pub fn normalize_oneliverec_webhook(payload: Value, records_dir: &Path) -> Result<WebhookBatch, String> {
    let received_at = now();
    let object = payload
        .as_object()
        .ok_or_else(|| "oneLiveRec WebHook 请求体需为 JSON 对象".to_string())?;
    let raw_type = match object.get("type") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
        Some(Value::String(_)) | Some(Value::Null) | None => return Err("oneLiveRec WebHook 缺少 type".into()),
        Some(_) => return Err("oneLiveRec WebHook 的 type 需为字符串".into()),
    };
    if raw_type != "video_transmux_finish" {
        return Err(format!("oneLiveRec WebHook 仅支持 type=video_transmux_finish，收到 {raw_type}"));
    }
    let data = object
        .get("data")
        .ok_or_else(|| "oneLiveRec WebHook 缺少 data 对象".to_string())?;
    if data.is_null() {
        return Err("oneLiveRec WebHook 缺少 data 对象".into());
    }
    if !data.is_object() {
        return Err("oneLiveRec WebHook 的 data 需为对象".into());
    }
    let output = match data.get("output") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
        Some(Value::String(_)) | Some(Value::Null) | None => {
            return Err("oneLiveRec WebHook 缺少 data.output".into());
        }
        Some(_) => return Err("oneLiveRec WebHook 的 data.output 需为字符串".into()),
    };
    let platform = loose_text(data, &["platform"], "oneLiveRec WebHook 的 data.platform")?;
    let channel = loose_text(data, &["channel"], "oneLiveRec WebHook 的 data.channel")?;
    let input = loose_text(data, &["input"], "oneLiveRec WebHook 的 data.input")?;
    let event_id = object.get("id").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let ts_value = object.get("ts");
    let ts = parse_provider_time(ts_value);
    let ts_raw = ts_value.map(Value::to_string).unwrap_or_default();
    let room_id = channel
        .parse::<u64>()
        .ok()
        .and_then(|value| u32::try_from(value).ok())
        .filter(|room| *room != 0);
    let title = optional_metadata_text(&payload, data, &["title", "room_title"], "oneLiveRec WebHook 的 title")?;
    let room_name =
        optional_metadata_text(&payload, data, &["username", "userName", "uname"], "oneLiveRec WebHook 的 username")?;
    let (relative_path, absolute_path) = classify_webhook_path(&output, records_dir);
    let absolute = absolute_path.as_deref().map(Path::new);
    let opened_at = absolute.and_then(file_creation_time).unwrap_or(received_at);
    let closed_at = ts.unwrap_or(received_at);
    let grouping = if channel.is_empty() {
        "unknown".to_string()
    } else if room_id.is_some() {
        channel.clone()
    } else {
        channel
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let session_id = Some(format!("oneliverec-{grouping}-{}", opened_at.format("%Y%m%d")));
    let opening_id = stable_event_id(
        "oneliverec",
        &["FileOpening", event_id, &ts_raw, &platform, &channel, &input, &output],
    );
    let closing_id = stable_event_id(
        "oneliverec",
        &["FileClosed", event_id, &ts_raw, &platform, &channel, &input, &output],
    );
    let build = |id: String, event_type: &str, occurred_at: DateTime<Utc>| WebhookEvent {
        id,
        event_type: event_type.to_string(),
        raw_type: raw_type.clone(),
        occurred_at: Some(occurred_at),
        received_at,
        room_id,
        room_name: room_name.clone(),
        title: title.clone(),
        session_id: session_id.clone(),
        relative_path: relative_path.clone(),
        absolute_path: absolute_path.clone(),
        records_root: None,
        file_size: None,
        duration_seconds: None,
        raw: payload.clone(),
    };
    Ok(WebhookBatch {
        events: vec![build(opening_id, "FileOpening", opened_at), build(closing_id, "FileClosed", closed_at)],
        notice: None,
    })
}

#[cfg(test)]
mod provider_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_webhook_contract_maps_fields_and_classifies_paths() {
        let rec = std::env::temp_dir().join("blt-webhook-custom-rec");
        let inside = rec.join("custom").join("part.mp4");
        let payload = json!({
            "event": "FileClosed", "filePath": inside.to_string_lossy(), "roomId": "5440",
            "time": "2026-12-26T12:00:00Z", "title": "晚安电台", "username": "测试主播",
            "platform": "douyu", "software": "other-tool", "fileSize": 12345,
            "duration": 66.5, "sessionId": "custom-session-1"
        });
        let ev = normalize_custom_webhook(payload, &rec).unwrap();
        assert_eq!(ev.event_type, "FileClosed");
        assert_eq!(ev.raw_type, "FileClosed");
        assert_eq!(ev.room_id, Some(5440));
        assert_eq!(ev.room_name, "测试主播");
        assert_eq!(ev.title, "晚安电台");
        assert_eq!(ev.relative_path.as_deref(), Some("custom/part.mp4"));
        assert_eq!(ev.absolute_path.as_deref().map(std::path::Path::new), Some(inside.as_path()));
        assert!(ev.occurred_at.is_some() && ev.id.starts_with("custom-"));
        assert_eq!(ev.file_size, Some(12345));
        assert_eq!(ev.duration_seconds, Some(66.5));
        assert_eq!(ev.session_id.as_deref(), Some("custom-session-1"));
        // Outside the recorder workspace: keep raw display path but separate absolute candidate.
        let outside = std::env::temp_dir().join("blt-webhook-custom-outside.mp4");
        let outside_payload = json!({
            "event": "FileClosed", "filePath": outside.to_string_lossy(), "roomId": 5440,
            "time": "2026-12-26T12:00:00Z", "title": "标题", "username": "主播", "id": "custom-fixed-id"
        });
        let ev = normalize_custom_webhook(outside_payload, &rec).unwrap();
        assert_eq!(ev.id, "custom-fixed-id");
        assert_eq!(ev.relative_path.as_deref(), Some(outside.to_string_lossy().as_ref()));
        assert_eq!(ev.absolute_path.as_deref().map(std::path::Path::new), Some(outside.as_path()));
        // FileError does not require time/title/username in the upstream contract.
        let err_ev = normalize_custom_webhook(json!({"event":"FileError","filePath":"x.flv","roomId":123}), &rec).unwrap();
        assert_eq!(err_ev.event_type, "FileError");
        assert!(err_ev.occurred_at.is_none() && err_ev.title.is_empty());
        // Validation errors.
        for bad in [
            json!({"event":"FileClosed","filePath":"a.mp4","roomId":1,"title":"t","username":"u"}),
            json!({"event":"FileClosed","filePath":"a.mp4","time":"2026-12-26T12:00:00Z","title":"t","username":"u"}),
            json!({"event":"FileClosed","filePath":"a.mp4","roomId":1,"time":"not-a-date","title":"t","username":"u"}),
            json!({"event":"FileClosed","filePath":"a.mp4","roomId":1,"time":"2026-12-26T12:00:00Z","title":"t"}),
            json!({"event":"Unknown","filePath":"a.mp4","roomId":1}),
            json!({"event":"FileError","roomId":1}),
        ] {
            assert!(normalize_custom_webhook(bad.clone(), &rec).is_err(), "invalid custom payload accepted: {bad}");
        }
    }

    #[test]
    fn blrec_webhook_contract_maps_created_and_completed_events() {
        let rec = std::env::temp_dir().join("blt-webhook-blrec-rec");
        let file = rec.join("5440").join("record.flv");
        let created = json!({
            "type":"VideoFileCreatedEvent", "date":"2026-12-26T12:00:00+08:00",
            "data":{"room_id":5440,"path":file.to_string_lossy(),"size":10,"duration":2.5}
        });
        let ev = normalize_blrec_webhook(created, &rec).unwrap();
        assert_eq!(ev.event_type, "FileOpening");
        assert_eq!(ev.raw_type, "VideoFileCreatedEvent");
        assert_eq!(ev.room_id, Some(5440));
        assert_eq!(ev.relative_path.as_deref(), Some("5440/record.flv"));
        assert_eq!(ev.absolute_path.as_deref().map(std::path::Path::new), Some(file.as_path()));
        assert!(ev.occurred_at.is_some() && ev.id.starts_with("blrec-"));
        assert_eq!(ev.file_size, Some(10));
        let completed = json!({
            "type":"VideoFileCompletedEvent", "date":"2026-12-26T04:00:00Z", "id":"blrec-delivery-1",
            "data":{"room_id":"5440","path":file.to_string_lossy(),"title":"直播回放","uname":"主播"}
        });
        let ev = normalize_blrec_webhook(completed, &rec).unwrap();
        assert_eq!(ev.event_type, "FileClosed");
        assert_eq!(ev.id, "blrec-delivery-1");
        assert_eq!(ev.title, "直播回放");
        assert_eq!(ev.room_name, "主播");
        assert!(normalize_blrec_webhook(json!({"type":"OtherEvent","data":{}}), &rec).is_err());
        assert!(normalize_blrec_webhook(json!({"type":"VideoFileCompletedEvent","data":{"path":"a"}}), &rec).is_err());
        assert!(normalize_blrec_webhook(json!({"type":"VideoFileCompletedEvent","data":{"room_id":5440}}), &rec).is_err());
    }

    #[test]
    fn provider_fallback_ids_are_stable_for_identical_payloads_and_change_with_content() {
        let rec = std::env::temp_dir().join("blt-webhook-stable-id");
        let custom = json!({"event":"FileClosed","filePath":"a.mp4","roomId":5440,"time":"2026-12-26T12:00:00Z","title":"标题","username":"主播"});
        let first = normalize_custom_webhook(custom.clone(), &rec).unwrap();
        let second = normalize_custom_webhook(custom, &rec).unwrap();
        assert_eq!(first.id, second.id, "redelivering identical custom JSON must be idempotent");
        let mut changed = json!({"event":"FileClosed","filePath":"b.mp4","roomId":5440,"time":"2026-12-26T12:00:00Z","title":"标题","username":"主播"});
        assert_ne!(normalize_custom_webhook(changed.clone(), &rec).unwrap().id, first.id);
        changed["filePath"] = json!("a.mp4");
        changed["event"] = json!("FileOpening");
        assert_ne!(normalize_custom_webhook(changed, &rec).unwrap().id, first.id, "event type is part of the custom id");
        let blrec = json!({"type":"VideoFileCompletedEvent","date":"2026-12-26T04:00:00Z","data":{"room_id":5440,"path":"a.flv"}});
        let first = normalize_blrec_webhook(blrec.clone(), &rec).unwrap();
        let second = normalize_blrec_webhook(blrec, &rec).unwrap();
        assert_eq!(first.id, second.id, "redelivering identical blrec JSON must be idempotent");
        let changed = json!({"type":"VideoFileCompletedEvent","date":"2026-12-26T04:00:00Z","data":{"room_id":5441,"path":"a.flv"}});
        assert_ne!(normalize_blrec_webhook(changed, &rec).unwrap().id, first.id);
    }

    #[test]
    fn file_creation_time_probe_only_accepts_local_drive_paths() {
        // None of these may reach `fs::metadata`: on Windows they resolve to an
        // SMB share (or a verbatim/device namespace) and would block the single
        // WebHook thread / leak NTLM to the host named in an untrusted payload.
        for raw in [
            r"\\server\share\x.flv",
            r"/\server\share\x.flv",
            r"\/server/share/x.flv",
            r"//server/share/x.flv",
            r"/server/x.flv",
            r"\rooted\x.flv",
            r"\\?\C:\x.flv",
            r"C:relative.flv",
            
        ] {
            assert!(
                super::file_creation_time(Path::new(raw)).is_none(),
                "{raw} must not be probed"
            );
        }
        // A local drive-letter path is the only accepted shape. Creation time
        // support depends on platform/filesystem, so only assert the call is
        // harmless.
        let local = std::env::temp_dir().join(format!(
            "blt-webhook-creation-{}.tmp",
            std::process::id()
        ));
        std::fs::write(&local, b"x").unwrap();
        let _ = super::file_creation_time(&local);
        let _ = std::fs::remove_file(&local);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn v3_output_closed_is_normalized() {
        let payload = json!({
            "version": 3, "id": "evt-1", "type": "recording.output.closed",
            "occurredAt": "2026-12-26T04:00:00Z",
            "room": {"number": 5440, "name": "测试主播", "title": "夜聊"},
            "data": {"SessionId": "s1", "RelativePath": "5440/rec.mp4", "FileSize": 100, "MediaDurationSeconds": 12.5}
        });
        let ev = normalize_webhook(payload).unwrap();
        assert_eq!(ev.event_type, "FileClosed");
        assert_eq!(ev.raw_type, "recording.output.closed");
        assert_eq!(ev.room_id, Some(5440));
        assert_eq!(ev.room_name, "测试主播");
        assert_eq!(ev.relative_path.as_deref(), Some("5440/rec.mp4"));
        assert_eq!(ev.file_size, Some(100));
        assert_eq!(ev.duration_seconds, Some(12.5));
        assert_eq!(ev.session_id.as_deref(), Some("s1"));
        assert!(ev.occurred_at.is_some());
    }

    #[test]
    fn v2_file_closed_payload_is_normalized() {
        let payload = json!({
            "EventType": "FileClosed", "EventId": "old-2",
            "EventTimestamp": "2026-12-26T04:00:00+08:00",
            "EventData": {"RoomId": 5440, "Name": "主播", "Title": "标题", "RelativePath": "a.flv", "FileSize": 9, "Duration": 1.25}
        });
        let ev = normalize_webhook(payload).unwrap();
        assert_eq!(ev.id, "old-2");
        assert_eq!(ev.event_type, "FileClosed");
        assert_eq!(ev.room_id, Some(5440));
        assert_eq!(ev.file_size, Some(9));
    }

    #[test]
    fn v3_unknown_event_is_preserved_and_missing_id_rejected() {
        let ev = normalize_webhook(json!({"version":3,"id":"x","type":"recording.stalled","data":{}})).unwrap();
        assert_eq!(ev.event_type, "recording.stalled");
        assert!(normalize_webhook(json!({"version":3,"type":"recording.stalled"})).is_err());
        assert!(normalize_webhook(json!({"hello":"world"})).is_err());
    }
}

#[cfg(test)]
mod adapter_tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-webhook-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ddtv_payload(cmd: &str, listener: &str, videos: &[&str], start: Option<Value>) -> Value {
        let mut down = serde_json::Map::new();
        down.insert("LiveChatListener".into(), json!({"File": listener}));
        down.insert("DownloadFileList".into(), json!({"VideoFile": videos, "DanmuFile": []}));
        if let Some(start) = start {
            down.insert("StartTime".into(), start);
        }
        json!({
            "cmd": cmd,
            "code": 40105,
            "message": "录制结束",
            "data": {
                "RoomId": 5440,
                "Name": "测试主播",
                "Title": {"Value": "DDTV 标题"},
                "DownInfo": Value::Object(down),
            }
        })
    }

    #[test]
    fn ddtv_recording_end_picks_last_matching_video_and_synthesizes_pair() {
        let rec = temp_dir("ddtv-end");
        // The listener differs from the list in case and separators; one entry
        // is a prefix-collision trap placed after the real last match.
        let listener = r"c:/ddtv/录播/5440/2026-12-26_12-00-00_original_fix";
        let unrelated = r"C:\DDTV\录播\9999\2026-12-26_12-00-00_original_fix.mp4";
        let first_match = r"C:\DDTV\录播\5440\2026-12-26_12-00-00_original_fix.flv";
        let last_match = r"C:\DDTV\录播\5440\2026-12-26_12-00-00_original_fix_2.mp4";
        let wrong_prefix = r"C:\DDTV\录播\5440\2026-12-26_12-00-00_original_fixabc.mp4";
        let payload = ddtv_payload(
            "RecordingEnd",
            listener,
            &[unrelated, first_match, last_match, wrong_prefix],
            Some(json!("2026-12-26T12:00:00+08:00")),
        );
        let batch = normalize_ddtv_webhook(payload.clone(), &rec).unwrap();
        assert!(batch.notice.is_none());
        assert_eq!(batch.events.len(), 2);
        let opening = &batch.events[0];
        let closing = &batch.events[1];
        assert_eq!(opening.event_type, "FileOpening");
        assert_eq!(closing.event_type, "FileClosed");
        assert_eq!(opening.raw_type, "RecordingEnd");
        assert_eq!(closing.raw_type, "RecordingEnd");
        assert_ne!(opening.id, closing.id);
        assert!(opening.id.starts_with("ddtv-") && closing.id.starts_with("ddtv-"));
        assert_eq!(opening.room_id, Some(5440));
        assert_eq!(opening.room_name, "测试主播");
        assert_eq!(opening.title, "DDTV 标题");
        assert_eq!(closing.room_name, "测试主播");
        assert_eq!(closing.title, "DDTV 标题");
        assert_eq!(opening.absolute_path.as_deref(), Some(last_match), "last matching VideoFile entry wins");
        assert_eq!(closing.absolute_path.as_deref(), Some(last_match));
        assert_eq!(opening.relative_path.as_deref(), Some(last_match), "outside records_dir keeps the reported path");
        assert_eq!(opening.session_id, closing.session_id);
        let expected_start = DateTime::parse_from_rfc3339("2026-12-26T12:00:00+08:00")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(opening.occurred_at, Some(expected_start));
        assert_eq!(closing.occurred_at, Some(closing.received_at));
        assert_eq!(opening.received_at, closing.received_at);
        assert_eq!(opening.raw, payload);
        assert_eq!(closing.raw, payload);
        // Identical redelivery yields the same pair of ids.
        let again = normalize_ddtv_webhook(payload, &rec).unwrap();
        assert_eq!(again.events[0].id, opening.id);
        assert_eq!(again.events[1].id, closing.id);
        // Without the later segment the earlier matching entry is selected.
        let earlier = ddtv_payload("RecordingEnd", listener, &[unrelated, first_match], None);
        let earlier = normalize_ddtv_webhook(earlier, &rec).unwrap();
        assert_eq!(earlier.events[0].absolute_path.as_deref(), Some(first_match));
        let _ = std::fs::remove_dir_all(&rec);
    }

    #[test]
    fn ddtv_start_recording_without_a_file_is_pending_and_errors_are_specific() {
        let rec = temp_dir("ddtv-pending");
        let listener = r"C:\DDTV\room\seg";
        // StartRecording before a concrete file exists: valid no-op notice.
        let pending = ddtv_payload("StartRecording", listener, &[r"C:\DDTV\room\other.mp4"], None);
        let batch = normalize_ddtv_webhook(pending, &rec).unwrap();
        assert!(batch.events.is_empty());
        let notice = batch.notice.expect("pending StartRecording must explain itself");
        assert!(notice.contains("StartRecording") && notice.contains("忽略"), "{notice}");
        // StartRecording without any DownInfo at all is also a no-op.
        let batch = normalize_ddtv_webhook(json!({"cmd": "StartRecording", "data": {"RoomId": 5440}}), &rec).unwrap();
        assert!(batch.events.is_empty() && batch.notice.is_some());
        // RecordingEnd must not fabricate a file from an unresolved payload.
        let unresolved = ddtv_payload("RecordingEnd", listener, &[r"C:\DDTV\room\other.mp4"], None);
        let err = normalize_ddtv_webhook(unresolved, &rec).unwrap_err();
        assert!(err.contains("未能在") && err.contains("LiveChatListener.File"), "{err}");
        // Reference contains-matching must not accept a prefix collision ("a" vs "abc").
        let prefix_collision = ddtv_payload("RecordingEnd", r"C:\DDTV\room\a", &[r"C:\DDTV\room\abc.mp4"], None);
        let err = normalize_ddtv_webhook(prefix_collision, &rec).unwrap_err();
        assert!(err.contains("未能在"), "{err}");
        let prefix_pending = ddtv_payload("StartRecording", r"C:\DDTV\room\a", &[r"C:\DDTV\room\abc.mp4"], None);
        assert!(normalize_ddtv_webhook(prefix_pending, &rec).unwrap().events.is_empty());
        // A resolved StartRecording is handled like the reference: it emits a
        // pair, with ids distinct from RecordingEnd for the same file. A
        // numeric Unix StartTime is honored.
        let start = ddtv_payload(
            "StartRecording",
            listener,
            &[r"C:\DDTV\room\seg_fix.mp4"],
            Some(json!(1_800_000_000_i64)),
        );
        let start_batch = normalize_ddtv_webhook(start.clone(), &rec).unwrap();
        assert_eq!(start_batch.events.len(), 2);
        assert_eq!(
            start_batch.events[0].occurred_at,
            Some(DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap())
        );
        assert_ne!(start_batch.events[0].id, start_batch.events[1].id);
        let mut end = start.clone();
        end["cmd"] = json!("RecordingEnd");
        let end_batch = normalize_ddtv_webhook(end, &rec).unwrap();
        assert_ne!(start_batch.events[0].id, end_batch.events[0].id, "cmd is part of the id");
        assert_ne!(start_batch.events[1].id, end_batch.events[1].id);
        let mut later = start;
        later["data"]["DownInfo"]["StartTime"] = json!(1_800_000_060_i64);
        let later = normalize_ddtv_webhook(later, &rec).unwrap();
        assert_ne!(start_batch.events[0].id, later.events[0].id, "a different StartTime is a distinct event");
        // Structural type errors stay errors even for StartRecording.
        let mut typed = ddtv_payload("StartRecording", listener, &[r"C:\DDTV\room\seg_fix.mp4"], None);
        typed["data"]["DownInfo"]["DownloadFileList"]["VideoFile"] = json!(r"C:\DDTV\room\seg_fix.mp4");
        let err = normalize_ddtv_webhook(typed, &rec).unwrap_err();
        assert!(err.contains("VideoFile") && err.contains("字符串数组"), "{err}");
        let mut non_string_entry = ddtv_payload("StartRecording", listener, &[r"C:\DDTV\room\seg_fix.mp4"], None);
        non_string_entry["data"]["DownInfo"]["DownloadFileList"]["VideoFile"] = json!([123]);
        let err = normalize_ddtv_webhook(non_string_entry, &rec).unwrap_err();
        assert!(err.contains("第 1 项"), "{err}");
        // Missing / wrong command and data shape.
        assert!(normalize_ddtv_webhook(json!({"data": {}}), &rec).unwrap_err().contains("cmd"));
        assert!(normalize_ddtv_webhook(json!({"cmd": 5, "data": {}}), &rec).unwrap_err().contains("cmd"));
        assert!(normalize_ddtv_webhook(json!({"cmd": "StartRecording"}), &rec).unwrap_err().contains("data"));
        let err = normalize_ddtv_webhook(json!({"cmd": "StartLiveEvent", "data": {}}), &rec).unwrap_err();
        assert!(err.contains("RecordingEnd"), "{err}");
        let mut no_room = ddtv_payload("RecordingEnd", listener, &[r"C:\DDTV\room\seg_fix.mp4"], None);
        no_room["data"]["RoomId"] = json!(0);
        assert!(normalize_ddtv_webhook(no_room, &rec).unwrap_err().contains("RoomId"));
        let mut no_listener = ddtv_payload("RecordingEnd", listener, &[r"C:\DDTV\room\seg_fix.mp4"], None);
        no_listener["data"]["DownInfo"]["LiveChatListener"] = Value::Null;
        assert!(normalize_ddtv_webhook(no_listener, &rec).unwrap_err().contains("LiveChatListener"));
        let mut blank_listener = ddtv_payload("RecordingEnd", "   ", &[r"C:\DDTV\room\seg_fix.mp4"], None);
        blank_listener["data"]["DownInfo"]["LiveChatListener"]["File"] = json!("   ");
        assert!(normalize_ddtv_webhook(blank_listener, &rec).unwrap_err().contains("为空"));
        let mut bad_title = ddtv_payload("RecordingEnd", listener, &[r"C:\DDTV\room\seg_fix.mp4"], None);
        bad_title["data"]["Title"] = json!({"Value": 5});
        assert!(normalize_ddtv_webhook(bad_title, &rec).unwrap_err().contains("Title"));
        // An unparseable StartTime falls back to the receive time instead of failing.
        let mut bad_start = ddtv_payload("RecordingEnd", listener, &[r"C:\DDTV\room\seg_fix.mp4"], None);
        bad_start["data"]["DownInfo"]["StartTime"] = json!("not-a-time");
        let batch = normalize_ddtv_webhook(bad_start, &rec).unwrap();
        assert_eq!(batch.events[0].occurred_at, Some(batch.events[0].received_at));
        let _ = std::fs::remove_dir_all(&rec);
    }

    #[test]
    fn ddtv_opening_time_prefers_payload_then_file_creation_then_receive_time() {
        let dir = temp_dir("ddtv-times");
        let video = dir.join("room").join("seg_fix.mp4");
        std::fs::create_dir_all(video.parent().unwrap()).unwrap();
        std::fs::write(&video, b"media").unwrap();
        let video_text = video.to_string_lossy().into_owned();
        let listener = video_text.strip_suffix(".mp4").unwrap().to_string();
        let payload = ddtv_payload("RecordingEnd", &listener, &[&video_text], None);
        let batch = normalize_ddtv_webhook(payload, &dir).unwrap();
        let opening = &batch.events[0];
        let created = std::fs::metadata(&video).unwrap().created().ok().map(DateTime::<Utc>::from);
        match created {
            Some(created) => assert_eq!(opening.occurred_at, Some(created), "existing file: opening uses its creation time"),
            None => assert_eq!(
                opening.occurred_at,
                Some(opening.received_at),
                "no creation time: opening uses receive time"
            ),
        }
        assert_eq!(opening.relative_path.as_deref(), Some("room/seg_fix.mp4"));
        assert_eq!(opening.absolute_path.as_deref(), Some(video_text.as_str()));
        assert_eq!(batch.events[1].occurred_at, Some(batch.events[1].received_at));
        // Missing file and no StartTime: opening falls back to receive time.
        let missing = dir.join("room").join("missing").join("seg_fix.mp4");
        let missing_text = missing.to_string_lossy().into_owned();
        let listener = missing_text.strip_suffix(".mp4").unwrap().to_string();
        let payload = ddtv_payload("RecordingEnd", &listener, &[&missing_text], None);
        let batch = normalize_ddtv_webhook(payload, &dir).unwrap();
        assert_eq!(batch.events[0].occurred_at, Some(batch.events[0].received_at));
        // UNC paths are never probed (that would touch a network share on the WebHook thread).
        assert_eq!(file_creation_time(Path::new(r"\\server\share\seg.mp4")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oneliverec_completion_synthesizes_pair_with_optional_metadata() {
        let dir = temp_dir("oneliverec");
        let video = dir.join("out").join("record.mp4");
        std::fs::create_dir_all(video.parent().unwrap()).unwrap();
        std::fs::write(&video, b"media").unwrap();
        let video_text = video.to_string_lossy().into_owned();
        let ts = "2026-12-26T12:05:00Z";
        let payload = json!({
            "id": "onelive-event-1", "ts": ts, "type": "video_transmux_finish",
            "title": "顶层标题", "username": "顶层主播",
            "data": {"platform": "bilibili", "channel": "6000", "input": "rtmp://example.invalid/live", "output": video_text}
        });
        let batch = normalize_oneliverec_webhook(payload.clone(), &dir).unwrap();
        assert!(batch.notice.is_none());
        assert_eq!(batch.events.len(), 2);
        let opening = &batch.events[0];
        let closing = &batch.events[1];
        assert_eq!(opening.event_type, "FileOpening");
        assert_eq!(closing.event_type, "FileClosed");
        assert_eq!(opening.raw_type, "video_transmux_finish");
        assert_eq!(closing.raw_type, "video_transmux_finish");
        assert_ne!(opening.id, closing.id);
        assert!(opening.id.starts_with("oneliverec-"));
        assert_eq!(opening.room_id, Some(6000));
        assert_eq!(closing.room_id, Some(6000));
        assert_eq!(opening.title, "顶层标题");
        assert_eq!(opening.room_name, "顶层主播");
        assert_eq!(opening.relative_path.as_deref(), Some("out/record.mp4"));
        assert_eq!(opening.absolute_path.as_deref(), Some(video_text.as_str()));
        assert_eq!(opening.session_id, closing.session_id);
        assert_eq!(
            closing.occurred_at,
            Some(DateTime::parse_from_rfc3339(ts).unwrap().with_timezone(&Utc))
        );
        let created = std::fs::metadata(&video).unwrap().created().ok().map(DateTime::<Utc>::from);
        match created {
            Some(created) => assert_eq!(opening.occurred_at, Some(created)),
            None => assert_eq!(opening.occurred_at, Some(opening.received_at)),
        }
        assert_eq!(opening.received_at, closing.received_at);
        assert_eq!(opening.raw, payload);
        assert_eq!(closing.raw, payload);
        let again = normalize_oneliverec_webhook(payload, &dir).unwrap();
        assert_eq!(again.events[0].id, opening.id);
        assert_eq!(again.events[1].id, closing.id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oneliverec_defaults_retries_and_validation_errors() {
        let dir = temp_dir("oneliverec-errors");
        let output = dir.join("missing").join("record.mp4");
        let output_text = output.to_string_lossy().into_owned();
        // No title/username/channel/ts and a missing local file: valid pair with
        // empty metadata, room-less, receive time for both ends.
        let minimal = json!({"type": "video_transmux_finish", "data": {"output": output_text}});
        let batch = normalize_oneliverec_webhook(minimal.clone(), &dir).unwrap();
        assert_eq!(batch.events.len(), 2);
        let opening = &batch.events[0];
        let closing = &batch.events[1];
        assert_eq!(opening.title, "");
        assert_eq!(opening.room_name, "");
        assert_eq!(opening.room_id, None);
        assert_eq!(closing.room_id, None);
        assert_eq!(opening.occurred_at, Some(opening.received_at));
        assert_eq!(closing.occurred_at, Some(closing.received_at));
        let again = normalize_oneliverec_webhook(minimal, &dir).unwrap();
        assert_eq!(again.events[0].id, opening.id);
        assert_eq!(again.events[1].id, closing.id);
        // A non-numeric channel (e.g. another platform) is accepted room-less.
        let non_numeric = json!({
            "type": "video_transmux_finish",
            "data": {"platform": "youtube", "channel": "some-channel/id", "output": output_text, "title": "数据层标题", "username": "数据层主播"}
        });
        let batch = normalize_oneliverec_webhook(non_numeric, &dir).unwrap();
        assert_eq!(batch.events[0].room_id, None);
        assert_eq!(batch.events[0].title, "数据层标题");
        assert_eq!(batch.events[0].room_name, "数据层主播");
        // Different files, timestamps, provider ids or event kinds never reuse an id.
        let base = json!({
            "id": "e1", "ts": "2026-12-26T12:05:00Z", "type": "video_transmux_finish",
            "data": {"platform": "bilibili", "channel": "6000", "input": "in", "output": output_text}
        });
        let first = normalize_oneliverec_webhook(base.clone(), &dir).unwrap();
        let mut changed = base.clone();
        changed["data"]["output"] = json!(dir.join("missing").join("other.mp4").to_string_lossy());
        assert_ne!(normalize_oneliverec_webhook(changed, &dir).unwrap().events[0].id, first.events[0].id);
        let mut changed = base.clone();
        changed["ts"] = json!("2026-12-26T12:06:00Z");
        assert_ne!(normalize_oneliverec_webhook(changed, &dir).unwrap().events[1].id, first.events[1].id);
        let mut changed = base.clone();
        changed["id"] = json!("e2");
        assert_ne!(normalize_oneliverec_webhook(changed, &dir).unwrap().events[0].id, first.events[0].id);
        assert_ne!(first.events[0].id, first.events[1].id);
        // `ts` may be Unix milliseconds; unparseable `ts` falls back to receive time.
        let mut millis = base.clone();
        millis["ts"] = json!(1_800_000_000_000_i64);
        let parsed = normalize_oneliverec_webhook(millis, &dir).unwrap();
        assert_eq!(
            parsed.events[1].occurred_at,
            Some(DateTime::<Utc>::from_timestamp(1_800_000_000, 0).unwrap())
        );
        let mut bad_ts = base.clone();
        bad_ts["ts"] = json!("not-a-time");
        let parsed = normalize_oneliverec_webhook(bad_ts, &dir).unwrap();
        assert_eq!(parsed.events[1].occurred_at, Some(parsed.events[1].received_at));
        // Validation errors are explicit.
        let cases: Vec<(Value, &str)> = vec![
            (json!({"data": {"output": output_text}}), "type"),
            (json!({"type": 7, "data": {"output": output_text}}), "type"),
            (json!({"type": "video_transmux_start", "data": {"output": output_text}}), "video_transmux_finish"),
            (json!({"type": "video_transmux_finish"}), "data"),
            (json!({"type": "video_transmux_finish", "data": {}}), "data.output"),
            (json!({"type": "video_transmux_finish", "data": {"output": "  "}}), "data.output"),
            (json!({"type": "video_transmux_finish", "data": {"output": 5}}), "data.output"),
            (json!({"type": "video_transmux_finish", "data": {"output": output_text, "channel": {"x": 1}}}), "data.channel"),
            (json!({"type": "video_transmux_finish", "data": {"output": output_text, "title": 9}}), "title"),
        ];
        for (bad, needle) in cases {
            let err = normalize_oneliverec_webhook(bad.clone(), &dir).unwrap_err();
            assert!(err.contains(needle), "error for {bad} should mention {needle}: {err}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
