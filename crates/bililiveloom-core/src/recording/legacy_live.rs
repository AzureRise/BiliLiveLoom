//! One-time import of the removed legacy `live.json` store.
//!
//! Older releases aggregated every WebHook event into `<data_dir>/live.json`:
//! a raw event ledger plus `active`/`files` session rows. That store is gone.
//! Its durable idempotency job moved to [`crate::webhook_ledger`]; recording
//! history is now the recording domain store, which only accepts
//! BililiveRecorder / in-process engine records.
//!
//! So that existing users do not lose their old History tab, a *successful*
//! upgrade imports the legacy sessions once, as ended, read-only history:
//!
//! * every imported session is `Ended` with [`LiveEndReason::LegacyImport`]
//!   (an old `active` session is closed at the migration time; the domain store
//!   never gains a live/ending session from the import);
//! * each legacy session becomes one attempt (`<sid>:attempt:1`, engine
//!   `Bililive` because the original engine was never recorded, with a warning
//!   saying so) and one video media row per usable legacy file
//!   (`<attempt-id>:media:<n>`);
//! * legacy `closed` files with a non-zero reported size become `Closed`; open
//!   (`recording`), `failed`, zero-size `closed` and unknown-status files become
//!   `Failed`, because closed domain media must be non-empty and the importer
//!   cannot prove an old open file completed;
//! * files whose normalized video path already exists in the domain store (or
//!   earlier in this import) are skipped, so history is never duplicated; a
//!   session that adds no media is skipped entirely;
//! * rooms are not upserted — the import is history only.
//!
//! The import is deliberately strict and fail-safe. `live.json` is parsed with
//! typed structs instead of `read_json_or_default`, so a corrupt or foreign
//! file can never be mistaken for an empty store and no silent backup/rename
//! happens. Any read, parse, validation or save failure leaves
//! `legacy_live_imported = false` and `live.json` byte-for-byte untouched; the
//! next startup retries and the backend surfaces a warning. On success the
//! store is saved with the gate set (`legacy_live_imported = true`, in the same
//! write as the imported rows) and `live.json` is archived best-effort to
//! `live.legacy-<UTC timestamp>.json`; a failed archive only warns, the gate
//! still stops a second import. A missing `live.json` seals the gate on the
//! next store save.
//!
//! Crash window: ledger seeding is persisted **before** the store write. If
//! the process dies after the ledger save but before the store save, the next
//! startup re-seeds the ledger (idempotent) and retries the still-untouched
//! `live.json`; the only visible effect is that old event ids already dedupe.
//! If it dies after the store save but before the archive rename, the gate
//! prevents re-import and the old `live.json` simply remains on disk (the
//! archive is best-effort and is not retried automatically).

use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::bililive::normalize_relative_path;
use super::model::{
    AttemptEndCause, AttemptError, AttemptState, AttemptTrigger, EngineKind, LiveEndReason,
    LiveSession, LiveSessionState, MediaFile, MediaFileKind, MediaFileOwner, MediaFileState,
    RecordingAttempt,
};
use super::store::RecordingStore;
use crate::fsutil::{move_file_new, unique_path};
use crate::webhook_ledger::{LegacyLedgerSeed, WebhookLedger};

/// The removed legacy history file at the root of the data directory.
pub const LEGACY_LIVE_FILE: &str = "live.json";
/// Archive name prefix: `live.legacy-<UTC timestamp>.json`.
pub const ARCHIVE_PREFIX: &str = "live.legacy-";
/// Attempt warning recorded because the old event ledger did not say which
/// engine produced a file.
pub const ENGINE_UNKNOWN_WARNING: &str =
    "旧版 live.json 未记录录制引擎，已按 BililiveRecorder 归类";

/// Result of one import attempt.
///
/// `already_imported` means the durable gate was already closed, so nothing
/// was read. `error` is fatal for this pass (gate stays open, file untouched);
/// `warnings` carries non-fatal anomalies (skipped rows, archive failure).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyLiveReport {
    pub already_imported: bool,
    /// Legacy sessions added to the domain store.
    pub imported_sessions: usize,
    /// Video media rows added by those sessions.
    pub imported_media_files: usize,
    /// Legacy sessions dropped because they added no media (no files, all
    /// duplicate paths, zero room id, ...).
    pub skipped_sessions: usize,
    /// Legacy file rows dropped (missing paths, duplicates).
    pub skipped_media_files: usize,
    /// Rows skipped specifically because their normalized video path already
    /// existed (in the domain store or earlier in this import).
    pub duplicate_media_files: usize,
    /// Ledger entries added under the reserved `legacy` source.
    pub ledger_entries_added: usize,
    /// Where `live.json` was archived, when the best-effort rename worked.
    pub archive_path: Option<PathBuf>,
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

impl LegacyLiveReport {
    pub fn failed(&self) -> bool {
        self.error.is_some()
    }

    /// Whether this pass added anything durable to the store/ledger.
    pub fn changed(&self) -> bool {
        self.imported_sessions > 0 || self.ledger_entries_added > 0
    }
}

fn failed(error: String, warnings: Vec<String>) -> LegacyLiveReport {
    LegacyLiveReport {
        error: Some(error),
        warnings,
        ..LegacyLiveReport::default()
    }
}

// Strictly typed views of the old `LiveStore` document. Unknown fields such as
// `events[].raw` are ignored without interpretation; missing/wrongly-typed
// required fields reject the whole file (it is never treated as empty).
#[derive(Debug, Deserialize)]
struct LegacyLiveFile {
    #[serde(default)]
    sessions: Vec<LegacyLiveSession>,
    #[serde(default)]
    events: Vec<LegacyLiveEvent>,
}

#[derive(Debug, Deserialize)]
struct LegacyLiveSession {
    id: String,
    room_id: u32,
    #[serde(default)]
    room_name: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    files: Vec<LegacyRecordedFile>,
    updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct LegacyRecordedFile {
    #[serde(default)]
    relative_path: String,
    #[serde(default)]
    full_path: String,
    #[serde(default)]
    size_bytes: u64,
    #[serde(default)]
    duration_seconds: Option<f64>,
    #[serde(default)]
    opened_at: Option<DateTime<Utc>>,
    #[serde(default)]
    closed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    status: String,
}

#[derive(Debug, Deserialize)]
struct LegacyLiveEvent {
    id: String,
    #[serde(default)]
    event_type: String,
    received_at: DateTime<Utc>,
    #[serde(default)]
    room_id: Option<u32>,
}

/// Normalized, case-folded key used to recognise the same video file across
/// the old store (which used `\` separators and absolute full paths) and the
/// domain store (portable `/` paths relative to the recording root).
fn video_dedupe_key(relative_path: &str, path: &str) -> String {
    normalize_relative_path(relative_path)
        .or_else(|_| normalize_relative_path(path))
        .map(|normalized| normalized.to_lowercase())
        .unwrap_or_else(|_| format!("raw:{}", path.replace('\\', "/").trim().to_lowercase()))
}

fn existing_video_keys(store: &RecordingStore) -> HashSet<String> {
    store
        .media_files
        .iter()
        .filter(|media| media.kind == MediaFileKind::Video)
        .map(|media| video_dedupe_key(&media.relative_path, &media.path))
        .collect()
}

fn failure_message(status: &str, size_bytes: u64) -> String {
    match status {
        "closed" if size_bytes == 0 => "旧版记录的文件大小为 0，不能视为已关闭".to_string(),
        "recording" => "旧版记录在导入时文件仍处于打开状态".to_string(),
        "failed" => "旧版记录标记为写入失败".to_string(),
        other => format!("旧版记录的写入状态无法识别：{other}"),
    }
}

/// Import `<data_dir>/live.json` into `store` (and seed `ledger` from its old
/// event ids), once. See the module docs for the exact contract and the
/// crash windows. `now` is used for ledger TTL pruning and the archive file
/// name; still-open legacy sessions are closed at their last observation time
/// so imported history never outranks genuine recent sessions in retention.
pub fn import_legacy_live(
    store: &mut RecordingStore,
    ledger: &mut WebhookLedger,
    data_dir: &Path,
    now: DateTime<Utc>,
) -> LegacyLiveReport {
    if store.legacy_live_imported {
        return LegacyLiveReport {
            already_imported: true,
            ..LegacyLiveReport::default()
        };
    }
    let live_path = data_dir.join(LEGACY_LIVE_FILE);
    let text = match fs::read_to_string(&live_path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            // No legacy file: nothing to import, but seal the gate so a file
            // restored later is never imported behind the user's back.
            let mut candidate = store.clone();
            candidate.legacy_live_imported = true;
            return match candidate.save(data_dir) {
                Ok(()) => {
                    *store = candidate;
                    LegacyLiveReport::default()
                }
                Err(err) => failed(
                    format!("无法保存录制存储以标记旧版直播记录已检查：{err}"),
                    Vec::new(),
                ),
            };
        }
        Err(err) => {
            return failed(
                format!("无法读取旧版直播记录 {}：{err}", live_path.display()),
                Vec::new(),
            );
        }
    };
    let parsed: LegacyLiveFile = match serde_json::from_str(&text) {
        Ok(parsed) => parsed,
        Err(err) => {
            return failed(
                format!(
                    "旧版直播记录 {} 无法解析，将在下次启动重试：{err}",
                    live_path.display()
                ),
                Vec::new(),
            );
        }
    };

    let mut report = LegacyLiveReport::default();
    let mut seeds: Vec<LegacyLedgerSeed> = Vec::new();
    for event in &parsed.events {
        if event.id.trim().is_empty() {
            report
                .warnings
                .push("忽略一条旧版事件记录：事件 id 为空".to_string());
            continue;
        }
        seeds.push(LegacyLedgerSeed {
            id: event.id.clone(),
            received_at: event.received_at,
            event_type: event.event_type.clone(),
            room_id: event.room_id,
        });
    }

    let mut candidate = store.clone();
    let mut known_video_keys = existing_video_keys(&candidate);
    let mut used_session_ids: HashSet<String> = HashSet::new();

    for (index, legacy_session) in parsed.sessions.iter().enumerate() {
        let ordinal = index + 1;
        if legacy_session.room_id == 0 {
            report.skipped_sessions += 1;
            report
                .warnings
                .push(format!("忽略旧版直播场次 #{ordinal}：直播间号为 0"));
            continue;
        }
        // Deterministic identity: `legacy-live:<old-id>`, with a stable
        // fallback for empty or duplicate old ids.
        let raw_id = legacy_session.id.trim();
        let mut session_id = if raw_id.is_empty() {
            format!("legacy-live:session-{ordinal}")
        } else {
            format!("legacy-live:{raw_id}")
        };
        if !used_session_ids.insert(session_id.clone()) {
            session_id = format!(
                "legacy-live:{}-{ordinal}",
                if raw_id.is_empty() { "session" } else { raw_id }
            );
            while !used_session_ids.insert(session_id.clone()) {
                session_id.push_str("-x");
            }
        }
        let attempt_id = format!("{session_id}:attempt:1");
        // A legacy active session has no end time. Using the migration time
        // here would push every imported row past real recent history in the
        // retention order (`ended_at`), so the next startup could evict genuine
        // recent sessions. Use the last observation time instead: the imported
        // row keeps its real historical position and never outranks newer
        // recordings.
        let ended_at = legacy_session
            .ended_at
            .unwrap_or(legacy_session.updated_at);
        let started_at = legacy_session
            .started_at
            .unwrap_or(legacy_session.updated_at);

        let mut media_rows: Vec<MediaFile> = Vec::new();
        for legacy_file in &legacy_session.files {
            let path = if !legacy_file.full_path.trim().is_empty() {
                legacy_file.full_path.clone()
            } else {
                legacy_file.relative_path.clone()
            };
            if path.trim().is_empty() {
                report.skipped_media_files += 1;
                report
                    .warnings
                    .push(format!("忽略旧版场次 #{ordinal} 中缺少路径的文件记录"));
                continue;
            }
            let key = video_dedupe_key(&legacy_file.relative_path, &path);
            if !known_video_keys.insert(key) {
                report.duplicate_media_files += 1;
                continue;
            }
            // Keep the workspace-relative path portable (`/`) when possible;
            // absolute/external paths (DDTV, oneLiveRec, custom providers) stay
            // exactly as the old store recorded them.
            let relative_path = normalize_relative_path(&legacy_file.relative_path)
                .unwrap_or_else(|_| legacy_file.relative_path.clone());
            // A legacy `closed` row is only trusted as Closed when it reports a
            // non-zero size; everything else becomes Failed (closed domain
            // media must be non-empty, and an open legacy file is not proven).
            let (state, error) = if legacy_file.status == "closed" && legacy_file.size_bytes > 0 {
                (MediaFileState::Closed, None)
            } else {
                (
                    MediaFileState::Failed,
                    Some(failure_message(&legacy_file.status, legacy_file.size_bytes)),
                )
            };
            let media_id = format!("{attempt_id}:media:{}", media_rows.len() + 1);
            media_rows.push(MediaFile {
                recovery: None,
                id: media_id,
                session_id: session_id.clone(),
                owner: MediaFileOwner::attempt(attempt_id.clone()),
                kind: MediaFileKind::Video,
                state,
                path,
                relative_path,
                opened_at: legacy_file
                    .opened_at
                    .or(legacy_file.closed_at)
                    .unwrap_or(started_at),
                closed_at: Some(legacy_file.closed_at.unwrap_or(ended_at)),
                size_bytes: legacy_file.size_bytes,
                duration_seconds: legacy_file.duration_seconds,
                error,
                segment_index: None,
            });
        }
        if media_rows.is_empty() {
            report.skipped_sessions += 1;
            report.warnings.push(format!(
                "忽略旧版直播场次 #{ordinal}（{}）：没有可导入的视频文件",
                if raw_id.is_empty() { "空 id" } else { raw_id }
            ));
            continue;
        }
        let media_ids: Vec<String> = media_rows.iter().map(|media| media.id.clone()).collect();
        let has_closed = media_rows
            .iter()
            .any(|media| media.state == MediaFileState::Closed);
        let attempt = RecordingAttempt {
            id: attempt_id.clone(),
            session_id: session_id.clone(),
            room_id: legacy_session.room_id,
            seq: 1,
            trigger: AttemptTrigger::Auto,
            requested_engine: None,
            engine: EngineKind::Bililive,
            fallback_reason: None,
            state: if has_closed {
                AttemptState::Completed
            } else {
                AttemptState::Failed
            },
            created_at: started_at,
            started_at: Some(started_at),
            ended_at: Some(ended_at),
            end_cause: Some(if has_closed {
                AttemptEndCause::EngineExited
            } else {
                AttemptEndCause::NoMedia
            }),
            error: if has_closed {
                None
            } else {
                Some(AttemptError::new(
                    "旧版直播记录中没有任何已正常关闭的视频文件",
                    false,
                ))
            },
            media_files: media_ids.clone(),
            warnings: vec![ENGINE_UNKNOWN_WARNING.to_string()],
            retry_of: None,
            config: None,
        };
        candidate.sessions.push(LiveSession {
            id: session_id,
            room_id: legacy_session.room_id,
            room_name: legacy_session.room_name.clone(),
            title: legacy_session.title.clone(),
            state: LiveSessionState::Ended,
            started_at,
            ended_at: Some(ended_at),
            end_reason: Some(LiveEndReason::LegacyImport),
            attempts: vec![attempt_id],
            media_files: media_ids,
            danmaku_session: None,
            created_at: started_at,
            updated_at: legacy_session.updated_at.max(ended_at),
        });
        candidate.attempts.push(attempt);
        candidate.media_files.extend(media_rows.iter().cloned());
        report.imported_sessions += 1;
        report.imported_media_files += media_rows.len();
    }

    candidate.legacy_live_imported = true;
    let violations = candidate.validate();
    if !violations.is_empty() {
        let detail = violations
            .iter()
            .take(3)
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("；");
        return failed(
            format!("旧版直播记录导入后的录制存储未通过校验（{} 项）：{detail}", violations.len()),
            report.warnings,
        );
    }

    // Ordered writes: seed + persist the idempotency ledger first, then the
    // store (imported rows and the gate together). If the ledger cannot be
    // saved, leave both structures untouched so the next startup retries. If
    // the store save fails after the ledger was saved, the seeded ids are
    // harmless and the next startup re-seeds idempotently.
    let ledger_before = ledger.clone();
    let added = ledger.seed_legacy(&seeds, now);
    if added > 0 {
        if let Err(err) = ledger.save(data_dir) {
            *ledger = ledger_before;
            return failed(
                format!("无法保存 WebHook 幂等账本，旧版直播记录导入已中止：{err}"),
                report.warnings,
            );
        }
    }
    if let Err(err) = candidate.save(data_dir) {
        return failed(
            format!("无法保存录制存储以完成旧版直播记录导入：{err}"),
            report.warnings,
        );
    }
    *store = candidate;
    report.ledger_entries_added = added;

    let stamp = now.format("%Y%m%d-%H%M%S");
    let archive = unique_path(&data_dir.join(format!("{ARCHIVE_PREFIX}{stamp}.json")));
    match move_file_new(&live_path, &archive) {
        Ok(()) => report.archive_path = Some(archive),
        Err(err) => report.warnings.push(format!(
            "旧版直播记录已导入，但无法归档 {} 到 {}：{err}",
            live_path.display(),
            archive.display()
        )),
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    #[test]
    fn dedupe_key_normalizes_legacy_and_domain_paths() {
        assert_eq!(
            video_dedupe_key("5440\\A.flv", "C:\\rec\\5440\\A.flv"),
            video_dedupe_key("5440/a.flv", "5440/a.flv"),
            "separators, full paths and case must not create duplicates"
        );
        assert_eq!(video_dedupe_key("", "5440/a.flv"), "5440/a.flv");
        assert_ne!(
            video_dedupe_key("5440/a.flv", "C:\\rec\\5440\\a.flv"),
            video_dedupe_key("5440/b.flv", "C:\\rec\\5440\\b.flv")
        );
        // Paths that cannot be normalized still get a stable exact-ish key.
        assert_eq!(
            video_dedupe_key("D:\\DDTV\\x.mp4", "D:\\DDTV\\x.mp4"),
            video_dedupe_key("d:/ddtv/x.mp4", "d:/ddtv/x.mp4")
        );
    }

    #[test]
    fn failed_media_reasons_cover_open_zero_size_failed_and_unknown() {
        assert!(failure_message("recording", 100).contains("打开"));
        assert!(failure_message("closed", 0).contains("大小为 0"));
        assert!(failure_message("failed", 10).contains("失败"));
        assert!(failure_message("weird", 10).contains("weird"));
    }

    #[test]
    fn missing_live_file_only_seals_the_gate() {
        let dir = std::env::temp_dir().join(format!("blt-legacy-missing-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut store = RecordingStore::default();
        assert!(!store.legacy_live_imported);
        let mut ledger = WebhookLedger::default();
        let report = import_legacy_live(&mut store, &mut ledger, &dir, at(0));
        assert!(!report.failed(), "{:?}", report.error);
        assert_eq!(report.imported_sessions, 0);
        assert!(store.legacy_live_imported, "the gate is sealed on the next store save");
        let reloaded = RecordingStore::open(&dir, EngineKind::Ffmpeg, at(1)).unwrap();
        assert!(reloaded.store.legacy_live_imported);
        assert!(reloaded.store.sessions.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_document_arrays_default_when_absent_but_strict_types_still_reject() {
        // The old `#[serde(default)]` reader accepted documents that omitted
        // either array; keep that tolerance while still rejecting wrong types.
        let only_events: LegacyLiveFile = serde_json::from_str(
            r#"{"events":[{"id":"e1","received_at":"2023-11-14T22:13:20Z"}]}"#,
        )
        .unwrap();
        assert!(only_events.sessions.is_empty());
        assert_eq!(only_events.events.len(), 1);

        let only_sessions: LegacyLiveFile = serde_json::from_str(
            r#"{"sessions":[{"id":"s1","room_id":1,"updated_at":"2023-11-14T22:13:20Z"}]}"#,
        )
        .unwrap();
        assert_eq!(only_sessions.sessions.len(), 1);
        assert!(only_sessions.events.is_empty());

        let empty: LegacyLiveFile = serde_json::from_str("{}").unwrap();
        assert!(empty.sessions.is_empty() && empty.events.is_empty());

        assert!(serde_json::from_str::<LegacyLiveFile>(r#"{"sessions":{},"events":[]}"#).is_err());
        assert!(
            serde_json::from_str::<LegacyLiveFile>(r#"{"sessions":[],"events":"nope"}"#).is_err()
        );
    }
}
