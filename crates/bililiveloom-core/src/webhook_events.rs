//! Normalise both BililiveRecorder v3 envelopes and legacy v2 WebHook payloads.

use crate::models::{WebhookEvent, now};
use chrono::{DateTime, Utc};
use serde_json::Value;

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
