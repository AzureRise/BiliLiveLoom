//! Rule matching and action planning for BililiveRecorder WebHook events.

use crate::fsutil::unique_path;
use crate::models::{
    AudioCodec, AutomationRule, BurnSpec, DanmakuOptions, EncodeOptions, Encoder, LiveStore,
    RuleAction, Settings, SyncSpec, TaskSpec, TranscodeSpec, UploadSpec, WebhookEvent,
    extension_lower,
};
use serde_json::Value;
use std::path::Component;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum RuleEffect {
    Task(TaskSpec),
    Notify { title: String, body: String },
}

pub fn render_template(template: &str, event: &WebhookEvent, file: Option<&Path>) -> String {
    let file_path = file.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let file_name = file
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = file
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    // Upstream upload-title variables use double braces ({{title}}, {{user}},
    // {{roomId}}, {{now}}, date parts and {{filename}}). The original
    // automation single-brace variables remain supported. Do a single pass so
    // values containing braces are never expanded recursively.
    let when = event.occurred_at.unwrap_or(event.received_at).with_timezone(&chrono::Local);
    let replacements: Vec<(&str, String)> = vec![
        ("{{title}}", event.title.clone()),
        ("{{user}}", event.room_name.clone()),
        ("{{roomId}}", event.room_id.map(|r| r.to_string()).unwrap_or_default()),
        ("{{now}}", when.format("%Y.%m.%d").to_string()),
        ("{{yyyy}}", when.format("%Y").to_string()),
        ("{{MM}}", when.format("%m").to_string()),
        ("{{dd}}", when.format("%d").to_string()),
        ("{{HH}}", when.format("%H").to_string()),
        ("{{mm}}", when.format("%M").to_string()),
        ("{{ss}}", when.format("%S").to_string()),
        ("{{filename}}", file_name.clone()),
        ("{title}", event.title.clone()),
        ("{room_id}", event.room_id.map(|r| r.to_string()).unwrap_or_default()),
        ("{room_name}", event.room_name.clone()),
        ("{file}", file_path.clone()),
        ("{file_name}", file_name.clone()),
        ("{stem}", stem),
        ("{relative_path}", event.relative_path.clone().unwrap_or_default()),
        ("{time}", chrono::Utc::now().to_rfc3339()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    'scan: while !rest.is_empty() {
        // Consume an entire {{...}} token first. An unsupported double-brace
        // variable stays literal instead of falling through and partially
        // matching an old single-brace token (e.g. {{stem}} -> {a}).
        if rest.starts_with("{{") {
            if let Some(close) = rest[2..].find("}}") {
                let token_len = 2 + close + 2;
                let token = &rest[..token_len];
                if let Some((_, value)) = replacements.iter().find(|(name, _)| *name == token) {
                    out.push_str(value);
                } else {
                    out.push_str(token);
                }
                rest = &rest[token_len..];
                continue 'scan;
            }
        }
        for (token, value) in &replacements {
            if token.starts_with("{{") {
                continue;
            }
            if rest.starts_with(token) {
                out.push_str(value);
                rest = &rest[token.len()..];
                continue 'scan;
            }
        }
        let ch = rest.chars().next().expect("non-empty rest");
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

/// Find the recording file on disk. Relative paths are resolved under the
/// recorder workspace (records_dir), never under an arbitrary current directory.
pub fn event_file_path(event: &WebhookEvent, records_dir: &Path) -> Option<PathBuf> {
    event_file_path_with_policy(event, records_dir, false)
}

/// Same as `event_file_path`, but custom/blrec events may opt in (via Settings)
/// to absolute files outside the recorder workspace. Paths with `..` are
/// always rejected, and inside-workspace paths are accepted regardless.
pub fn event_file_path_with_policy(event: &WebhookEvent, records_dir: &Path, allow_external: bool) -> Option<PathBuf> {
    // In-process FFmpeg events may come from a room-specific recording root.
    // That root is set by our own emitter (never by an external payload); use
    // it as the base for this event so an override outside the global records
    // directory remains usable. External events leave it empty.
    let event_root = event
        .records_root
        .as_deref()
        .filter(|root| !root.trim().is_empty())
        .map(PathBuf::from);
    let root = event_root.as_deref().unwrap_or(records_dir);
    // WebHook payloads are untrusted input. A relative path must stay inside
    // the configured recorder workspace: no absolute/root/prefix components and
    // no `..` traversal. This blocks a forged event from turning an automation
    // rule into a read/transform primitive for arbitrary files.
    fn safe_relative(rel: &str) -> Option<PathBuf> {
        let p = PathBuf::from(rel);
        if rel.trim().is_empty() || p.is_absolute() {
            return None;
        }
        if p.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
            return None;
        }
        Some(p)
    }
    if let Some(abs) = event.absolute_path.as_deref().filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(abs);
        if !p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
            return None;
        }
        let inside = p.strip_prefix(root).is_ok() || p.strip_prefix(records_dir).is_ok();
        return (inside || allow_external).then_some(p);
    }
    if let Some(rel) = event.relative_path.as_deref().filter(|s| !s.trim().is_empty()) {
        return safe_relative(rel).map(|p| root.join(p));
    }
    for key in ["FullPath", "fullPath", "full_path", "FilePath", "filePath", "Path"] {
        if let Some(value) = event.raw.get("data").and_then(|d| d.get(key)).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                let p = PathBuf::from(value);
                if p.is_absolute() {
                    // A full path from a WebHook is only accepted when it is
                    // lexically inside the recorder workspace.
                    if (p.strip_prefix(root).is_ok() || p.strip_prefix(records_dir).is_ok())
                        && p.components().all(|c| !matches!(c, Component::ParentDir))
                    {
                        return Some(p);
                    }
                    return None;
                }
                return safe_relative(value).map(|p| root.join(p));
            }
        }
    }
    None
}

pub fn rule_matches(rule: &AutomationRule, event: &WebhookEvent) -> bool {
    if !rule.enabled {
        return false;
    }
    if !rule.event_type.trim().is_empty()
        && rule.event_type != event.event_type
        && rule.event_type != event.raw_type
    {
        return false;
    }
    if let Some(room) = rule.room_id {
        if event.room_id != Some(room) {
            return false;
        }
    }
    let contains = rule.title_contains.trim();
    if !contains.is_empty() && !event.title.to_lowercase().contains(&contains.to_lowercase()) {
        return false;
    }
    true
}

fn non_copy_encode(settings: &Settings) -> EncodeOptions {
    let mut encode = settings.default_encode.clone();
    if encode.encoder.is_copy() {
        encode = EncodeOptions::default();
    }
    encode.encoder = if encode.encoder == Encoder::Copy { Encoder::H264 } else { encode.encoder };
    encode
}

fn resolve_output(settings: &Settings, input: &Path, suffix: &str, extension: &str) -> PathBuf {
    let stem = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "recording".into());
    unique_path(&Path::new(&settings.output_dir).join(format!("{stem}{suffix}.{extension}")))
}

fn find_subtitle(video: &Path) -> Option<PathBuf> {
    let parent = video.parent()?;
    let stem = video.file_stem()?.to_string_lossy().into_owned();
    ["xml", "ass", "ssa", "srt"].iter().find_map(|ext| {
        let candidate = parent.join(format!("{stem}.{ext}"));
        // Prefer the exact-case filename, but tolerate case-insensitive Windows names.
        candidate.is_file().then_some(candidate)
    })
}

fn require_file(file: Option<PathBuf>, what: &str) -> Result<PathBuf, String> {
    let Some(path) = file else {
        return Err(format!("无法为规则动作确定{what}：事件没有文件路径"));
    };
    if !path.is_file() {
        return Err(format!("规则动作需要的{what}不存在：{}", path.display()));
    }
    Ok(path)
}

/// Evaluate and plan an already-matched rule. Filesystem changes are limited to
/// reading metadata; tasks are added by the caller.
pub fn plan_action(
    rule: &AutomationRule,
    event: &WebhookEvent,
    settings: &Settings,
    records_dir: &Path,
) -> Result<RuleEffect, String> {
    let file = if rule.action.needs_file() {
        Some(require_file(event_file_path_with_policy(event, records_dir, settings.webhook_allow_external_files), "录制文件")?)
    } else {
        event_file_path_with_policy(event, records_dir, settings.webhook_allow_external_files)
    };
    match &rule.action {
        RuleAction::Transcode { encode } => {
            let video = file.ok_or_else(|| "缺少录制文件路径".to_string())?;
            let output = resolve_output(settings, &video, "-转码", "mp4");
            let mut encode = encode.clone();
            if encode.encoder.is_copy() && encode.audio != AudioCodec::Copy {
                encode.audio = AudioCodec::Copy;
            }
            Ok(RuleEffect::Task(TaskSpec::Transcode(TranscodeSpec {
                input: video.to_string_lossy().into_owned(),
                output: output.to_string_lossy().into_owned(),
                encode,
                trim_start: 0.0,
                trim_duration: None,
                overwrite: false,
            })))
        }
        RuleAction::Burn { danmaku, encode } => {
            let video = file.ok_or_else(|| "缺少录制文件路径".to_string())?;
            let subtitle = find_subtitle(&video).ok_or_else(|| {
                format!("找不到与录制文件同名的 XML/ASS/SRT 弹幕或字幕：{}", video.display())
            })?;
            let output = resolve_output(settings, &video, "-弹幕压制", "mp4");
            let mut encode = encode.clone();
            if encode.encoder.is_copy() {
                let fallback = non_copy_encode(settings);
                encode = EncodeOptions {
                    encoder: fallback.encoder,
                    preset: fallback.preset,
                    ..fallback
                };
            }
            let options = if *danmaku == DanmakuOptions::default() {
                settings.default_danmaku.clone()
            } else {
                danmaku.clone()
            };
            let is_xml = extension_lower(&subtitle.to_string_lossy()) == "xml";
            Ok(RuleEffect::Task(TaskSpec::Burn(BurnSpec {
                input: video.to_string_lossy().into_owned(),
                subtitle: subtitle.to_string_lossy().into_owned(),
                output: output.to_string_lossy().into_owned(),
                encode,
                danmaku: if is_xml { options } else { DanmakuOptions::default() },
                subtitle_offset_seconds: 0.0,
                trim_start: 0.0,
                trim_duration: None,
                fonts_dir: String::new(),
                overwrite: false,
            
                hot_progress_overlay: None,})))
        }
        RuleAction::Sync { destination, recursive, conflict } => {
            let video = file.ok_or_else(|| "缺少录制文件路径".to_string())?;
            let external = event
                .absolute_path
                .as_deref()
                .map(Path::new)
                .is_some_and(|p| p.is_absolute() && p.strip_prefix(records_dir).is_err());
            // The external-path opt-in only allows operating on the event's
            // single named file. Never turn that into a recursive sync of its
            // whole parent directory (which could be Documents or a drive root).
            let (source, recursive) = if external {
                (video.clone(), false)
            } else {
                (video.parent().unwrap_or(records_dir).to_path_buf(), *recursive)
            };
            if destination.trim().is_empty() {
                return Err("同步规则未设置目标目录".into());
            }
            Ok(RuleEffect::Task(TaskSpec::Sync(SyncSpec {
                source: source.to_string_lossy().into_owned(),
                destination: destination.trim().to_string(),
                recursive,
                conflict: *conflict,
            })))
        }
        RuleAction::Upload {
            title_template,
            tid,
            tags,
            copyright,
            source,
            account,
            account_id,
        } => {
            let video = file.ok_or_else(|| "缺少录制文件路径".to_string())?;
            let mut title = render_template(title_template, event, Some(&video)).trim().to_string();
            if title.is_empty() {
                title = if event.title.trim().is_empty() {
                    video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "录播".into())
                } else {
                    event.title.trim().to_string()
                };
            }
            if title.chars().count() > 80 {
                title = title.chars().take(80).collect();
            }
            let file_name = video.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            Ok(RuleEffect::Task(TaskSpec::Upload(UploadSpec {
                files: vec![video.to_string_lossy().into_owned()],
                title,
                desc: format!("由 BiliLiveLoom 自动投稿。\n录制文件：{file_name}"),
                tags: if tags.trim().is_empty() { settings.default_upload.tags.clone() } else { tags.clone() },
                tid: if *tid == 0 { settings.default_upload.tid } else { *tid },
                copyright: *copyright,
                source: source.clone(),
                cover: String::new(),
                account_id: account_id.clone(),
                account: account.clone(),
                submit: if settings.default_upload.submit.is_empty() { "app".into() } else { settings.default_upload.submit.clone() },
                dynamic: String::new(),
                no_reprint: false,
                only_self: false,
                dtime: 0,
                append_to: String::new(),
                append_only: false,
                line: String::new(),
                limit: 3,
            })))
        }
        RuleAction::Notify { title_template, body_template } => Ok(RuleEffect::Notify {
            title: render_template(title_template, event, file.as_deref()),
            body: render_template(body_template, event, file.as_deref()),
        }),
    }
}

impl RuleAction {
    pub fn needs_file(&self) -> bool {
        !matches!(self, RuleAction::Notify { .. })
    }
}

/// Rebuild session/file history from an accepted event. Pure with respect to
/// disk; mutates only the supplied store.
pub fn apply_event_to_live_store(store: &mut LiveStore, event: &WebhookEvent, records_dir: &Path) {
    use crate::models::{LiveSession, RecordedFile};
    let room_id = event.room_id.unwrap_or(0);
    if room_id == 0 && event.event_type != "FileClosed" {
        return;
    }
    if event.event_type == "StreamEnded" {
        for session in store
            .sessions
            .iter_mut()
            .filter(|s| s.room_id == room_id && s.active)
        {
            session.active = false;
            session.ended_at = event.occurred_at.or(Some(event.received_at));
            session.updated_at = event.received_at;
            for file in &mut session.files {
                if file.status == "recording" {
                    file.status = "closed".into();
                    file.closed_at.get_or_insert(event.received_at);
                }
            }
        }
        return;
    }
    let session_key = event
        .session_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("room-{room_id}-{}", session_day(event)));
    let now = event.received_at;
    let existing_index = store.sessions.iter().position(|s| s.id == session_key);
    let idx = match existing_index {
        Some(i) => i,
        None => {
            // A new session for the same room closes any stale active session.
            for s in store.sessions.iter_mut().filter(|s| s.room_id == room_id && s.active) {
                s.active = false;
                s.ended_at.get_or_insert(event.occurred_at.unwrap_or(now));
                s.updated_at = now;
            }
            store.sessions.push(LiveSession {
                id: session_key.clone(),
                room_id,
                room_name: if event.room_name.trim().is_empty() { format!("直播间 {room_id}") } else { event.room_name.clone() },
                title: event.title.clone(),
                started_at: event.occurred_at.or(Some(now)),
                ended_at: None,
                files: Vec::new(),
                active: true,
                updated_at: now,
            });
            store.sessions.len() - 1
        }
    };
    let session = &mut store.sessions[idx];
    if !event.room_name.trim().is_empty() {
        session.room_name = event.room_name.clone();
    }
    if !event.title.trim().is_empty() {
        session.title = event.title.clone();
    }
    session.updated_at = now;
    match event.event_type.as_str() {
        "SessionStarted" | "StreamStarted" => {
            session.active = true;
            session.started_at = session.started_at.or(event.occurred_at).or(Some(now));
            session.ended_at = None;
        }
        "SessionEnded" => {
            session.active = false;
            session.ended_at = event.occurred_at.or(Some(now));
            for f in &mut session.files {
                if f.status == "recording" {
                    f.status = "closed".into();
                    f.closed_at.get_or_insert(now);
                }
            }
        }
        "FileOpening" | "FileClosed" | "recording.failed" | "recording.stalled" => {
            if let Some(relative) = event.relative_path.clone() {
                let full = event_file_path(event, records_dir)
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| relative.clone());
                let status = match event.event_type.as_str() {
                    "FileClosed" => "closed",
                    "recording.failed" => "failed",
                    _ => "recording",
                };
                if let Some(file) = session.files.iter_mut().find(|f| f.relative_path == relative) {
                    file.status = status.into();
                    if let Some(size) = event.file_size {
                        file.size_bytes = size;
                    }
                    if let Some(duration) = event.duration_seconds {
                        file.duration_seconds = Some(duration);
                    }
                    if event.event_type == "FileClosed" || event.event_type == "recording.failed" {
                        file.closed_at = event.occurred_at.or(Some(now));
                    }
                } else {
                    session.files.push(RecordedFile {
                        relative_path: relative,
                        full_path: full.clone(),
                        size_bytes: event.file_size.unwrap_or(0),
                        duration_seconds: event.duration_seconds,
                        opened_at: if event.event_type == "FileOpening" { event.occurred_at.or(Some(now)) } else { None },
                        closed_at: if matches!(event.event_type.as_str(), "FileClosed" | "recording.failed") { event.occurred_at.or(Some(now)) } else { None },
                        status: status.into(),
                    });
                }
            }
        }
        _ => {}
    }
}

fn session_day(event: &WebhookEvent) -> String {
    event
        .occurred_at
        .unwrap_or(event.received_at)
        .format("%Y%m%d")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{RuleAction, SyncConflict};
    use chrono::Utc;
    use serde_json::json;

    fn event(relative: &str) -> WebhookEvent {
        WebhookEvent {
            id: "evt-1".into(),
            event_type: "FileClosed".into(),
            raw_type: "recording.output.closed".into(),
            occurred_at: Some(Utc::now()),
            received_at: Utc::now(),
            room_id: Some(5440),
            room_name: "测试主播".into(),
            title: "晚安电台".into(),
            session_id: Some("sess-1".into()),
            relative_path: Some(relative.into()),
            absolute_path: None,
            records_root: None,
            file_size: Some(1234),
            duration_seconds: Some(20.0),
            raw: json!({"type":"recording.output.closed","data":{"RelativePath":relative}}),
        }
    }

    #[test]
    fn internal_event_records_root_keeps_room_specific_outputs_accessible() {
        let global = temp("records-global");
        let room_root = temp("records-room");
        let relative = "5440/night.flv";
        let mut ev = event(relative);
        ev.records_root = Some(room_root.to_string_lossy().into_owned());
        assert_eq!(
            event_file_path_with_policy(&ev, &global, false),
            Some(room_root.join(relative)),
            "trusted room root must drive relative path resolution"
        );
        let absolute = room_root.join("5440").join("absolute.flv");
        ev.relative_path = None;
        ev.absolute_path = Some(absolute.to_string_lossy().into_owned());
        assert_eq!(
            event_file_path_with_policy(&ev, &global, false),
            Some(absolute),
            "an internal event may target the room's own root outside the global directory"
        );
        ev.records_root = None;
        assert!(
            event_file_path_with_policy(&ev, &global, false).is_none(),
            "the same external path stays rejected without the trusted root"
        );
        let _ = std::fs::remove_dir_all(global);
        let _ = std::fs::remove_dir_all(room_root);
    }

    fn rule(action: RuleAction) -> AutomationRule {
        AutomationRule {
            id: "r1".into(),
            name: "结束自动处理".into(),
            enabled: true,
            event_type: "FileClosed".into(),
            room_id: None,
            title_contains: String::new(),
            action,
            created_at: Utc::now(),
        }
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-auto-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn template_and_filters_work() {
        let ev = event("5440/a.mp4");
        let rendered = render_template("{room_name} · {title} · {stem}", &ev, Some(Path::new("C:/rec/a.mp4")));
        assert_eq!(rendered, "测试主播 · 晚安电台 · a");
        let mut r = rule(RuleAction::Notify { title_template: "{title}".into(), body_template: "ok".into() });
        assert!(rule_matches(&r, &ev));
        r.title_contains = "不存在".into();
        assert!(!rule_matches(&r, &ev));
        r.title_contains.clear();
        r.room_id = Some(1);
        assert!(!rule_matches(&r, &ev));
        r.room_id = Some(5440);
        r.enabled = false;
        assert!(!rule_matches(&r, &ev));
    }

    #[test]
    fn transcode_rule_uses_unique_output_next_to_configured_output_dir() {
        let root = temp("transcode");
        let rec = root.join("recordings");
        std::fs::create_dir_all(&rec).unwrap();
        let video = rec.join("录播.mp4");
        std::fs::write(&video, b"video").unwrap();
        let settings = Settings::for_dir(&root);
        std::fs::create_dir_all(&settings.output_dir).unwrap();
        let ev = event("录播.mp4");
        let r = rule(RuleAction::Transcode { encode: EncodeOptions::default() });
        let RuleEffect::Task(TaskSpec::Transcode(spec)) = plan_action(&r, &ev, &settings, &rec).unwrap() else {
            panic!("expected transcode task");
        };
        assert!(spec.output.contains("录播-转码.mp4"));
        assert!(!spec.overwrite);
        assert!(spec.output.starts_with(&settings.output_dir));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn burn_rule_finds_matching_xml_and_never_uses_copy_encoder() {
        let root = temp("burn");
        let rec = root.join("recordings");
        std::fs::create_dir_all(&rec).unwrap();
        let video = rec.join("录播.mp4");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(rec.join("录播.xml"), b"<i/>").unwrap();
        let mut settings = Settings::for_dir(&root);
        settings.default_encode.encoder = Encoder::Copy;
        settings.default_encode.audio = AudioCodec::Copy;
        let ev = event("录播.mp4");
        let r = rule(RuleAction::Burn { danmaku: DanmakuOptions::default(), encode: EncodeOptions::default() });
        let RuleEffect::Task(TaskSpec::Burn(spec)) = plan_action(&r, &ev, &settings, &rec).unwrap() else {
            panic!("expected burn task");
        };
        assert!(spec.subtitle.ends_with("录播.xml"));
        assert!(!spec.encode.encoder.is_copy());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sync_rule_uses_recording_parent_and_upload_title_falls_back() {
        let root = temp("sync");
        let rec = root.join("recordings");
        std::fs::create_dir_all(&rec).unwrap();
        let video = rec.join("录播.mp4");
        std::fs::write(&video, b"video").unwrap();
        let settings = Settings::for_dir(&root);
        let ev = event("录播.mp4");
        let r = rule(RuleAction::Sync { destination: root.join("mirror").to_string_lossy().into(), recursive: true, conflict: SyncConflict::Skip });
        let RuleEffect::Task(TaskSpec::Sync(spec)) = plan_action(&r, &ev, &settings, &rec).unwrap() else {
            panic!("expected sync");
        };
        assert_eq!(Path::new(&spec.source), rec.as_path());
        let upload_rule = rule(RuleAction::Upload { title_template: "  ".into(), tid: 0, tags: String::new(), copyright: 1, source: String::new(), account: String::new(), account_id: String::new() });
        let RuleEffect::Task(TaskSpec::Upload(spec)) = plan_action(&upload_rule, &ev, &settings, &rec).unwrap() else {
            panic!("expected upload");
        };
        assert_eq!(spec.title, "晚安电台");
        assert_eq!(spec.tid, 171);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn events_aggregate_into_session_with_files_and_final_state() {
        let rec = Path::new("C:/rec");
        let mut store = LiveStore::default();
        let mut opening = event("5440/recording.mp4");
        opening.event_type = "FileOpening".into();
        opening.raw_type = "recording.output.opened".into();
        apply_event_to_live_store(&mut store, &opening, rec);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].files.len(), 1);
        assert_eq!(store.sessions[0].files[0].status, "recording");
        let mut closed = opening.clone();
        closed.event_type = "FileClosed".into();
        apply_event_to_live_store(&mut store, &closed, rec);
        assert_eq!(store.sessions[0].files.len(), 1);
        assert_eq!(store.sessions[0].files[0].status, "closed");
        assert_eq!(store.sessions[0].files[0].size_bytes, 1234);
        let mut ended = event("");
        ended.event_type = "StreamEnded".into();
        ended.relative_path = None;
        ended.session_id = None;
        apply_event_to_live_store(&mut store, &ended, rec);
        assert!(!store.sessions[0].active);
        assert!(store.sessions[0].ended_at.is_some());
    }

    #[test]
    fn webhook_relative_paths_cannot_escape_recorder_workspace() {
        let rec = Path::new("C:/rec");
        for bad in ["../secret.mp4", "5440/../../secret.mp4", "C:/Windows/win.ini", "/etc/passwd", ""] {
            let mut ev = event(bad);
            assert!(event_file_path(&ev, rec).is_none(), "path should be rejected: {bad}");
            ev.relative_path = Some("ok/inside.mp4".into());
            assert_eq!(event_file_path(&ev, rec).unwrap(), rec.join("ok/inside.mp4"));
        }
        let mut raw = event("");
        raw.relative_path = None;
        raw.raw = json!({"data": {"FullPath": "D:/outside/secret.mp4"}});
        assert!(event_file_path(&raw, rec).is_none());
        raw.raw = json!({"data": {"FullPath": "C:/rec/inside/a.mp4"}});
        assert_eq!(event_file_path(&raw, rec).unwrap(), PathBuf::from("C:/rec/inside/a.mp4"));
    }

    #[test]
    fn external_webhook_paths_require_explicit_policy_and_never_allow_parent_components() {
        let rec = Path::new("C:/rec");
        let outside = "D:/other/horse/show.mp4";
        let mut ev = event("");
        ev.raw = json!({});
        ev.absolute_path = Some(outside.into());
        assert!(event_file_path(&ev, rec).is_none(), "default policy must reject external absolute paths");
        assert!(event_file_path_with_policy(&ev, rec, false).is_none());
        assert_eq!(event_file_path_with_policy(&ev, rec, true), Some(PathBuf::from(outside)));
        // Even with the opt-in, absolute paths inside the recorder workspace are allowed without it.
        ev.absolute_path = Some("C:/rec/inside/part.mp4".into());
        assert_eq!(event_file_path_with_policy(&ev, rec, false), Some(PathBuf::from("C:/rec/inside/part.mp4")));
        // Parent traversal is rejected in both modes, even when the prefix matches.
        ev.absolute_path = Some("C:/rec/inside/../secret.mp4".into());
        assert!(event_file_path_with_policy(&ev, rec, false).is_none());
        assert!(event_file_path_with_policy(&ev, rec, true).is_none());
        ev.absolute_path = Some("D:/other/../secret.mp4".into());
        assert!(event_file_path_with_policy(&ev, rec, true).is_none());
        // Relative-only legacy events still use the strict workspace rule.
        ev.absolute_path = None;
        ev.relative_path = Some("ok/inside.mp4".into());
        assert_eq!(event_file_path_with_policy(&ev, rec, true), Some(rec.join("ok/inside.mp4")));
    }

    #[test]
    fn external_sync_rule_targets_only_named_file_and_turns_recursion_off() {
        let rec = temp("extsync-rec");
        let outside = temp("extsync-outside");
        let file = outside.join("clip.mp4");
        std::fs::write(&file, b"fake-video").unwrap();
        let mut settings = Settings::for_dir(&rec);
        settings.webhook_allow_external_files = true;
        let destination = temp("extsync-dest");
        let mut ev = event("");
        ev.raw = json!({});
        ev.relative_path = None;
        ev.absolute_path = Some(file.to_string_lossy().into_owned());
        let mut r = rule(RuleAction::Sync { destination: destination.to_string_lossy().into_owned(), recursive: true, conflict: SyncConflict::Skip });
        r.action = RuleAction::Sync { destination: destination.to_string_lossy().into_owned(), recursive: true, conflict: SyncConflict::Skip };
        match plan_action(&r, &ev, &settings, &rec).unwrap() {
            RuleEffect::Task(TaskSpec::Sync(spec)) => {
                assert_eq!(PathBuf::from(&spec.source), file, "external sync must use the single file, not its parent directory");
                assert!(!spec.recursive, "recursion must be disabled for external files even if the rule requests it");
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        // Without the opt-in the action is refused before producing a task.
        settings.webhook_allow_external_files = false;
        assert!(plan_action(&r, &ev, &settings, &rec).is_err());
        let _ = std::fs::remove_dir_all(&rec);
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&destination);
    }

    #[test]
    fn render_template_supports_upstream_double_brace_title_variables_in_one_pass() {
        let mut ev = event("FileClosed");
        ev.title = "标题 {{filename}}".into();
        ev.room_name = "主播".into();
        ev.room_id = Some(5440);
        ev.occurred_at = Some(chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2024, 1, 24, 8, 5, 6).unwrap());
        ev.relative_path = Some("5440/a b.xml".into());
        let local = ev.occurred_at.unwrap().with_timezone(&chrono::Local);
        let file = Path::new("C:/rec/a b.mp4");
        let out = render_template("【{{user}}】{{title}}-{{now}} | {{yyyy}}-{{MM}}-{{dd}} {{HH}}:{{mm}}:{{ss}} | {{roomId}} | {{filename}} | {title}/{stem}/{file_name}", &ev, Some(file));
        let expected = format!(
            "【主播】标题 {{{{filename}}}}-{} | {}-{}-{} {}:{}:{} | 5440 | a b.mp4 | 标题 {{{{filename}}}}/a b/a b.mp4",
            local.format("%Y.%m.%d"), local.format("%Y"), local.format("%m"), local.format("%d"), local.format("%H"), local.format("%M"), local.format("%S")
        );
        assert_eq!(out, expected);
        // Old automation placeholders keep working, including relative path.
        assert_eq!(render_template("{room_id}|{room_name}|{file_name}|{stem}|{relative_path}", &ev, Some(file)), "5440|主播|a b.mp4|a b|5440/a b.xml");
        // A replacement value is not recursively re-expanded.
        assert_eq!(render_template("{{title}}", &ev, Some(file)), "标题 {{filename}}");
        // Unsupported double-brace names stay literal; they must not fall
        // through to legacy single-brace variables and leave stray braces.
        assert_eq!(
            render_template("{{stem}}|{{file}}|{{time}}|{{file_name}}|{{room_id}}|{{room_name}}|{{relative_path}}", &ev, Some(file)),
            "{{stem}}|{{file}}|{{time}}|{{file_name}}|{{room_id}}|{{room_name}}|{{relative_path}}"
        );
    }
}
