//! Fixture-driven tests for the one-time legacy `live.json` import.
//!
//! The fixture is an old `LiveStore` document: an ended session, an old
//! `active` session with open/closed/zero-size files, a DDTV/custom-style
//! session with external absolute paths, rows with empty/duplicate/bad ids,
//! and rows whose files duplicate existing domain history.

use bililiveloom_core::recording::history;
use bililiveloom_core::recording::legacy_live::{
    import_legacy_live, ENGINE_UNKNOWN_WARNING, LEGACY_LIVE_FILE,
};
use bililiveloom_core::recording::{
    AttemptEndCause, AttemptState, AttemptTrigger, EngineKind, LiveEndReason, LiveSession,
    LiveSessionState, MediaFile, MediaFileKind, MediaFileOwner, MediaFileState, RecordingAttempt,
    RecordingStore,
};
use bililiveloom_core::webhook_ledger::{WebhookLedger, LEGACY_SOURCE};
use chrono::{DateTime, Utc};
use std::fs;
use std::path::PathBuf;

fn ts(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

/// Fixed "now" for the import: the fixture was written in December 2026.
fn now() -> DateTime<Utc> {
    ts("2026-12-28T15:00:00Z")
}

fn fixture_text() -> String {
    include_str!("fixtures/legacy-live.json").to_string()
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("blt-legacy-live-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn session<'a>(store: &'a RecordingStore, id: &str) -> &'a LiveSession {
    store
        .sessions
        .iter()
        .find(|session| session.id == id)
        .unwrap_or_else(|| panic!("missing imported session {id}"))
}

fn attempt<'a>(store: &'a RecordingStore, id: &str) -> &'a RecordingAttempt {
    store
        .attempts
        .iter()
        .find(|attempt| attempt.id == id)
        .unwrap_or_else(|| panic!("missing imported attempt {id}"))
}

/// A pre-existing domain history row at `5440/existing.flv`, written by a
/// regular engine before the upgrade.
fn store_with_existing_video() -> RecordingStore {
    let now = now();
    let mut store = RecordingStore::default();
    let mut session = LiveSession::start("domain-existing", 5440, now);
    session.state = LiveSessionState::Ended;
    session.ended_at = Some(now);
    session.end_reason = Some(LiveEndReason::Offline);
    session.updated_at = now;
    let attempt_id = "domain-existing:attempt:1".to_string();
    let mut attempt = RecordingAttempt::new(
        attempt_id.clone(),
        "domain-existing",
        5440,
        1,
        AttemptTrigger::Auto,
        EngineKind::Ffmpeg,
        now,
    );
    attempt.state = AttemptState::Completed;
    attempt.started_at = Some(now);
    attempt.ended_at = Some(now);
    attempt.end_cause = Some(AttemptEndCause::EngineExited);
    let media_id = format!("{attempt_id}:media:1");
    let mut media = MediaFile::new(
        media_id.clone(),
        "domain-existing",
        MediaFileOwner::attempt(attempt_id.clone()),
        MediaFileKind::Video,
        "C:/rec/5440/existing.flv",
        "5440/existing.flv",
        now,
    );
    media.state = MediaFileState::Closed;
    media.size_bytes = 50;
    media.duration_seconds = Some(5.0);
    media.closed_at = Some(now);
    attempt.media_files.push(media_id.clone());
    session.attempts.push(attempt_id);
    session.media_files.push(media_id);
    store.attempts.push(attempt);
    store.media_files.push(media);
    store.sessions.push(session);
    assert!(store.validate().is_empty(), "{:?}", store.validate());
    store
}

#[test]
fn legacy_fixture_imports_as_ended_video_history_without_duplicating_domain_media() {
    let dir = temp("full");
    let fixture = fixture_text();
    fs::write(dir.join(LEGACY_LIVE_FILE), &fixture).unwrap();
    let now = now();
    let mut store = store_with_existing_video();
    let mut ledger = WebhookLedger::default();

    let report = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(!report.failed(), "unexpected import error: {:?}", report.error);
    assert!(!report.already_imported);
    assert_eq!(report.imported_sessions, 8);
    assert_eq!(report.imported_media_files, 11);
    assert_eq!(report.skipped_sessions, 4, "bad room, empty session, bad files, all-duplicate session");
    assert_eq!(report.skipped_media_files, 1, "the file with no path is skipped");
    assert_eq!(report.duplicate_media_files, 2, "existing.flv is already in domain history (twice in the fixture)");
    assert_eq!(report.ledger_entries_added, 2);
    assert!(report.archive_path.is_some());
    assert!(
        report.warnings.iter().any(|warning| warning.contains("直播间号为 0")),
        "bad room row should warn: {:?}",
        report.warnings
    );
    assert!(
        report.warnings.iter().any(|warning| warning.contains("事件 id 为空")),
        "empty event id should warn: {:?}",
        report.warnings
    );
    assert!(report.warnings.iter().any(|warning| warning.contains("没有可导入的视频文件")));

    // The resulting store is valid, history-only and never creates rooms or
    // live/ending sessions.
    assert!(store.validate().is_empty(), "{:?}", store.validate());
    assert!(store.legacy_live_imported);
    assert!(store.rooms.is_empty(), "legacy history import must not upsert rooms");
    assert_eq!(store.sessions.len(), 9, "1 existing domain session + 8 imported");
    assert_eq!(store.media_files.len(), 12, "1 existing domain media + 11 imported");
    let imported: Vec<&LiveSession> = store
        .sessions
        .iter()
        .filter(|session| session.id.starts_with("legacy-live:"))
        .collect();
    assert_eq!(imported.len(), 8);
    assert!(imported.iter().all(|session| session.state == LiveSessionState::Ended));
    assert!(imported
        .iter()
        .all(|session| session.end_reason == Some(LiveEndReason::LegacyImport)));
    for session in &imported {
        let attempt = attempt(&store, &format!("{}:attempt:1", session.id));
        assert_eq!(attempt.engine, EngineKind::Bililive);
        assert_eq!(attempt.session_id, session.id);
        assert_eq!(attempt.seq, 1);
        assert_eq!(attempt.trigger, AttemptTrigger::Auto);
        assert!(
            attempt.warnings.iter().any(|warning| warning == ENGINE_UNKNOWN_WARNING),
            "unknown original engine must be recorded on {}",
            session.id
        );
        assert_eq!(session.attempts, vec![attempt.id.clone()]);
        assert_eq!(history::session_attempt_count(&store, session), 1);
    }

    // 1) Ended legacy session: closed video rows keep size/duration/paths.
    let ended = session(&store, "legacy-live:ended-session");
    assert_eq!(ended.room_id, 5440);
    assert_eq!(ended.room_name, "阿岚的测试频道");
    assert_eq!(ended.title, "已结束的直播");
    assert_eq!(ended.started_at, ts("2026-12-20T12:00:00Z"));
    assert_eq!(ended.ended_at, Some(ts("2026-12-20T14:00:00Z")));
    assert_eq!(ended.updated_at, ts("2026-12-20T14:00:00Z"));
    let ended_media = history::session_video_media(&store, ended);
    assert_eq!(ended_media.len(), 2);
    assert_eq!(ended_media[0].id, "legacy-live:ended-session:attempt:1:media:1");
    assert_eq!(ended_media[0].kind, MediaFileKind::Video);
    assert_eq!(ended_media[0].state, MediaFileState::Closed);
    assert_eq!(ended_media[0].size_bytes, 1000);
    assert_eq!(ended_media[0].duration_seconds, Some(60.5));
    assert_eq!(ended_media[0].relative_path, "5440/ended_1.flv", "relative paths become portable");
    assert_eq!(ended_media[0].path, "C:\\rec\\5440\\ended_1.flv");
    assert_eq!(ended_media[1].id, "legacy-live:ended-session:attempt:1:media:2");
    assert_eq!(ended_media[1].state, MediaFileState::Closed);
    assert_eq!(ended_media[1].size_bytes, 2000);
    let ended_attempt = attempt(&store, "legacy-live:ended-session:attempt:1");
    assert_eq!(ended_attempt.state, AttemptState::Completed);
    assert_eq!(ended_attempt.ended_at, Some(ts("2026-12-20T14:00:00Z")));
    assert!(ended_attempt.error.is_none());
    assert_eq!(
        history::session_totals(&store, ended),
        history::MediaTotals { videos: 2, bytes: 3000, duration_seconds: 120.0 }
    );

    // 2) Old active session: closed at its last observation time (never at the
    //    migration time, which would let stale imports evict genuine recent
    //    history in the retention cap), open/zero-size rows Failed.
    let active = session(&store, "legacy-live:active-session");
    assert_eq!(active.state, LiveSessionState::Ended);
    assert_eq!(active.end_reason, Some(LiveEndReason::LegacyImport));
    assert_eq!(
        active.ended_at,
        Some(ts("2026-12-26T12:00:00Z")),
        "missing legacy ended_at uses the last observation time, not import time"
    );
    assert_eq!(active.updated_at, ts("2026-12-26T12:00:00Z"));
    let active_media = history::session_video_media(&store, active);
    assert_eq!(active_media.len(), 3);
    assert_eq!(active_media[0].id, "legacy-live:active-session:attempt:1:media:1");
    assert_eq!(active_media[0].state, MediaFileState::Failed, "legacy open file cannot become Closed");
    assert!(active_media[0].error.as_deref().unwrap_or("").contains("打开"));
    assert_eq!(active_media[1].state, MediaFileState::Failed, "zero-size closed file is not usable");
    assert!(active_media[1].error.as_deref().unwrap_or("").contains("大小为 0"));
    assert_eq!(active_media[2].state, MediaFileState::Closed);
    assert_eq!(active_media[2].size_bytes, 777);
    assert_eq!(active_media[2].duration_seconds, Some(12.0));
    let active_attempt = attempt(&store, "legacy-live:active-session:attempt:1");
    assert_eq!(active_attempt.state, AttemptState::Completed, "at least one closed media remains");
    assert!(active_attempt.error.is_none());
    assert_eq!(history::session_attempt_count(&store, active), 1);

    // 3) DDTV/custom-style session: external absolute paths are preserved.
    let ddtv = session(&store, "legacy-live:ddtv-5440-20261226");
    assert_eq!(ddtv.room_id, 5441);
    assert_eq!(ddtv.room_name, "");
    assert_eq!(ddtv.title, "");
    assert_eq!(ddtv.state, LiveSessionState::Ended);
    assert_eq!(ddtv.ended_at, Some(ts("2026-12-26T12:10:00Z")));
    let ddtv_media = history::session_video_media(&store, ddtv);
    assert_eq!(ddtv_media.len(), 1);
    assert_eq!(ddtv_media[0].state, MediaFileState::Closed);
    assert_eq!(ddtv_media[0].size_bytes, 9000);
    assert_eq!(
        ddtv_media[0].path,
        r"D:\DDTV\录播\5440\2026-12-26_12-00-00_original_fix.mp4"
    );
    assert_eq!(
        ddtv_media[0].relative_path,
        r"D:\DDTV\录播\5440\2026-12-26_12-00-00_original_fix.mp4",
        "an absolute legacy path cannot be normalized and is kept as-is"
    );

    // 4) Deterministic fallback identities for empty/duplicate old ids.
    assert!(store
        .sessions
        .iter()
        .any(|session| session.id == "legacy-live:session-4" && session.room_id == 7000));
    assert!(store
        .sessions
        .iter()
        .any(|session| session.id == "legacy-live:duplicate" && session.room_id == 7001));
    assert!(store
        .sessions
        .iter()
        .any(|session| session.id == "legacy-live:duplicate-6" && session.room_id == 7002));

    // 5) Empty/bad rows never produce sessions; no rooms were upserted.
    for room in [0u32, 7003, 7004] {
        assert!(
            !store.sessions.iter().any(|session| session.room_id == room),
            "room {room} must be skipped"
        );
    }

    // 6) A session whose only media failed is still valid history.
    let failed = session(&store, "legacy-live:failed-session");
    let failed_media = history::session_video_media(&store, failed);
    assert_eq!(failed_media.len(), 1);
    assert_eq!(failed_media[0].state, MediaFileState::Failed);
    assert!(failed_media[0].error.as_deref().unwrap_or("").contains("失败"));
    let failed_attempt = attempt(&store, "legacy-live:failed-session:attempt:1");
    assert_eq!(failed_attempt.state, AttemptState::Failed);
    assert_eq!(failed_attempt.end_cause, Some(AttemptEndCause::NoMedia));
    assert!(failed_attempt.error.is_some());

    // 7) Dedupe against existing domain history: existing.flv is not copied
    // again (and the session that only had it is skipped).
    let dedupe = session(&store, "legacy-live:dedupe-session");
    let dedupe_media = history::session_video_media(&store, dedupe);
    assert_eq!(dedupe_media.len(), 1);
    assert_eq!(dedupe_media[0].relative_path, "5440/new.flv");
    assert_eq!(dedupe_media[0].size_bytes, 60);
    assert!(!store.sessions.iter().any(|session| session.id == "legacy-live:existing-only"));
    let existing_rows: Vec<_> = store
        .media_files
        .iter()
        .filter(|media| media.relative_path == "5440/existing.flv")
        .collect();
    assert_eq!(existing_rows.len(), 1, "existing domain media must not be duplicated");
    assert_eq!(existing_rows[0].id, "domain-existing:attempt:1:media:1");

    // Ledger seeding: old ids dedupe from any provider; metadata only.
    assert_eq!(
        ledger.entries.iter().filter(|entry| entry.source == LEGACY_SOURCE).count(),
        2
    );
    let old = ledger
        .entries
        .iter()
        .find(|entry| entry.source == LEGACY_SOURCE && entry.id == "old-event-closed")
        .expect("seeded legacy entry");
    assert_eq!(old.event_type, "FileClosed");
    assert_eq!(old.room_id, Some(5440));
    assert_eq!(old.received_at, ts("2026-12-20T14:00:00Z"));
    assert!(ledger.is_seen("custom", "old-event-closed"), "legacy ids match any source by id");
    assert!(ledger.is_seen("bililive_recorder", "old-event-closed"));
    assert!(ledger.is_seen("ddtv", "old-event-opening"));
    assert!(!ledger.is_seen("custom", "never-seen"));
    let (loaded_ledger, warning) = WebhookLedger::load(&dir, now);
    assert!(warning.is_none());
    assert_eq!(
        loaded_ledger.entries.iter().filter(|entry| entry.source == LEGACY_SOURCE).count(),
        2,
        "ledger seeding is persisted"
    );
    let ledger_text = fs::read_to_string(dir.join("webhook-ledger.json")).unwrap();
    for forbidden in [
        "raw-secret-payload",
        "opaque raw payload",
        "阿岚的测试频道",
        "已结束的直播",
        "ended_1.flv",
        "ended-session",
    ] {
        assert!(
            !ledger_text.contains(forbidden),
            "ledger must not persist {forbidden}: {ledger_text}"
        );
    }

    // Archive: live.json moved aside, original bytes preserved, gate on disk.
    assert!(!dir.join(LEGACY_LIVE_FILE).exists(), "live.json must be archived after success");
    let archive = report.archive_path.expect("archive path");
    assert!(archive.is_file());
    let archive_name = archive.file_name().unwrap().to_string_lossy().into_owned();
    assert!(archive_name.starts_with("live.legacy-") && archive_name.ends_with(".json"), "{archive_name}");
    assert_eq!(fs::read_to_string(&archive).unwrap(), fixture);
    let archives = fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("live.legacy-"))
        .count();
    assert_eq!(archives, 1);

    let reopened = RecordingStore::open(&dir, EngineKind::Ffmpeg, now).unwrap();
    assert!(reopened.store.legacy_live_imported, "gate is part of the same store write");
    assert_eq!(reopened.store.sessions.len(), 9);
    assert!(reopened.store.validate().is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn flag_prevents_reimport_after_success_or_missing_file() {
    let dir = temp("flag");
    fs::write(dir.join(LEGACY_LIVE_FILE), fixture_text()).unwrap();
    let now = now();
    let mut store = RecordingStore::default();
    let mut ledger = WebhookLedger::default();
    let first = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(!first.failed(), "{:?}", first.error);
    assert_eq!(first.imported_sessions, 8);
    assert_eq!(first.imported_media_files, 12);
    assert_eq!(
        first.duplicate_media_files, 1,
        "the all-duplicate session is deduped against a file earlier in the same import"
    );
    assert_eq!(first.skipped_sessions, 4);
    assert!(first.archive_path.is_some());
    let archive = first.archive_path.clone().unwrap();

    // Simulate a live.json reappearing after the import: the durable gate wins.
    fs::copy(&archive, dir.join(LEGACY_LIVE_FILE)).unwrap();
    let before = store.clone();
    let again = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(again.already_imported);
    assert_eq!(again.imported_sessions, 0);
    assert_eq!(again.ledger_entries_added, 0);
    assert_eq!(store, before, "a sealed gate must not touch the store");
    assert!(dir.join(LEGACY_LIVE_FILE).is_file(), "the reappeared file is left untouched");
    assert_eq!(ledger.entries.iter().filter(|entry| entry.source == LEGACY_SOURCE).count(), 2);

    // Missing live.json seals the gate on the next store save; a file that
    // appears later is never imported behind the user's back.
    let missing = temp("flag-missing");
    let mut store = RecordingStore::default();
    let mut ledger = WebhookLedger::default();
    let report = import_legacy_live(&mut store, &mut ledger, &missing, now);
    assert!(!report.failed(), "{:?}", report.error);
    assert!(!report.already_imported);
    assert!(store.legacy_live_imported);
    let saved: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(missing.join("recording").join("store.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["legacy_live_imported"], true, "flag is written with the store");
    fs::write(missing.join(LEGACY_LIVE_FILE), fixture_text()).unwrap();
    let late = import_legacy_live(&mut store, &mut ledger, &missing, now);
    assert!(late.already_imported, "the absent-file pass sealed the gate");
    assert!(store.sessions.is_empty());
    assert!(missing.join(LEGACY_LIVE_FILE).is_file());
    assert!(ledger.entries.is_empty());
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&missing);
}

#[test]
fn corrupt_live_file_is_left_untouched_and_retried_next_startup() {
    let dir = temp("corrupt");
    let now = now();
    fs::write(dir.join(LEGACY_LIVE_FILE), b"{ this is not json").unwrap();
    let mut store = RecordingStore::default();
    let mut ledger = WebhookLedger::default();
    let report = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(report.failed());
    assert!(
        report.error.as_deref().unwrap_or("").contains("无法解析"),
        "unexpected error: {:?}",
        report.error
    );
    assert!(!store.legacy_live_imported, "the retry gate must stay open");
    assert!(store.sessions.is_empty());
    assert!(
        !dir.join("recording").join("store.json").exists(),
        "no store write on failure"
    );
    assert_eq!(fs::read(dir.join(LEGACY_LIVE_FILE)).unwrap(), b"{ this is not json");
    assert!(ledger.entries.is_empty(), "ledger is not seeded on failure");
    assert!(!dir.join("webhook-ledger.json").exists());
    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        !names.iter().any(|name| name.starts_with("live.legacy-")),
        "no archive on failure: {names:?}"
    );

    // The next startup retries the same, now repaired, file successfully.
    fs::write(dir.join(LEGACY_LIVE_FILE), fixture_text()).unwrap();
    let retry = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(!retry.failed(), "{:?}", retry.error);
    assert_eq!(retry.imported_sessions, 8);
    assert!(store.legacy_live_imported);
    assert!(!dir.join(LEGACY_LIVE_FILE).exists());
    assert!(retry.archive_path.is_some());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unreadable_live_path_is_left_untouched_and_retried() {
    let dir = temp("unreadable");
    let now = now();
    let live = dir.join(LEGACY_LIVE_FILE);
    fs::create_dir_all(live.join("inner")).unwrap();
    fs::write(live.join("inner").join("placeholder.txt"), b"keep").unwrap();
    let mut store = RecordingStore::default();
    let mut ledger = WebhookLedger::default();
    let report = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(report.failed());
    assert!(report.error.is_some());
    assert!(!store.legacy_live_imported);
    assert!(live.is_dir(), "the unreadable path must be left in place");
    assert!(live.join("inner").join("placeholder.txt").is_file());
    assert!(!dir.join("recording").join("store.json").exists());

    fs::remove_dir_all(&live).unwrap();
    fs::write(&live, fixture_text()).unwrap();
    let retry = import_legacy_live(&mut store, &mut ledger, &dir, now);
    assert!(!retry.failed(), "{:?}", retry.error);
    assert_eq!(retry.imported_sessions, 8);
    assert!(store.legacy_live_imported);
    assert!(retry.archive_path.is_some());
    assert!(!live.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wrong_shape_live_file_is_rejected_without_sealing_the_gate() {
    let now = now();
    // Missing `sessions` / `events` arrays default to empty, matching the old
    // `#[serde(default)]` reader; an empty object is a valid empty history.
    {
        let dir = temp("shape-empty");
        fs::write(dir.join(LEGACY_LIVE_FILE), "{}").unwrap();
        let mut store = RecordingStore::default();
        let mut ledger = WebhookLedger::default();
        let report = import_legacy_live(&mut store, &mut ledger, &dir, now);
        assert!(!report.failed(), "an empty object must be accepted: {:?}", report.error);
        assert_eq!(report.imported_sessions, 0);
        assert!(store.legacy_live_imported, "an accepted empty history seals the gate");
        assert!(ledger.entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
    // Strict types remain: wrongly-typed arrays or rows still reject the file.
    for text in [
        r#"{"sessions": [], "events": {}}"#,
        r#"{"sessions": "nope", "events": []}"#,
        r#"{"sessions": [{"id": "s"}], "events": []}"#,
    ] {
        let dir = temp("shape");
        fs::write(dir.join(LEGACY_LIVE_FILE), text).unwrap();
        let mut store = RecordingStore::default();
        let mut ledger = WebhookLedger::default();
        let report = import_legacy_live(&mut store, &mut ledger, &dir, now);
        assert!(report.failed(), "wrong shape must not be treated as empty: {text}");
        assert!(!store.legacy_live_imported, "gate must stay open for retry: {text}");
        assert_eq!(fs::read_to_string(dir.join(LEGACY_LIVE_FILE)).unwrap(), text);
        assert!(ledger.entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
