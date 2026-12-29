//! Durable recording store: load/save, one-time legacy room import and
//! startup recovery.
//!
//! The store is a single JSON document at `<data_dir>/recording/store.json`,
//! written atomically through [`crate::fsutil::write_json`]. A store file is
//! accepted only when it explicitly declares a supported `schema_version`
//! (`SCHEMA_VERSION`, or the legacy version 1 that is normalized on load by
//! dropping the removed standalone danmaku fields) and carries every required
//! array; anything else is rejected without writing over it (call
//! [`RecordingStore::quarantine_store`] explicitly if the caller wants to move
//! a bad file aside before starting a fresh store).
//!
//! Only the **active** engine's legacy room file is imported, exactly once:
//! FFmpeg reads `ffmpeg-rooms.json`, BililiveRecorder reads `v2-rooms.json`.
//! Rooms that only existed in the inactive engine's legacy file are never
//! activated. A failed read/parse does not seal the one-time gate; the next
//! startup retries and the failure is surfaced in [`ImportReport`].
//!
//! Recovery is a pure state pass with an injectable file probe so it can be
//! tested without disk I/O. Transient I/O errors leave files unresolved (and
//! reported) instead of falsely marking them missing.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use bililiveloom_danmaku::{
    RecoveryBinding, RecoveryRequest, TEMP_XML_DIR_NAME, TempRecoveryOutcome, recover_temp_xml,
    temp_xml_path_for,
};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use super::model::{
    AttemptState, DanmakuBinding, DanmakuBindingState, DanmakuSession,
    DanmakuSessionState, DanmakuSessionStopReason, EngineKind, LiveEndReason, LiveSession,
    LiveSessionState, MediaFile,
    MediaFileKind, MediaFileOwner, MediaFileState, RecordingAttempt, Room,
};
use crate::fsutil::write_json;

/// Current on-disk schema version.
///
/// Version 2 removed the legacy standalone danmaku capture arrays
/// (`danmaku_captures`, `LiveSession.danmaku_captures`) and the
/// `MediaFileOwner::DanmakuCapture` owner. A version 1 store is still accepted
/// on load: its standalone captures and legacy-owned XML media rows are dropped
/// (R10: no v1 capture/XML migration), while every session, attempt, video and
/// other media row is kept. Saving always writes version 2.
pub const SCHEMA_VERSION: u32 = 2;
/// Sub-directory under the app data directory that holds the store.
pub const STORE_DIR: &str = "recording";
/// Store file name.
pub const STORE_FILE: &str = "store.json";
/// Legacy room list written by the in-process FFmpeg engine.
pub const FFMPEG_ROOMS_FILE: &str = "ffmpeg-rooms.json";
/// Legacy room mirror written for the BililiveRecorder engine.
pub const V2_ROOMS_FILE: &str = "v2-rooms.json";
/// Bound on completed recording sessions retained in the domain store. Active
/// sessions are never pruned.
pub const FINISHED_SESSION_HISTORY_LIMIT: usize = 300;

const REQUIRED_ARRAYS: [&str; 4] = [
    "rooms",
    "sessions",
    "attempts",
    "media_files",
];

/// `<data_dir>/recording/store.json`
pub fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STORE_DIR).join(STORE_FILE)
}

/// One violated store invariant. `code` is stable for programmatic handling;
/// `message` is suitable for logs and user-facing diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreViolation {
    pub code: &'static str,
    pub message: String,
}

impl StoreViolation {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for StoreViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// Store I/O, schema, shape or invariant failure.
#[derive(Debug)]
pub enum StoreError {
    Io {
        path: PathBuf,
        message: String,
    },
    Json {
        path: PathBuf,
        message: String,
    },
    /// Numeric `schema_version` differs from [`SCHEMA_VERSION`].
    UnsupportedSchema {
        found: u32,
        supported: u32,
    },
    /// The document is not a store at all (or lacks required shape fields).
    /// The file is left untouched.
    InvalidStore {
        path: PathBuf,
        message: String,
    },
    /// The document parsed but violates entity invariants. The file is left
    /// untouched by load, and save refuses to write such a store.
    InvalidInvariants {
        path: PathBuf,
        violations: Vec<StoreViolation>,
    },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, message } => {
                write!(f, "无法读取或写入录制存储 {}：{message}", path.display())
            }
            Self::Json { path, message } => {
                write!(f, "录制存储 JSON 无效 {}：{message}", path.display())
            }
            Self::UnsupportedSchema { found, supported } => write!(
                f,
                "录制存储版本 {found} 与当前支持的版本 {supported} 不一致，已拒绝加载以免损坏数据"
            ),
            Self::InvalidStore { path, message } => {
                write!(f, "录制存储 {} 不是可识别的录制存储：{message}", path.display())
            }
            Self::InvalidInvariants { path, violations } => write!(
                f,
                "录制存储 {} 不满足一致性约束（{} 项）：{}",
                path.display(),
                violations.len(),
                violations
                    .first()
                    .map(|violation| violation.to_string())
                    .unwrap_or_default()
            ),
        }
    }
}

impl std::error::Error for StoreError {}

/// A row from the old `ffmpeg-rooms.json` / `v2-rooms.json` files. The JSON
/// shape is exactly the old `FfmpegManagedRoom` shape.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LegacyManagedRoom {
    pub room_id: u32,
    pub auto_record: bool,
    pub name: String,
    pub title: String,
}

/// Result of one legacy-import pass.
///
/// A missing legacy file is success with zero rooms. A failed read/parse is
/// reported through `error`; in that case the one-time gate stays open and the
/// next load retries. `warnings` carries non-fatal anomalies (for example a
/// duplicate room row). `already_imported` means the gate was already closed
/// when this pass was requested, so nothing was read at all.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    pub already_imported: bool,
    pub rooms_added: usize,
    /// Legacy rows whose room id was already present in the pool. Existing
    /// rows are never overwritten by the import.
    pub rooms_skipped_existing: usize,
    pub error: Option<String>,
    pub warnings: Vec<String>,
}

impl ImportReport {
    pub fn failed(&self) -> bool {
        self.error.is_some()
    }

    pub fn changed(&self) -> bool {
        self.rooms_added > 0
    }
}

/// What the recovery probe observed for a media path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileObservation {
    /// A regular file exists with this size.
    File { size_bytes: u64 },
    /// The path definitely does not exist (`NotFound`/`NotADirectory`).
    Missing,
    /// Something exists at the path but it is not a regular file (directory,
    /// device, ...). This is a definite failure, not a transient condition.
    NotAFile,
    /// The probe could not determine the state (permission denied, sharing
    /// violation, ...). Recovery must leave the file untouched and retry later.
    Unavailable { message: String },
}

/// Counts of entities repaired by startup recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub sessions_ended: usize,
    pub attempts_interrupted: usize,
    pub media_files_closed: usize,
    pub media_files_failed: usize,
    pub media_files_missing: usize,
    /// Non-terminal files whose state could not be probed because of a
    /// transient I/O error. They are left untouched for the next recovery.
    pub media_files_unresolved: usize,
    /// Non-terminal session-bound `DanmakuSession` rows marked `Stopped`.
    pub danmaku_sessions_stopped: usize,
    /// Non-terminal `DanmakuBinding`s whose XML was recovered (sealed or
    /// failed) from a temp/final file or a missing video.
    pub danmaku_bindings_recovered: usize,
    /// Bindings whose temp XML was salvaged and promoted to the final XML.
    pub xml_salvaged: usize,
    /// Orphan `.loom-danmaku/*.xml.tmp` files removed (no non-terminal binding).
    pub temp_orphans_removed: usize,
    /// Diagnostic `.failed` siblings written for terminal failed bindings.
    pub xml_diagnostics_written: usize,
    /// XML recovery errors (path problems, I/O). The binding is failed
    /// conservatively and the error is surfaced; nothing is overwritten.
    pub xml_recovery_errors: usize,
}

impl RecoveryReport {
    /// True when recovery changed at least one entity. `media_files_unresolved`
    /// alone does not count as a change (nothing in the store changed).
    pub fn changed(&self) -> bool {
        self.sessions_ended > 0
            || self.attempts_interrupted > 0
            || self.media_files_closed > 0
            || self.media_files_failed > 0
            || self.media_files_missing > 0
            || self.danmaku_sessions_stopped > 0
            || self.danmaku_bindings_recovered > 0
            || self.xml_salvaged > 0
            || self.temp_orphans_removed > 0
            || self.xml_diagnostics_written > 0
    }
}

impl std::ops::AddAssign for RecoveryReport {
    fn add_assign(&mut self, other: Self) {
        self.sessions_ended += other.sessions_ended;
        self.attempts_interrupted += other.attempts_interrupted;
        self.media_files_closed += other.media_files_closed;
        self.media_files_failed += other.media_files_failed;
        self.media_files_missing += other.media_files_missing;
        self.media_files_unresolved += other.media_files_unresolved;
        self.danmaku_sessions_stopped += other.danmaku_sessions_stopped;
        self.danmaku_bindings_recovered += other.danmaku_bindings_recovered;
        self.xml_salvaged += other.xml_salvaged;
        self.temp_orphans_removed += other.temp_orphans_removed;
        self.xml_diagnostics_written += other.xml_diagnostics_written;
        self.xml_recovery_errors += other.xml_recovery_errors;
    }
}

/// Result of [`RecordingStore::load`].
#[derive(Debug, Clone, PartialEq)]
pub struct LoadOutcome {
    pub store: RecordingStore,
    pub import: ImportReport,
}

/// Result of [`RecordingStore::open`].
#[derive(Debug, Clone, PartialEq)]
pub struct OpenOutcome {
    pub store: RecordingStore,
    pub import: ImportReport,
    pub recovery: RecoveryReport,
}

/// The whole recording domain store. Unknown JSON fields are ignored, every
/// missing non-essential field falls back to a default, but the document as a
/// whole must carry an explicit supported `schema_version` and all required
/// arrays (enforced by [`RecordingStore::load`], not by serde alone). Version 1
/// documents are normalized on load as described in [`SCHEMA_VERSION`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingStore {
    pub schema_version: u32,
    /// One-time gate for importing the active engine's legacy room file.
    pub legacy_rooms_imported: bool,
    /// One-time gate for the removed legacy `live.json` history import. Set
    /// only by [`super::legacy_live::import_legacy_live`] (or when `live.json`
    /// is absent) in the same store write as the imported rows. Older store
    /// files omit it and deserialize as `false`.
    pub legacy_live_imported: bool,
    pub rooms: Vec<Room>,
    pub sessions: Vec<LiveSession>,
    pub attempts: Vec<RecordingAttempt>,
    pub media_files: Vec<MediaFile>,
    /// One session-bound danmaku capture per LiveSession (at most one).
    /// Old stores without it load with an empty list.
    #[serde(default)]
    pub danmaku_sessions: Vec<DanmakuSession>,
    /// Per-video-segment XML bindings. Old stores without this array load with
    /// an empty list.
    #[serde(default)]
    pub danmaku_bindings: Vec<DanmakuBinding>,
}

impl Default for RecordingStore {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            legacy_rooms_imported: false,
            legacy_live_imported: false,
            rooms: Vec::new(),
            sessions: Vec::new(),
            attempts: Vec::new(),
            media_files: Vec::new(),
            danmaku_sessions: Vec::new(),
            danmaku_bindings: Vec::new(),
        }
    }
}

/// The legacy roster file that belongs to the active engine, if any.
/// Mesio and FFmpeg share the in-process managed room pool, so both import the
/// same legacy roster.
fn legacy_room_file(engine: EngineKind) -> Option<&'static str> {
    match engine {
        EngineKind::Ffmpeg | EngineKind::Mesio | EngineKind::BililiveFlv => Some(FFMPEG_ROOMS_FILE),
        EngineKind::Bililive => Some(V2_ROOMS_FILE),
    }
}

fn invalid_store(path: &Path, message: impl Into<String>) -> StoreError {
    StoreError::InvalidStore {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

/// Strict parse of a legacy room list. Any malformed row rejects the whole
/// file, so a partially understood file is never imported and then sealed.
/// Unknown fields are tolerated; missing/empty `name`/`title` and
/// `auto_record` default, matching the old row shape.
fn parse_legacy_rooms(text: &str) -> Result<Vec<LegacyManagedRoom>, String> {
    let value: Value = serde_json::from_str(text).map_err(|err| err.to_string())?;
    let items = match value {
        Value::Array(items) => items,
        _ => return Err("旧版直播间文件必须是 JSON 数组".to_string()),
    };
    let mut rooms = Vec::with_capacity(items.len());
    for (index, item) in items.into_iter().enumerate() {
        let position = index + 1;
        let object = item
            .as_object()
            .ok_or_else(|| format!("第 {position} 条记录不是对象"))?;
        let room_id = object
            .get("room_id")
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|room_id| *room_id != 0)
            .ok_or_else(|| format!("第 {position} 条记录缺少合法的 room_id"))?;
        let auto_record = match object.get("auto_record") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| format!("第 {position} 条记录的 auto_record 必须是布尔值"))?,
        };
        let name = match object.get("name") {
            None => String::new(),
            Some(value) => value
                .as_str()
                .ok_or_else(|| format!("第 {position} 条记录的 name 必须是字符串"))?
                .to_string(),
        };
        let title = match object.get("title") {
            None => String::new(),
            Some(value) => value
                .as_str()
                .ok_or_else(|| format!("第 {position} 条记录的 title 必须是字符串"))?
                .to_string(),
        };
        rooms.push(LegacyManagedRoom {
            room_id,
            auto_record,
            name,
            title,
        });
    }
    Ok(rooms)
}

/// Normalize a schema-1 store document in place.
///
/// The removed standalone danmaku domain is dropped: the top-level
/// `danmaku_captures` array, each `LiveSession.danmaku_captures` list, and every
/// `MediaFile` owned by `DanmakuCapture` (i.e. `owner.kind ==
/// "danmaku_capture"`). Their ids are also removed from session/attempt media
/// lists defensively. Every room, session, attempt, video row and other media
/// row is preserved byte-for-byte in meaning; session-bound
/// `danmaku_sessions`/`danmaku_bindings` (additive fields the version-1 schema
/// already allowed) are untouched. The document version becomes
/// [`SCHEMA_VERSION`]. Old XML files on disk are not touched (R10).
fn normalize_v1_store(value: &mut Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("danmaku_captures");
    let mut legacy_media_ids: HashSet<String> = HashSet::new();
    if let Some(Value::Array(media)) = object.get_mut("media_files") {
        media.retain(|row| {
            let legacy = row
                .get("owner")
                .and_then(Value::as_object)
                .and_then(|owner| owner.get("kind"))
                .and_then(Value::as_str)
                == Some("danmaku_capture");
            if legacy {
                if let Some(id) = row.get("id").and_then(Value::as_str) {
                    legacy_media_ids.insert(id.to_string());
                }
                false
            } else {
                true
            }
        });
    }
    for key in ["sessions", "attempts"] {
        let Some(Value::Array(rows)) = object.get_mut(key) else {
            continue;
        };
        for row in rows {
            let Some(entity) = row.as_object_mut() else {
                continue;
            };
            if key == "sessions" {
                entity.remove("danmaku_captures");
            }
            if let Some(Value::Array(ids)) = entity.get_mut("media_files") {
                ids.retain(|id| {
                    id.as_str()
                        .is_none_or(|id| !legacy_media_ids.contains(id))
                });
            }
        }
    }
    object.insert("schema_version".to_string(), Value::from(SCHEMA_VERSION));
}

impl RecordingStore {
    /// Parse a store document (schema/array/type checks + schema-1
    /// normalization) WITHOUT running the entity invariant validation.
    ///
    /// Returns the store and whether a schema-1 document was normalized by
    /// dropping its legacy standalone danmaku fields. Only the tolerant `open`
    /// path uses this, to run repair/recovery before validation; `load` and
    /// `save` stay strict.
    fn parse_text(path: &Path, text: &str) -> Result<(Self, bool), StoreError> {
        let mut value: Value = serde_json::from_str(text).map_err(|err| StoreError::Json {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        let Some(object) = value.as_object() else {
            return Err(invalid_store(path, "顶层必须是 JSON 对象"));
        };
        let Some(raw_version) = object.get("schema_version") else {
            return Err(invalid_store(path, "缺少 schema_version"));
        };
        let Some(version) = raw_version.as_u64() else {
            return Err(invalid_store(path, "schema_version 必须是整数"));
        };
        // Version 2 is current. Version 1 is the schema written before the
        // legacy standalone danmaku capture removal; it is normalized below
        // and saved as version 2. Everything else is rejected untouched.
        if version != 1 && version != u64::from(SCHEMA_VERSION) {
            return Err(StoreError::UnsupportedSchema {
                found: version.min(u64::from(u32::MAX)) as u32,
                supported: SCHEMA_VERSION,
            });
        }
        for field in REQUIRED_ARRAYS {
            match object.get(field) {
                Some(Value::Array(_)) => {}
                Some(_) => return Err(invalid_store(path, format!("字段 {field} 必须是数组"))),
                None => return Err(invalid_store(path, format!("缺少数组字段 {field}"))),
            }
        }
        if let Some(marker) = object.get("legacy_rooms_imported") {
            if !marker.is_boolean() {
                return Err(invalid_store(path, "legacy_rooms_imported 必须是布尔值"));
            }
        }
        if let Some(marker) = object.get("legacy_live_imported") {
            if !marker.is_boolean() {
                return Err(invalid_store(path, "legacy_live_imported 必须是布尔值"));
            }
        }
        let migrated = version == 1;
        if migrated {
            normalize_v1_store(&mut value);
        }

        let store: Self = serde_json::from_value(value).map_err(|err| StoreError::Json {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        Ok((store, migrated))
    }

    /// Parse and validate a store document without writing anything.
    ///
    /// Returns the store and whether a schema-1 document was normalized by
    /// dropping its legacy standalone danmaku fields (the caller must persist
    /// the result to complete the upgrade to [`SCHEMA_VERSION`]).
    fn from_text(path: &Path, text: &str) -> Result<(Self, bool), StoreError> {
        let (store, migrated) = Self::parse_text(path, text)?;
        let violations = store.validate();
        if !violations.is_empty() {
            return Err(StoreError::InvalidInvariants {
                path: path.to_path_buf(),
                violations,
            });
        }
        Ok((store, migrated))
    }

    fn read(path: &Path) -> Result<(Self, bool), StoreError> {
        let text = fs::read_to_string(path).map_err(|err| StoreError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        Self::from_text(path, &text)
    }

    fn read_unvalidated(path: &Path) -> Result<(Self, bool), StoreError> {
        let text = fs::read_to_string(path).map_err(|err| StoreError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        Self::parse_text(path, &text)
    }

    /// Load the store, creating it if missing. On the first successful load
    /// the active engine's legacy room file is imported once; later loads
    /// never re-import, even if legacy files later change or reappear.
    ///
    /// A legacy read/parse failure is **not** an error for the store: the
    /// store stays usable and `LoadOutcome.import.error` explains what failed.
    /// The one-time gate stays open so the next call retries. A corrupt or
    /// foreign **store** file, in contrast, is rejected with an error and left
    /// byte-for-byte untouched.
    ///
    /// Startup recovery is not run here; use [`Self::open`] for
    /// load + legacy import + recover + persist.
    pub fn load(
        data_dir: &Path,
        preferred_engine: EngineKind,
    ) -> Result<LoadOutcome, StoreError> {
        let path = store_path(data_dir);
        if path.exists() && !path.is_file() {
            return Err(invalid_store(&path, "录制存储路径存在但不是文件"));
        }
        let existed = path.is_file();
        let (mut store, migrated) = if existed {
            let (store, migrated) = Self::read(&path)?;
            (store, migrated)
        } else {
            (Self::default(), false)
        };
        let mut dirty = !existed || migrated;

        let was_imported = store.legacy_rooms_imported;
        let import = store.import_legacy_once(data_dir, preferred_engine);
        if store.legacy_rooms_imported && !was_imported {
            dirty = true;
        }
        if import.rooms_added > 0 {
            dirty = true;
        }
        if store.prune_finished_sessions(FINISHED_SESSION_HISTORY_LIMIT) > 0 {
            dirty = true;
        }
        if dirty {
            store.save(data_dir)?;
        }
        Ok(LoadOutcome { store, import })
    }

    /// Persist atomically to `<data_dir>/recording/store.json`.
    ///
    /// The current schema version is always written. An inconsistent store is
    /// refused with [`StoreError::InvalidInvariants`] and nothing is written,
    /// so invalid references/duplicates can never be persisted.
    pub fn save(&self, data_dir: &Path) -> Result<(), StoreError> {
        let path = store_path(data_dir);
        let violations = self.validate();
        if !violations.is_empty() {
            return Err(StoreError::InvalidInvariants {
                path,
                violations,
            });
        }
        let mut snapshot = self.clone();
        snapshot.schema_version = SCHEMA_VERSION;
        write_json(&path, &snapshot).map_err(|err| StoreError::Io {
            path,
            message: err.to_string(),
        })
    }

    /// Bound the durable history by dropping the oldest ended sessions together
    /// with their attempts, media files, danmaku sessions and bindings. Active
    /// sessions are never removed. Returns the number of removed sessions so
    /// callers can decide whether to persist.
    ///
    /// Callers that mutate a live store should invoke this before `save`.
    pub fn prune_finished_sessions(&mut self, keep_recent: usize) -> usize {
        let mut ended: Vec<(DateTime<Utc>, String)> = self
            .sessions
            .iter()
            .filter(|session| session.state == LiveSessionState::Ended)
            .map(|session| {
                (
                    session.ended_at.unwrap_or(session.updated_at),
                    session.id.clone(),
                )
            })
            .collect();
        let session_removed = if ended.len() > keep_recent {
            ended.sort_by(|left, right| left.0.cmp(&right.0));
            let remove_count = ended.len() - keep_recent;
            let remove: std::collections::HashSet<String> = ended
                .into_iter()
                .take(remove_count)
                .map(|(_, id)| id)
                .collect();
            // M4: retained temp XML files of failed bindings in pruned sessions
            // would otherwise become unreferenced leftovers that the recovery
            // sweep (which scans surviving media parents) can never find. Clean
            // them up here, but only regular `.xml.tmp` files inside a
            // `.loom-danmaku` directory.
            for binding in self
                .danmaku_bindings
                .iter()
                .filter(|binding| remove.contains(&binding.session_id))
            {
                if let Some(temp) = binding.temp_path.as_deref() {
                    let _ = remove_retained_danmaku_temp(temp);
                }
            }
            self.sessions.retain(|session| !remove.contains(&session.id));
            self.attempts.retain(|attempt| !remove.contains(&attempt.session_id));
            self.media_files.retain(|media| !remove.contains(&media.session_id));
            self.danmaku_sessions.retain(|session| !remove.contains(&session.session_id));
            self.danmaku_bindings.retain(|binding| !remove.contains(&binding.session_id));
            remove_count
        } else {
            0
        };
        session_removed
    }

    /// Load/create, run startup recovery, and persist the store if recovery
    /// changed anything. The returned outcome surfaces both the one-time import
    /// report and the recovery report.
    ///
    /// A store that fails ONLY the entity invariant check (for example a
    /// pre-fix state where an Ended session still has an active DanmakuSession
    /// / open bindings, or a Completed attempt has an accepted video without a
    /// binding) is re-parsed without validation and goes through repair +
    /// recovery before validation and save, instead of disabling recording
    /// history/config for the whole process. Stores that are still invalid
    /// after repair + recovery are rejected untouched exactly as before.
    pub fn open(
        data_dir: &Path,
        preferred_engine: EngineKind,
        now: DateTime<Utc>,
    ) -> Result<OpenOutcome, StoreError> {
        let loaded = match Self::load(data_dir, preferred_engine) {
            Ok(loaded) => loaded,
            Err(StoreError::InvalidInvariants { .. }) => {
                return Self::open_repairing(data_dir, preferred_engine, now);
            }
            Err(err) => return Err(err),
        };
        let LoadOutcome {
            mut store,
            import,
        } = loaded;
        let mut recovery = store.recover_after_restart(now);
        // Session-bound XML recovery needs the real filesystem (salvage,
        // no-clobber promote, quarantine/orphan cleanup), so it runs after the
        // pure state pass. The state pass closes accepted videos and fails
        // empty/missing ones; this pass then binds the XML outcome to that
        // verified video state.
        let xml_recovery = store.recover_danmaku_bindings(now);
        recovery += xml_recovery;
        let pruned = store.prune_finished_sessions(FINISHED_SESSION_HISTORY_LIMIT);
        if recovery.changed() || pruned > 0 {
            store.save(data_dir)?;
        }
        Ok(OpenOutcome {
            store,
            import,
            recovery,
        })
    }

    /// Tolerant `open` fallback for pre-fix invariant failures: parse without
    /// entity validation, repair known inconsistencies, run the normal recovery
    /// passes, then validate. Nothing is saved unless the repaired store is
    /// valid; an unrepairable store is rejected and left byte-for-byte
    /// untouched (the same guarantee as the strict path).
    fn open_repairing(
        data_dir: &Path,
        preferred_engine: EngineKind,
        now: DateTime<Utc>,
    ) -> Result<OpenOutcome, StoreError> {
        let path = store_path(data_dir);
        if !path.is_file() {
            // The strict load only fails with InvalidInvariants for an existing
            // file; be defensive against a concurrent removal.
            return Self::load(data_dir, preferred_engine)
                .map(|loaded| OpenOutcome {
                    store: loaded.store,
                    import: loaded.import,
                    recovery: RecoveryReport::default(),
                });
        }
        let (mut store, migrated) = Self::read_unvalidated(&path)?;
        let repaired = store.repair_inconsistent_state(now);
        let mut recovery = store.recover_after_restart(now);
        // Validate the state XML recovery is expected to be able to produce
        // BEFORE touching any XML file. `recover_danmaku_bindings` renames,
        // promotes, quarantines and deletes temp XML files, so a store that
        // will still be rejected (for example a dangling reference elsewhere)
        // must never reach it. Project every non-terminal binding to the
        // terminal shape recovery resolves it to: Sealed when its video is
        // accepted and its XML media is already Closed, otherwise Failed plus
        // a Failed XML media row.
        {
            let mut projected = store.clone();
            for binding in &mut projected.danmaku_bindings {
                if binding.state.is_terminal() {
                    continue;
                }
                let video_accepted = projected
                    .media_files
                    .iter()
                    .find(|media| media.id == binding.video_media_id)
                    .is_some_and(|media| {
                        media.kind == MediaFileKind::Video
                            && media.state == MediaFileState::Closed
                            && media.size_bytes > 0
                    });
                let xml_closed = projected
                    .media_files
                    .iter()
                    .find(|media| media.id == binding.xml_media_id)
                    .is_some_and(|media| media.state == MediaFileState::Closed);
                binding.state = if video_accepted && xml_closed {
                    DanmakuBindingState::Sealed
                } else {
                    DanmakuBindingState::Failed
                };
                if let Some(xml) = projected
                    .media_files
                    .iter_mut()
                    .find(|media| media.id == binding.xml_media_id)
                {
                    if !xml.state.is_terminal() {
                        let _ = xml.fail(now, "待恢复的弹幕 XML");
                    }
                }
            }
            let violations = projected.validate();
            if !violations.is_empty() {
                let actual = store.validate();
                return Err(StoreError::InvalidInvariants {
                    path,
                    violations: if actual.is_empty() { violations } else { actual },
                });
            }
        }
        recovery += store.recover_danmaku_bindings(now);
        let violations = store.validate();
        if !violations.is_empty() {
            return Err(StoreError::InvalidInvariants { path, violations });
        }
        let mut dirty = migrated || repaired > 0;
        let was_imported = store.legacy_rooms_imported;
        let import = store.import_legacy_once(data_dir, preferred_engine);
        if store.legacy_rooms_imported && !was_imported {
            dirty = true;
        }
        if import.rooms_added > 0 {
            dirty = true;
        }
        let pruned = store.prune_finished_sessions(FINISHED_SESSION_HISTORY_LIMIT);
        if recovery.changed() || pruned > 0 || dirty {
            store.save(data_dir)?;
        }
        Ok(OpenOutcome {
            store,
            import,
            recovery,
        })
    }

    /// Move the current store file aside for diagnosis. The original bytes are
    /// preserved under `recording/store.invalid-<uuid>.json`. Returns the new
    /// path. Callers normally invoke this after `load`/`open` returned an
    /// `InvalidStore`, `InvalidInvariants` or `Json` error.
    pub fn quarantine_store(data_dir: &Path) -> Result<PathBuf, StoreError> {
        let path = store_path(data_dir);
        if !path.is_file() {
            return Err(StoreError::Io {
                path,
                message: "没有可隔离的录制存储文件".to_string(),
            });
        }
        let target = path.with_file_name(format!(
            "store.invalid-{}.json",
            uuid::Uuid::new_v4().simple()
        ));
        fs::rename(&path, &target).map_err(|err| StoreError::Io {
            path,
            message: format!("无法隔离录制存储：{err}"),
        })?;
        Ok(target)
    }

    /// One-time import of the active engine's legacy roster.
    ///
    /// The gate (`legacy_rooms_imported`) is sealed only after a successful
    /// read+parse+merge. A failed read/parse leaves it open, returns an
    /// `ImportReport` with `error`, and does not modify the pool. Missing
    /// legacy file means success with zero rooms. This method does not save;
    /// [`Self::load`] does. Calling it again after a successful pass returns
    /// `already_imported = true` and reads nothing.
    pub fn import_legacy_once(
        &mut self,
        data_dir: &Path,
        preferred_engine: EngineKind,
    ) -> ImportReport {
        if self.legacy_rooms_imported {
            return ImportReport {
                already_imported: true,
                ..ImportReport::default()
            };
        }
        let Some(file_name) = legacy_room_file(preferred_engine) else {
            return ImportReport::default();
        };
        let path = data_dir.join(file_name);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                self.legacy_rooms_imported = true;
                return ImportReport::default();
            }
            Err(err) => {
                return ImportReport {
                    error: Some(format!(
                        "无法读取旧版直播间文件 {}：{err}",
                        path.display()
                    )),
                    ..ImportReport::default()
                };
            }
        };
        let rooms = match parse_legacy_rooms(&text) {
            Ok(rooms) => rooms,
            Err(message) => {
                return ImportReport {
                    error: Some(format!(
                        "旧版直播间文件 {} 无法使用：{message}",
                        path.display()
                    )),
                    ..ImportReport::default()
                };
            }
        };

        let report = self.merge_legacy_rooms(&rooms);
        self.legacy_rooms_imported = true;
        report
    }

    /// Pure additive merge of legacy rows into the pool. Existing rooms are
    /// never overwritten. Rows with `room_id == 0` are ignored with a warning;
    /// duplicate ids within the batch keep the first row and warn about the
    /// rest. Repeated calls with the same input are therefore idempotent.
    pub fn merge_legacy_rooms(&mut self, rooms: &[LegacyManagedRoom]) -> ImportReport {
        let now = Utc::now();
        let mut report = ImportReport::default();
        let mut seen_in_batch: HashSet<u32> = HashSet::new();
        for legacy in rooms {
            if legacy.room_id == 0 {
                report
                    .warnings
                    .push("忽略旧版直播间记录：直播间号为 0".to_string());
                continue;
            }
            if !seen_in_batch.insert(legacy.room_id) {
                report.warnings.push(format!(
                    "旧版直播间 {} 重复出现，已忽略后续记录",
                    legacy.room_id
                ));
                continue;
            }
            if self.rooms.iter().any(|room| room.room_id == legacy.room_id) {
                report.rooms_skipped_existing += 1;
                continue;
            }
            self.rooms.push(Room {
                room_id: legacy.room_id,
                auto_record: legacy.auto_record,
                name: legacy.name.clone(),
                title: legacy.title.clone(),
                created_at: now,
                updated_at: now,
                ..Room::default()
            });
            report.rooms_added += 1;
        }
        report
    }

    /// Repair known pre-fix inconsistencies so a store written by an older
    /// build can be recovered instead of being rejected before recovery runs.
    ///
    /// This does NOT weaken validation: newly written stores still go through
    /// `save`'s strict invariant check, and `open` only persists a repaired
    /// store when it validates after repair + recovery. Two known pre-fix
    /// states are handled:
    ///
    /// * a `Completed` attempt owning a `Closed` non-empty video with no
    ///   `DanmakuBinding` while its LiveSession has a session-bound
    ///   `DanmakuSession` (the old H4 bug: the recording completed without
    ///   XML). A terminal `Failed` binding plus its same-base `.xml`
    ///   `MediaFile` (state `Failed`, no file is created on disk) is backfilled
    ///   so history and the "XML missing" evidence are preserved;
    /// * a `Stopped` `DanmakuSession` missing `ended_at`/`stop_reason` (old M3
    ///   rows) gets the session end time (or `now`) and `Interrupted`.
    ///
    /// Returns the number of repaired items.
    pub fn repair_inconsistent_state(&mut self, now: DateTime<Utc>) -> usize {
        let mut repaired = 0usize;
        // (a) Stopped DanmakuSession rows missing the M3 fields.
        let session_end: HashMap<String, DateTime<Utc>> = self
            .sessions
            .iter()
            .map(|session| {
                (
                    session.id.clone(),
                    session.ended_at.unwrap_or(session.updated_at),
                )
            })
            .collect();
        for danmaku in &mut self.danmaku_sessions {
            if danmaku.state != DanmakuSessionState::Stopped {
                continue;
            }
            if danmaku.ended_at.is_none() {
                danmaku.ended_at = Some(
                    session_end
                        .get(danmaku.session_id.as_str())
                        .copied()
                        .unwrap_or(now),
                );
                repaired += 1;
            }
            if danmaku.stop_reason.is_none() {
                danmaku.stop_reason = Some(DanmakuSessionStopReason::Interrupted);
                repaired += 1;
            }
        }
        // (b) Backfill terminal Failed bindings for Completed attempts'
        // accepted videos when the LiveSession has session-bound danmaku.
        let missing: Vec<String> = {
            let session_by_id: HashMap<&str, &LiveSession> = self
                .sessions
                .iter()
                .map(|session| (session.id.as_str(), session))
                .collect();
            let mut missing = Vec::new();
            for attempt in &self.attempts {
                if attempt.state != AttemptState::Completed {
                    continue;
                }
                let Some(session) = session_by_id.get(attempt.session_id.as_str()) else {
                    continue;
                };
                let Some(danmaku_session_id) = session.danmaku_session.as_deref() else {
                    continue;
                };
                if !self.danmaku_sessions.iter().any(|danmaku| {
                    danmaku.id == danmaku_session_id && danmaku.session_id == session.id
                }) {
                    continue;
                }
                for video in self.media_files.iter().filter(|media| {
                    media.kind == MediaFileKind::Video
                        && media.state == MediaFileState::Closed
                        && media.size_bytes > 0
                        && matches!(
                            &media.owner,
                            MediaFileOwner::Attempt(owner) if owner == &attempt.id
                        )
                        && media.session_id == session.id
                }) {
                    missing.push(video.id.clone());
                }
            }
            missing
        };
        for video_media_id in missing {
            if self.backfill_failed_binding_for_video(
                &video_media_id,
                now,
                "历史数据修复：完成尝试的视频缺少弹幕绑定，已补记失败（未生成 XML）",
            ) {
                repaired += 1;
            }
        }
        repaired
    }

    /// Backfill one terminal `Failed` `DanmakuBinding` plus its same-base
    /// `.xml` `MediaFile` row (state `Failed`; no file is created on disk) for
    /// an accepted (`Closed`, non-empty) video that has no binding yet.
    ///
    /// The shape matches [`Self::repair_inconsistent_state`]'s pre-fix repair:
    /// the rows are linked to the owning attempt, LiveSession and
    /// `DanmakuSession`, and the error records the missing XML evidence
    /// without fabricating an XML file. Returns `true` when rows were added;
    /// the caller persists (and `save` still validates the result).
    pub fn backfill_failed_binding_for_video(
        &mut self,
        video_media_id: &str,
        now: DateTime<Utc>,
        error: &str,
    ) -> bool {
        if self
            .danmaku_bindings
            .iter()
            .any(|binding| binding.video_media_id == video_media_id)
        {
            return false;
        }
        let Some(video) = self
            .media_files
            .iter()
            .find(|media| media.id == video_media_id)
            .cloned()
        else {
            return false;
        };
        if video.kind != MediaFileKind::Video
            || video.state != MediaFileState::Closed
            || video.size_bytes == 0
        {
            return false;
        }
        let MediaFileOwner::Attempt(attempt_id) = &video.owner;
        let Some(attempt) = self
            .attempts
            .iter()
            .find(|attempt| &attempt.id == attempt_id && attempt.session_id == video.session_id)
            .cloned()
        else {
            return false;
        };
        let Some(danmaku_session_id) = self
            .sessions
            .iter()
            .find(|session| session.id == video.session_id)
            .and_then(|session| session.danmaku_session.clone())
        else {
            return false;
        };
        if !self.danmaku_sessions.iter().any(|danmaku| {
            danmaku.id == danmaku_session_id && danmaku.session_id == video.session_id
        }) {
            return false;
        }
        let ordinal = self
            .danmaku_bindings
            .iter()
            .filter(|binding| binding.session_id == video.session_id)
            .map(|binding| binding.ordinal.saturating_add(1))
            .max()
            .unwrap_or(0);
        let xml_media_id = uuid::Uuid::new_v4().to_string();
        let binding_id = uuid::Uuid::new_v4().to_string();
        let xml_path = Path::new(&video.path).with_extension("xml");
        let relative = Path::new(&video.relative_path)
            .with_extension("xml")
            .to_string_lossy()
            .replace('\\', "/");
        let mut xml = MediaFile::new(
            xml_media_id.clone(),
            video.session_id.clone(),
            MediaFileOwner::attempt(attempt.id.clone()),
            MediaFileKind::Danmaku,
            xml_path.to_string_lossy().into_owned(),
            relative,
            now,
        );
        xml.segment_index = video.segment_index;
        let _ = xml.fail(now, error);
        self.media_files.push(xml);
        if let Some(slot) = self
            .attempts
            .iter_mut()
            .find(|slot| slot.id == attempt.id)
        {
            if !slot.media_files.contains(&xml_media_id) {
                slot.media_files.push(xml_media_id.clone());
            }
        }
        if let Some(session) = self
            .sessions
            .iter_mut()
            .find(|session| session.id == video.session_id)
        {
            if !session.media_files.contains(&xml_media_id) {
                session.media_files.push(xml_media_id.clone());
            }
        }
        self.danmaku_bindings.push(DanmakuBinding {
            id: binding_id.clone(),
            session_id: video.session_id.clone(),
            danmaku_session_id: danmaku_session_id.clone(),
            attempt_id: attempt.id.clone(),
            engine: attempt.engine,
            ordinal,
            video_media_id: video.id.clone(),
            xml_media_id,
            state: DanmakuBindingState::Failed,
            anchor_quality: crate::recording::DanmakuAnchorQuality::Observed,
            anchor_tick_ms: 0,
            anchor_unix_ms: video.opened_at.timestamp_millis(),
            opened_at: video.opened_at,
            closed_at: Some(now),
            error: Some(error.to_string()),
            ..Default::default()
        });
        if let Some(danmaku) = self
            .danmaku_sessions
            .iter_mut()
            .find(|danmaku| danmaku.id == danmaku_session_id)
        {
            if !danmaku.bindings.contains(&binding_id) {
                danmaku.bindings.push(binding_id);
            }
        }
        true
    }

    /// Validate entity identities, uniqueness, ownership and references.
    /// An empty result means the store is internally consistent.
    ///
    /// Checked invariants:
    /// - room ids are non-zero and unique;
    /// - all entity ids are non-empty and unique per collection, media paths
    ///   are non-empty;
    /// - at most one non-ended `LiveSession` per room;
    /// - every session/attempt/media-file/danmaku reference resolves and
    ///   belongs to the same session/room it claims;
    /// - a `Completed` attempt owns at least one `Closed` media file.
    ///
    /// Sessions deliberately do not require their `room_id` to still be in the
    /// pool: removing a room must not invalidate recording history.
    pub fn validate(&self) -> Vec<StoreViolation> {
        let mut violations = Vec::new();

        let mut room_ids: HashSet<u32> = HashSet::new();
        for room in &self.rooms {
            if room.room_id == 0 {
                violations.push(StoreViolation::new(
                    "invalid_room_id",
                    "直播间池中存在 room_id 为 0 的房间",
                ));
            }
            if !room_ids.insert(room.room_id) {
                violations.push(StoreViolation::new(
                    "duplicate_room",
                    format!("直播间 {} 在房间池中重复出现", room.room_id),
                ));
            }
        }

        let mut session_by_id: HashMap<&str, &LiveSession> = HashMap::new();
        let mut active_sessions: HashMap<u32, &str> = HashMap::new();
        for session in &self.sessions {
            if session.id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    "LiveSession 缺少非空 id",
                ));
            }
            if session_by_id
                .insert(session.id.as_str(), session)
                .is_some()
            {
                violations.push(StoreViolation::new(
                    "duplicate_session",
                    format!("LiveSession id 重复：{}", session.id),
                ));
            }
            if session.room_id == 0 {
                violations.push(StoreViolation::new(
                    "invalid_room_id",
                    format!("LiveSession {} 的 room_id 为 0", session.id),
                ));
            }
            if session.state != LiveSessionState::Ended {
                if let Some(other) = active_sessions.insert(session.room_id, session.id.as_str())
                {
                    violations.push(StoreViolation::new(
                        "duplicate_active_session",
                        format!(
                            "直播间 {} 同时存在多个未结束会话：{} 与 {}",
                            session.room_id, other, session.id
                        ),
                    ));
                }
            }
        }

        let mut attempt_by_id: HashMap<&str, &RecordingAttempt> = HashMap::new();
        for attempt in &self.attempts {
            if attempt.id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    "RecordingAttempt 缺少非空 id",
                ));
            }
            if attempt_by_id
                .insert(attempt.id.as_str(), attempt)
                .is_some()
            {
                violations.push(StoreViolation::new(
                    "duplicate_attempt",
                    format!("RecordingAttempt id 重复：{}", attempt.id),
                ));
            }
            if attempt.room_id == 0 {
                violations.push(StoreViolation::new(
                    "invalid_room_id",
                    format!("RecordingAttempt {} 的 room_id 为 0", attempt.id),
                ));
            }
            match session_by_id.get(attempt.session_id.as_str()) {
                None => violations.push(StoreViolation::new(
                    "dangling_session_reference",
                    format!(
                        "RecordingAttempt {} 引用了不存在的 LiveSession {}",
                        attempt.id, attempt.session_id
                    ),
                )),
                Some(session) if session.room_id != attempt.room_id => {
                    violations.push(StoreViolation::new(
                        "mismatched_session_room",
                        format!(
                            "RecordingAttempt {} 的 room_id {} 与 LiveSession {} 的 room_id {} 不一致",
                            attempt.id, attempt.room_id, session.id, session.room_id
                        ),
                    ));
                }
                Some(_) => {}
            }
        }

        let mut file_by_id: HashMap<&str, &MediaFile> = HashMap::new();
        for file in &self.media_files {
            if file.id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    "MediaFile 缺少非空 id",
                ));
            }
            if file_by_id.insert(file.id.as_str(), file).is_some() {
                violations.push(StoreViolation::new(
                    "duplicate_media_file",
                    format!("MediaFile id 重复：{}", file.id),
                ));
            }
            if file.path.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_media_path",
                    format!("MediaFile {} 缺少非空 path", file.id),
                ));
            }
        }

        // Ownership references from media files back to their owner entity.
        for file in &self.media_files {
            match &file.owner {
                MediaFileOwner::Attempt(attempt_id) => {
                    match attempt_by_id.get(attempt_id.as_str()) {
                        None => violations.push(StoreViolation::new(
                            "dangling_attempt_reference",
                            format!(
                                "MediaFile {} 的 owner 引用了不存在的 RecordingAttempt {}",
                                file.id, attempt_id
                            ),
                        )),
                        Some(attempt) if attempt.session_id != file.session_id => {
                            violations.push(StoreViolation::new(
                                "mismatched_session",
                                format!(
                                    "MediaFile {} 的会话 {} 与所属 RecordingAttempt {} 的会话 {} 不一致",
                                    file.id, file.session_id, attempt.id, attempt.session_id
                                ),
                            ));
                        }
                        Some(_) => {}
                    }
                    if !file.session_id.is_empty()
                        && !session_by_id.contains_key(file.session_id.as_str())
                    {
                        violations.push(StoreViolation::new(
                            "dangling_session_reference",
                            format!(
                                "MediaFile {} 引用了不存在的 LiveSession {}",
                                file.id, file.session_id
                            ),
                        ));
                    }
                }
            }
        }

        // Attempt -> media references and completion evidence.
        for attempt in &self.attempts {
            for file_id in &attempt.media_files {
                match file_by_id.get(file_id.as_str()) {
                    None => violations.push(StoreViolation::new(
                        "dangling_media_reference",
                        format!(
                            "RecordingAttempt {} 引用了不存在的 MediaFile {}",
                            attempt.id, file_id
                        ),
                    )),
                    Some(file) => {
                        if file.session_id != attempt.session_id {
                            violations.push(StoreViolation::new(
                                "mismatched_session",
                                format!(
                                    "RecordingAttempt {} 的媒体 {} 属于其他会话 {}",
                                    attempt.id, file.id, file.session_id
                                ),
                            ));
                        }
                        if !matches!(
                            &file.owner,
                            MediaFileOwner::Attempt(owner) if owner == &attempt.id
                        ) {
                            violations.push(StoreViolation::new(
                                "mismatched_owner",
                                format!(
                                    "RecordingAttempt {} 的媒体 {} 的 owner 不是该尝试",
                                    attempt.id, file.id
                                ),
                            ));
                        }
                    }
                }
            }
            if attempt.state == AttemptState::Completed {
                let has_closed = self.media_files.iter().any(|file| {
                    matches!(
                        &file.owner,
                        MediaFileOwner::Attempt(owner) if owner == &attempt.id
                    ) && file.kind == MediaFileKind::Video
                        && file.state == MediaFileState::Closed
                });
                if !has_closed {
                    violations.push(StoreViolation::new(
                        "completed_without_closed_media",
                        format!(
                            "RecordingAttempt {} 标记为 Completed，但没有属于它的 Closed 媒体文件",
                            attempt.id
                        ),
                    ));
                }
                // R6 completion barrier: an attempt is not complete until every
                // accepted segment's XML seal is terminally Sealed or Failed.
                if let Some(binding) = self.danmaku_bindings.iter().find(|binding| {
                    binding.attempt_id == attempt.id && !binding.state.is_terminal()
                }) {
                    violations.push(StoreViolation::new(
                        "completed_with_unsealed_danmaku",
                        format!(
                            "RecordingAttempt {} 标记为 Completed，但弹幕绑定 {} 仍为 {}",
                            attempt.id,
                            binding.id,
                            binding.state.as_str()
                        ),
                    ));
                }
            }
        }

        // Session -> entity references.
        for session in &self.sessions {
            for attempt_id in &session.attempts {
                match attempt_by_id.get(attempt_id.as_str()) {
                    None => violations.push(StoreViolation::new(
                        "dangling_attempt_reference",
                        format!(
                            "LiveSession {} 引用了不存在的 RecordingAttempt {}",
                            session.id, attempt_id
                        ),
                    )),
                    Some(attempt)
                        if attempt.session_id != session.id
                            || attempt.room_id != session.room_id =>
                    {
                        violations.push(StoreViolation::new(
                            "mismatched_session",
                            format!(
                                "LiveSession {} 引用的 RecordingAttempt {} 属于其他会话/直播间",
                                session.id, attempt.id
                            ),
                        ));
                    }
                    Some(_) => {}
                }
            }
            for file_id in &session.media_files {
                match file_by_id.get(file_id.as_str()) {
                    None => violations.push(StoreViolation::new(
                        "dangling_media_reference",
                        format!(
                            "LiveSession {} 引用了不存在的 MediaFile {}",
                            session.id, file_id
                        ),
                    )),
                    Some(file) if file.session_id != session.id => {
                        violations.push(StoreViolation::new(
                            "mismatched_session",
                            format!(
                                "LiveSession {} 引用的 MediaFile {} 属于其他会话 {}",
                                session.id, file.id, file.session_id
                            ),
                        ));
                    }
                    Some(_) => {}
                }
            }
        }

        // ---- Session-bound danmaku: DanmakuSession / DanmakuBinding --------
        let mut danmaku_session_by_id: HashMap<&str, &DanmakuSession> = HashMap::new();
        let mut danmaku_session_by_live: HashMap<&str, &str> = HashMap::new();
        for danmaku in &self.danmaku_sessions {
            if danmaku.id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    "DanmakuSession 缺少非空 id",
                ));
            }
            if danmaku_session_by_id
                .insert(danmaku.id.as_str(), danmaku)
                .is_some()
            {
                violations.push(StoreViolation::new(
                    "duplicate_danmaku_session",
                    format!("DanmakuSession id 重复：{}", danmaku.id),
                ));
            }
            if danmaku.room_id == 0 {
                violations.push(StoreViolation::new(
                    "invalid_room_id",
                    format!("DanmakuSession {} 的 room_id 为 0", danmaku.id),
                ));
            }
            if danmaku.session_id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    format!("DanmakuSession {} 缺少所属 LiveSession", danmaku.id),
                ));
            }
            match session_by_id.get(danmaku.session_id.as_str()) {
                None => violations.push(StoreViolation::new(
                    "dangling_session_reference",
                    format!(
                        "DanmakuSession {} 引用了不存在的 LiveSession {}",
                        danmaku.id, danmaku.session_id
                    ),
                )),
                Some(live) if live.room_id != danmaku.room_id => {
                    violations.push(StoreViolation::new(
                        "mismatched_session_room",
                        format!(
                            "DanmakuSession {} 的 room_id {} 与 LiveSession {} 的 room_id {} 不一致",
                            danmaku.id, danmaku.room_id, live.id, live.room_id
                        ),
                    ));
                }
                Some(live) => {
                    if live.danmaku_session.as_deref() != Some(danmaku.id.as_str()) {
                        violations.push(StoreViolation::new(
                            "mismatched_danmaku_session",
                            format!(
                                "DanmakuSession {} 不是 LiveSession {} 的 danmaku_session",
                                danmaku.id, live.id
                            ),
                        ));
                    }
                }
            }
            if let Some(previous) = danmaku_session_by_live
                .insert(danmaku.session_id.as_str(), danmaku.id.as_str())
            {
                violations.push(StoreViolation::new(
                    "duplicate_danmaku_session",
                    format!(
                        "LiveSession {} 同时存在多个 DanmakuSession：{} 与 {}",
                        danmaku.session_id, previous, danmaku.id
                    ),
                ));
            }
        }
        for session in &self.sessions {
            let Some(danmaku_id) = session.danmaku_session.as_deref() else {
                continue;
            };
            if danmaku_id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    format!("LiveSession {} 的 danmaku_session 为空", session.id),
                ));
                continue;
            }
            match danmaku_session_by_id.get(danmaku_id) {
                None => violations.push(StoreViolation::new(
                    "dangling_danmaku_reference",
                    format!(
                        "LiveSession {} 引用了不存在的 DanmakuSession {}",
                        session.id, danmaku_id
                    ),
                )),
                Some(danmaku)
                    if danmaku.session_id != session.id || danmaku.room_id != session.room_id =>
                {
                    violations.push(StoreViolation::new(
                        "mismatched_session",
                        format!(
                            "LiveSession {} 引用的 DanmakuSession {} 属于其他会话/直播间",
                            session.id, danmaku.id
                        ),
                    ));
                }
                Some(_) => {}
            }
        }

        let mut binding_by_id: HashMap<&str, &DanmakuBinding> = HashMap::new();
        let mut bound_video_ids: HashSet<&str> = HashSet::new();
        let mut xml_binding_by_media: HashMap<&str, &str> = HashMap::new();
        let mut ordinal_keys: HashSet<(&str, u32)> = HashSet::new();
        let mut open_binding_by_danmaku: HashMap<&str, &str> = HashMap::new();
        for binding in &self.danmaku_bindings {
            if binding.id.trim().is_empty() {
                violations.push(StoreViolation::new(
                    "empty_identity",
                    "DanmakuBinding 缺少非空 id",
                ));
            }
            if binding_by_id
                .insert(binding.id.as_str(), binding)
                .is_some()
            {
                violations.push(StoreViolation::new(
                    "duplicate_danmaku_binding",
                    format!("DanmakuBinding id 重复：{}", binding.id),
                ));
            }
            if !ordinal_keys.insert((binding.session_id.as_str(), binding.ordinal)) {
                violations.push(StoreViolation::new(
                    "duplicate_binding_ordinal",
                    format!(
                        "LiveSession {} 中弹幕绑定 ordinal {} 重复",
                        binding.session_id, binding.ordinal
                    ),
                ));
            }
            let live = session_by_id.get(binding.session_id.as_str());
            if live.is_none() {
                violations.push(StoreViolation::new(
                    "dangling_session_reference",
                    format!(
                        "DanmakuBinding {} 引用了不存在的 LiveSession {}",
                        binding.id, binding.session_id
                    ),
                ));
            }
            match danmaku_session_by_id.get(binding.danmaku_session_id.as_str()) {
                None => violations.push(StoreViolation::new(
                    "dangling_danmaku_reference",
                    format!(
                        "DanmakuBinding {} 引用了不存在的 DanmakuSession {}",
                        binding.id, binding.danmaku_session_id
                    ),
                )),
                Some(danmaku) if danmaku.session_id != binding.session_id => {
                    violations.push(StoreViolation::new(
                        "mismatched_session",
                        format!(
                            "DanmakuBinding {} 的会话 {} 与 DanmakuSession {} 的会话 {} 不一致",
                            binding.id,
                            binding.session_id,
                            danmaku.id,
                            danmaku.session_id
                        ),
                    ));
                }
                Some(danmaku)
                    if live.is_some_and(|live| live.room_id != danmaku.room_id) =>
                {
                    violations.push(StoreViolation::new(
                        "mismatched_session_room",
                        format!(
                            "DanmakuBinding {} 的 DanmakuSession {} 与直播间不一致",
                            binding.id, danmaku.id
                        ),
                    ));
                }
                Some(_) => {}
            }
            match attempt_by_id.get(binding.attempt_id.as_str()) {
                None => violations.push(StoreViolation::new(
                    "dangling_attempt_reference",
                    format!(
                        "DanmakuBinding {} 引用了不存在的 RecordingAttempt {}",
                        binding.id, binding.attempt_id
                    ),
                )),
                Some(attempt) if attempt.session_id != binding.session_id => {
                    violations.push(StoreViolation::new(
                        "mismatched_session",
                        format!(
                            "DanmakuBinding {} 的会话 {} 与尝试 {} 的会话 {} 不一致",
                            binding.id,
                            binding.session_id,
                            attempt.id,
                            attempt.session_id
                        ),
                    ));
                }
                Some(_) => {}
            }
            let video = file_by_id.get(binding.video_media_id.as_str()).copied();
            let xml = file_by_id.get(binding.xml_media_id.as_str()).copied();
            match video {
                None => violations.push(StoreViolation::new(
                    "dangling_media_reference",
                    format!(
                        "DanmakuBinding {} 引用了不存在的视频 MediaFile {}",
                        binding.id, binding.video_media_id
                    ),
                )),
                Some(media) => {
                    if media.kind != MediaFileKind::Video
                        || !matches!(&media.owner, MediaFileOwner::Attempt(owner) if owner == &binding.attempt_id)
                        || media.session_id != binding.session_id
                    {
                        violations.push(StoreViolation::new(
                            "invalid_danmaku_binding_video",
                            format!(
                                "DanmakuBinding {} 的视频媒体 {} 不是本尝试的 Video 文件",
                                binding.id, media.id
                            ),
                        ));
                    }
                    if !bound_video_ids.insert(media.id.as_str()) {
                        violations.push(StoreViolation::new(
                            "duplicate_binding_video",
                            format!(
                                "视频 MediaFile {} 被多个 DanmakuBinding 引用",
                                media.id
                            ),
                        ));
                    }
                }
            }
            match xml {
                None => violations.push(StoreViolation::new(
                    "dangling_media_reference",
                    format!(
                        "DanmakuBinding {} 引用了不存在的 XML MediaFile {}",
                        binding.id, binding.xml_media_id
                    ),
                )),
                Some(media) => {
                    if media.kind != MediaFileKind::Danmaku
                        || !matches!(&media.owner, MediaFileOwner::Attempt(owner) if owner == &binding.attempt_id)
                        || media.session_id != binding.session_id
                    {
                        violations.push(StoreViolation::new(
                            "invalid_danmaku_binding_xml",
                            format!(
                                "DanmakuBinding {} 的 XML 媒体 {} 不是本尝试的 Danmaku 文件",
                                binding.id, media.id
                            ),
                        ));
                    }
                    if xml_binding_by_media
                        .insert(media.id.as_str(), binding.id.as_str())
                        .is_some()
                    {
                        violations.push(StoreViolation::new(
                            "duplicate_binding_xml",
                            format!("XML MediaFile {} 被多个 DanmakuBinding 引用", media.id),
                        ));
                    }
                    if let Some(video) = video {
                        let expected = Path::new(&video.path).with_extension("xml");
                        if Path::new(&media.path) != expected.as_path() {
                            violations.push(StoreViolation::new(
                                "danmaku_path_not_same_base",
                                format!(
                                    "DanmakuBinding {} 的 XML 路径 {} 不是视频 {} 的同名 .xml 路径",
                                    binding.id, media.path, video.path
                                ),
                            ));
                        }
                    }
                }
            }
            let xml_state = xml.map(|media| media.state);
            match binding.state {
                DanmakuBindingState::Sealed => {
                    let video_closed = video.is_some_and(|media| media.state == MediaFileState::Closed);
                    let xml_closed = xml_state == Some(MediaFileState::Closed);
                    if !video_closed || !xml_closed {
                        violations.push(StoreViolation::new(
                            "binding_state_mismatch",
                            format!(
                                "Sealed 的 DanmakuBinding {} 需要视频与 XML 媒体均为 Closed",
                                binding.id
                            ),
                        ));
                    }
                }
                DanmakuBindingState::Failed => {
                    if xml_state == Some(MediaFileState::Closed) {
                        violations.push(StoreViolation::new(
                            "binding_state_mismatch",
                            format!(
                                "Failed 的 DanmakuBinding {} 的 XML 媒体不能是 Closed",
                                binding.id
                            ),
                        ));
                    }
                }
                DanmakuBindingState::Open
                | DanmakuBindingState::Draining
                | DanmakuBindingState::Sealing => {
                    if xml_state.is_some_and(MediaFileState::is_terminal) {
                        violations.push(StoreViolation::new(
                            "binding_state_mismatch",
                            format!(
                                "未终结的 DanmakuBinding {} 的 XML 媒体已是终态",
                                binding.id
                            ),
                        ));
                    }
                }
            }
            if binding.state == DanmakuBindingState::Open
                && open_binding_by_danmaku
                    .insert(binding.danmaku_session_id.as_str(), binding.id.as_str())
                    .is_some()
            {
                violations.push(StoreViolation::new(
                    "multiple_open_bindings",
                    format!(
                        "DanmakuSession {} 同时存在多个 Open 的 DanmakuBinding",
                        binding.danmaku_session_id
                    ),
                ));
            }
            if let (Some(attempt), Some(xml)) = (attempt_by_id.get(binding.attempt_id.as_str()), xml) {
                if !attempt.media_files.contains(&xml.id) {
                    violations.push(StoreViolation::new(
                        "mismatched_media_link",
                        format!(
                            "RecordingAttempt {} 的 media_files 未列出绑定的 XML 媒体 {}",
                            attempt.id, xml.id
                        ),
                    ));
                }
            }
            if let (Some(session), Some(xml)) = (live, xml) {
                if !session.media_files.contains(&xml.id) {
                    violations.push(StoreViolation::new(
                        "mismatched_media_link",
                        format!(
                            "LiveSession {} 的 media_files 未列出绑定的 XML 媒体 {}",
                            session.id, xml.id
                        ),
                    ));
                }
            }
        }
        for danmaku in &self.danmaku_sessions {
            for binding_id in &danmaku.bindings {
                match binding_by_id.get(binding_id.as_str()) {
                    None => violations.push(StoreViolation::new(
                        "dangling_binding_reference",
                        format!(
                            "DanmakuSession {} 引用了不存在的 DanmakuBinding {}",
                            danmaku.id, binding_id
                        ),
                    )),
                    Some(binding) if binding.danmaku_session_id != danmaku.id => {
                        violations.push(StoreViolation::new(
                            "mismatched_danmaku_session",
                            format!(
                                "DanmakuSession {} 引用的 DanmakuBinding {} 属于其他弹幕会话 {}",
                                danmaku.id, binding.id, binding.danmaku_session_id
                            ),
                        ));
                    }
                    Some(_) => {}
                }
            }
        }
        for binding in &self.danmaku_bindings {
            if let Some(danmaku) = danmaku_session_by_id.get(binding.danmaku_session_id.as_str()) {
                if !danmaku.bindings.contains(&binding.id) {
                    violations.push(StoreViolation::new(
                        "binding_not_listed",
                        format!(
                            "DanmakuBinding {} 未列在 DanmakuSession {} 的 bindings 中",
                            binding.id, danmaku.id
                        ),
                    ));
                }
            }
        }
        // Every attempt-owned Danmaku media row must belong to exactly one
        // binding.
        for file in &self.media_files {
            if file.kind == MediaFileKind::Danmaku
                && !xml_binding_by_media.contains_key(file.id.as_str())
            {
                violations.push(StoreViolation::new(
                    "unbound_danmaku_media",
                    format!("Danmaku MediaFile {} 未被任何 DanmakuBinding 引用", file.id),
                ));
            }
        }

        // M3: session-level barrier. A Stopped DanmakuSession always carries
        // ended_at and stop_reason; an Ended LiveSession that has a
        // DanmakuSession requires that session to be Stopped and every one of
        // its bindings to be terminal. Sessions without a danmaku_session (old
        // stores, external engines, danmaku-disabled sessions) are unaffected.
        for danmaku in &self.danmaku_sessions {
            if danmaku.state == DanmakuSessionState::Stopped
                && (danmaku.ended_at.is_none() || danmaku.stop_reason.is_none())
            {
                violations.push(StoreViolation::new(
                    "stopped_danmaku_missing_reason",
                    format!(
                        "已停止的 DanmakuSession {} 缺少 ended_at 或 stop_reason",
                        danmaku.id
                    ),
                ));
            }
        }
        for session in &self.sessions {
            let Some(danmaku_id) = session.danmaku_session.as_deref() else {
                continue;
            };
            let Some(danmaku) = danmaku_session_by_id.get(danmaku_id) else {
                continue;
            };
            if session.state != LiveSessionState::Ended {
                continue;
            }
            if danmaku.state != DanmakuSessionState::Stopped {
                violations.push(StoreViolation::new(
                    "ended_session_with_active_danmaku",
                    format!(
                        "已结束的 LiveSession {} 的 DanmakuSession {} 仍为 {}",
                        session.id,
                        danmaku.id,
                        danmaku.state.as_str()
                    ),
                ));
            }
            for binding in self
                .danmaku_bindings
                .iter()
                .filter(|binding| binding.danmaku_session_id == danmaku.id)
            {
                if !binding.state.is_terminal() {
                    violations.push(StoreViolation::new(
                        "ended_session_with_open_binding",
                        format!(
                            "已结束的 LiveSession {} 仍有未终结的 DanmakuBinding {}（{}）",
                            session.id,
                            binding.id,
                            binding.state.as_str()
                        ),
                    ));
                }
            }
        }
        // H4: a Completed attempt whose LiveSession has session-bound danmaku
        // must have a binding for every Closed non-empty Video it owns. This
        // catches a single-file attempt that would otherwise complete with no
        // XML at all.
        for attempt in &self.attempts {
            if attempt.state != AttemptState::Completed {
                continue;
            }
            let has_danmaku = session_by_id
                .get(attempt.session_id.as_str())
                .is_some_and(|session| session.danmaku_session.is_some());
            if !has_danmaku {
                continue;
            }
            for file in &self.media_files {
                if file.kind == MediaFileKind::Video
                    && file.state == MediaFileState::Closed
                    && file.size_bytes > 0
                    && matches!(&file.owner, MediaFileOwner::Attempt(owner) if owner == &attempt.id)
                    && !bound_video_ids.contains(file.id.as_str())
                {
                    violations.push(StoreViolation::new(
                        "completed_video_without_danmaku_binding",
                        format!(
                            "RecordingAttempt {} 已完成，但视频片段 {} 没有 DanmakuBinding",
                            attempt.id, file.id
                        ),
                    ));
                }
            }
        }

        violations
    }

    /// Repair state left behind by an unclean shutdown. Uses the filesystem to
    /// observe sizes for non-terminal media files.
    ///
    /// - Live/Ending sessions become Ended with `Interrupted`.
    /// - Non-terminal attempts become Failed with `Interrupted`.
    /// - Non-terminal media files: regular non-empty files become Closed (size
    ///   refreshed), empty files and non-file paths become Failed, definitely
    ///   missing files become Missing, and files whose state cannot be probed
    ///   due to a transient I/O error are left untouched and counted as
    ///   `media_files_unresolved`.
    /// - Non-terminal session-bound `DanmakuSession`s become Stopped with
    ///   `Interrupted` (their bindings are resolved afterwards by
    ///   [`Self::recover_danmaku_bindings`]).
    ///
    /// The pass is idempotent: running it again reports no changes.
    pub fn recover_after_restart(&mut self, now: DateTime<Utc>) -> RecoveryReport {
        self.recover_after_restart_with(now, observe_media_path)
    }

    /// Same as [`Self::recover_after_restart`] with an injectable file
    /// observation function. `Unavailable` results never mutate a file.
    pub fn recover_after_restart_with<F>(
        &mut self,
        now: DateTime<Utc>,
        observe: F,
    ) -> RecoveryReport
    where
        F: Fn(&str) -> FileObservation,
    {
        let mut report = RecoveryReport::default();
        // Session-bound XML rows are resolved by `recover_danmaku_bindings`,
        // which can verify the binding and run the temp-XML salvage/promote/
        // quarantine policy. The generic file loop must not close or fail them
        // based on the temp-less final path alone.
        let binding_owned_xml: HashSet<&str> = self
            .danmaku_bindings
            .iter()
            .map(|binding| binding.xml_media_id.as_str())
            .collect();

        for session in &mut self.sessions {
            if !session.state.is_terminal()
                && session.end(LiveEndReason::Interrupted, now).is_ok()
            {
                report.sessions_ended += 1;
            }
        }

        for attempt in &mut self.attempts {
            if !attempt.state.is_terminal()
                && attempt
                    .interrupt("应用上次退出时录制尝试尚未结束，已标记为中断", now)
                    .is_ok()
            {
                report.attempts_interrupted += 1;
            }
        }

        for file in &mut self.media_files {
            if file.state.is_terminal() {
                continue;
            }
            if binding_owned_xml.contains(file.id.as_str()) {
                continue;
            }
            let observation = observe(&file.path);
            let finalizing = file.state == MediaFileState::Finalizing;
            match observation {
                FileObservation::Unavailable { .. } => {
                    // The path may still be perfectly fine; never turn a
                    // temporary permission/sharing error into Missing/Failed.
                    report.media_files_unresolved += 1;
                }
                FileObservation::File { size_bytes } if size_bytes > 0 => {
                    if !finalizing && file.begin_finalizing().is_err() {
                        report.media_files_unresolved += 1;
                        continue;
                    }
                    if file.close(now, size_bytes, None).is_ok() {
                        report.media_files_closed += 1;
                    }
                }
                FileObservation::File { .. } => {
                    if !finalizing && file.begin_finalizing().is_err() {
                        report.media_files_unresolved += 1;
                        continue;
                    }
                    if file.fail(now, "录制文件为空，已标记为失败").is_ok() {
                        report.media_files_failed += 1;
                    }
                }
                FileObservation::NotAFile => {
                    if !finalizing && file.begin_finalizing().is_err() {
                        report.media_files_unresolved += 1;
                        continue;
                    }
                    if file
                        .fail(now, "录制路径存在但不是普通文件，已标记为失败")
                        .is_ok()
                    {
                        report.media_files_failed += 1;
                    }
                }
                FileObservation::Missing => {
                    if !finalizing && file.begin_finalizing().is_err() {
                        report.media_files_unresolved += 1;
                        continue;
                    }
                    if file
                        .mark_missing(now, "重启恢复时未找到录制文件")
                        .is_ok()
                    {
                        report.media_files_missing += 1;
                    }
                }
            }
        }

        // Session-bound danmaku transport sessions never survive a restart.
        // The bindings are resolved afterwards by `recover_danmaku_bindings`.
        for danmaku in &mut self.danmaku_sessions {
            if !danmaku.state.is_terminal()
                && danmaku
                    .stop(DanmakuSessionStopReason::Interrupted, now)
                    .is_ok()
            {
                report.danmaku_sessions_stopped += 1;
            }
        }

        report
    }

    /// Resolve non-terminal `DanmakuBinding`s against the filesystem. This is
    /// the binding-aware half of startup recovery and must run after the video
    /// media states were reconciled (so an accepted non-empty video is
    /// `Closed`) and before new recordings start.
    ///
    /// * A non-terminal binding whose video was accepted/non-empty publishes
    ///   the temp XML only through `recover_temp_xml`'s
    ///   `InterruptedAcceptedVideo` policy (salvage or adopt an existing
    ///   complete final); otherwise the binding and XML media fail.
    /// * A binding whose video is missing/empty/failed never publishes XML:
    ///   its temp is deleted, binding and XML media become `Failed`.
    /// * Retained temps of terminal failed bindings get one diagnostic
    ///   `.failed[.N]` sibling; the normal `.xml` path is never touched.
    /// * Leftover `.loom-danmaku/*.xml.tmp` files not referenced by a binding
    ///   are removed.
    ///
    /// Idempotent: a second pass reports no changes.
    pub fn recover_danmaku_bindings(&mut self, now: DateTime<Utc>) -> RecoveryReport {
        let mut report = RecoveryReport::default();
        let pending: Vec<DanmakuBinding> = self
            .danmaku_bindings
            .iter()
            .filter(|binding| !binding.state.is_terminal())
            .cloned()
            .collect();
        for binding in pending {
            let video = self
                .media_files
                .iter()
                .find(|media| media.id == binding.video_media_id)
                .cloned();
            let xml = self
                .media_files
                .iter()
                .find(|media| media.id == binding.xml_media_id)
                .cloned();
            let (Some(video), Some(xml)) = (video, xml) else {
                if let Some(slot) = self
                    .danmaku_bindings
                    .iter_mut()
                    .find(|slot| slot.id == binding.id)
                {
                    slot.state = DanmakuBindingState::Failed;
                    slot.closed_at = Some(now);
                    slot.error = Some("恢复时找不到绑定的视频或 XML 媒体记录".to_string());
                }
                report.danmaku_bindings_recovered += 1;
                continue;
            };
            let accepted = video.kind == MediaFileKind::Video
                && video.state == MediaFileState::Closed
                && video.size_bytes > 0;
            let final_path = PathBuf::from(&xml.path);
            let fallback_temp = temp_xml_path_for(Path::new(&video.path), &binding.id)
                .unwrap_or_else(|_| final_path.with_extension("xml.tmp"));
            let temp_path = binding
                .temp_path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or(fallback_temp);
            let identity =
                RecoveryBinding::new(binding.session_id.clone(), binding.id.clone());
            let mut sealed = false;
            let mut rows = 0u64;
            let mut bytes = 0u64;
            let mut error: Option<String> = None;
            if accepted {
                let request =
                    RecoveryRequest::interrupted_accepted_video(&temp_path, &final_path, identity);
                match recover_temp_xml(&request) {
                    Ok(TempRecoveryOutcome::Salvaged {
                        size_bytes,
                        rows: kept,
                        ..
                    }) => {
                        sealed = true;
                        rows = kept;
                        bytes = size_bytes;
                        report.xml_salvaged += 1;
                    }
                    Ok(TempRecoveryOutcome::AdoptedExisting {
                        size_bytes,
                        rows: kept,
                        ..
                    }) => {
                        sealed = true;
                        rows = kept;
                        bytes = size_bytes;
                    }
                    Ok(outcome) => {
                        error = Some(format!(
                            "视频有效，但弹幕 XML 无法恢复：{}",
                            describe_temp_recovery_outcome(&outcome)
                        ));
                    }
                    Err(err) => {
                        error = Some(format!("视频有效，但弹幕 XML 恢复失败：{err}"));
                        report.xml_recovery_errors += 1;
                    }
                }
            } else {
                // Never publish XML for a missing/empty/unaccepted video.
                let mut cleanup_error = None;
                match fs::remove_file(&temp_path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == ErrorKind::NotFound => {}
                    Err(err) => {
                        cleanup_error = Some(err.to_string());
                        report.xml_recovery_errors += 1;
                    }
                }
                error = Some(match cleanup_error {
                    Some(detail) => format!(
                        "视频分段在重启恢复时未通过校验（状态 {}），且无法删除临时弹幕文件：{detail}",
                        video.state.as_str()
                    ),
                    None => format!(
                        "视频分段在重启恢复时未通过校验（状态 {}），未发布弹幕 XML",
                        video.state.as_str()
                    ),
                });
            }
            let temp_exists = temp_path.is_file();
            if sealed {
                if let Some(media) = self
                    .media_files
                    .iter_mut()
                    .find(|media| media.id == binding.xml_media_id)
                {
                    if !media.state.is_terminal() {
                        if matches!(
                            media.state,
                            MediaFileState::Opening | MediaFileState::Writing
                        ) {
                            let _ = media.begin_finalizing();
                        }
                        if media.state == MediaFileState::Finalizing {
                            let _ = media.close(now, bytes.max(1), None);
                        }
                    }
                    media.error = None;
                }
            } else if let Some(media) = self
                .media_files
                .iter_mut()
                .find(|media| media.id == binding.xml_media_id)
            {
                if !media.state.is_terminal() {
                    let _ = media.fail(
                        now,
                        error
                            .clone()
                            .unwrap_or_else(|| "弹幕 XML 恢复失败".to_string()),
                    );
                }
            }
            if let Some(slot) = self
                .danmaku_bindings
                .iter_mut()
                .find(|slot| slot.id == binding.id)
            {
                slot.state = if sealed {
                    DanmakuBindingState::Sealed
                } else {
                    DanmakuBindingState::Failed
                };
                slot.closed_at = Some(now);
                slot.rows = if sealed { rows } else { 0 };
                slot.bytes = bytes;
                slot.error = error;
                slot.temp_path = if temp_exists {
                    Some(temp_path.to_string_lossy().into_owned())
                } else {
                    None
                };
            }
            report.danmaku_bindings_recovered += 1;
        }

        // Diagnostic-only salvage for terminal failed bindings whose temp was
        // retained. One diagnostic sibling at most: a repeated pass skips a
        // binding that already has a `.failed*` sibling.
        let failed: Vec<DanmakuBinding> = self
            .danmaku_bindings
            .iter()
            .filter(|binding| binding.state == DanmakuBindingState::Failed)
            .cloned()
            .collect();
        for binding in failed {
            let Some(temp) = binding
                .temp_path
                .as_deref()
                .filter(|path| !path.trim().is_empty())
                .map(PathBuf::from)
            else {
                continue;
            };
            if !temp.is_file() {
                continue;
            }
            let Some(xml) = self
                .media_files
                .iter()
                .find(|media| media.id == binding.xml_media_id)
            else {
                continue;
            };
            let final_path = PathBuf::from(&xml.path);
            if failed_diagnostic_exists(&final_path) {
                continue;
            }
            let request = RecoveryRequest::failed_diagnostic(
                &temp,
                &final_path,
                RecoveryBinding::new(binding.session_id.clone(), binding.id.clone()),
            );
            match recover_temp_xml(&request) {
                Ok(TempRecoveryOutcome::DiagnosticSalvaged { .. }) => {
                    report.xml_diagnostics_written += 1;
                }
                Ok(_) => {}
                Err(_) => report.xml_recovery_errors += 1,
            }
        }

        // Temp files with no binding record referencing them are orphans.
        let referenced: HashSet<PathBuf> = self
            .danmaku_bindings
            .iter()
            .filter_map(|binding| binding.temp_path.as_ref().map(PathBuf::from))
            .collect();
        let mut temp_dirs: HashSet<PathBuf> = HashSet::new();
        for media in &self.media_files {
            if media.path.trim().is_empty() {
                continue;
            }
            if let Some(parent) = Path::new(&media.path).parent() {
                let dir = parent.join(TEMP_XML_DIR_NAME);
                if dir.is_dir() {
                    temp_dirs.insert(dir);
                }
            }
        }
        for dir in temp_dirs {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !entry.file_name().to_string_lossy().ends_with(".xml.tmp") {
                    continue;
                }
                if referenced.contains(&path) {
                    continue;
                }
                if fs::remove_file(&path).is_ok() {
                    report.temp_orphans_removed += 1;
                }
            }
        }
        report
    }
}

/// Human-readable summary of a recovery outcome for the binding error field.
fn describe_temp_recovery_outcome(outcome: &TempRecoveryOutcome) -> String {
    match outcome {
        TempRecoveryOutcome::Salvaged { final_path, .. } => {
            format!("已从临时文件恢复 {}", final_path.display())
        }
        TempRecoveryOutcome::AdoptedExisting { final_path, .. } => {
            format!("已采用现有完整文件 {}", final_path.display())
        }
        TempRecoveryOutcome::DiagnosticSalvaged { diagnostic_path, .. } => {
            format!("仅生成了诊断文件 {}", diagnostic_path.display())
        }
        TempRecoveryOutcome::Nothing => "临时文件与最终文件都不存在".to_string(),
        TempRecoveryOutcome::Quarantined {
            temp_path,
            quarantine_path,
        } => format!(
            "临时文件 {} 无法修复，已隔离到 {}",
            temp_path.display(),
            quarantine_path.display()
        ),
        TempRecoveryOutcome::FinalConflict { final_path, detail } => {
            format!("最终文件 {} 存在但不可用（{detail}），未覆盖", final_path.display())
        }
        TempRecoveryOutcome::FinalBindingMismatch { final_path, detail } => format!(
            "最终文件 {} 存在但绑定不匹配（{detail}），未覆盖",
            final_path.display()
        ),
        TempRecoveryOutcome::TempBindingMismatch { temp_path, detail } => {
            format!("临时文件 {} 的绑定不匹配（{detail}）", temp_path.display())
        }
    }
}

/// Whether a `<final>.failed` or `<final>.failed.N` diagnostic sibling exists.
fn failed_diagnostic_exists(final_path: &Path) -> bool {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let Some(name) = final_path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let prefix = format!("{name}.failed");
    let Ok(entries) = fs::read_dir(parent) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let entry_name = entry.file_name();
        let Some(entry_name) = entry_name.to_str() else {
            return false;
        };
        entry_name == prefix
            || entry_name
                .strip_prefix(&format!("{prefix}."))
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
    })
}

fn observe_media_path(path: &str) -> FileObservation {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => FileObservation::File {
            size_bytes: meta.len(),
        },
        Ok(_) => FileObservation::NotAFile,
        Err(err) if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            FileObservation::Missing
        }
        Err(err) => FileObservation::Unavailable {
            message: err.to_string(),
        },
    }
}

/// Remove one retained danmaku temp file while pruning a session (M4). Only a
/// regular file named `*.xml.tmp` directly inside a `.loom-danmaku` directory is
/// ever removed; any other path is left untouched. Best effort.
fn remove_retained_danmaku_temp(path: &str) -> bool {
    let path = Path::new(path);
    if path
        .file_name()
        .and_then(|name| name.to_str())
        .is_none_or(|name| !name.ends_with(".xml.tmp"))
    {
        return false;
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent.file_name().and_then(|name| name.to_str()) != Some(TEMP_XML_DIR_NAME) {
        return false;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => fs::remove_file(path).is_ok(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::model::{
        AttemptEndCause, AttemptError, AttemptTrigger, DanmakuCaptureOptions, MediaFileKind,
        MediaFileOwner,
    };
    use std::path::PathBuf;

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "blt-recording-store-test-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_raw_store(dir: &Path, text: &str) {
        let path = store_path(dir);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
    }

    fn has_violation(violations: &[StoreViolation], code: &str) -> bool {
        violations.iter().any(|violation| violation.code == code)
    }

    fn sample_store() -> RecordingStore {
        let now = at(0);
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };

        let mut room = Room::new(5440, true, now);
        room.name = "主播".into();
        room.title = "标题".into();
        room.overrides.quality = Some(25_000);
        store.rooms.push(room);

        let mut session = LiveSession::start("s1", 5440, now);
        session.attempts.push("a1".into());
        session.media_files.push("f1".into());
        store.sessions.push(session);

        let mut attempt = RecordingAttempt::new(
            "a1",
            "s1",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            now,
        );
        attempt.media_files.push("f1".into());
        attempt.mark_running(at(1)).unwrap();
        store.attempts.push(attempt);

        let mut file = MediaFile::new(
            "f1",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            "C:/rec/a.flv",
            "a.flv",
            at(1),
        );
        file.mark_writing().unwrap();
        store.media_files.push(file);

        store
    }

    fn push_finished_session(store: &mut RecordingStore, id: &str, ended_at: DateTime<Utc>) {
        let started = ended_at - chrono::Duration::seconds(30);
        let attempt_id = format!("a-{id}");
        let media_id = format!("f-{id}");
        let mut session = LiveSession::start(id, 5440, started);
        session.attempts.push(attempt_id.clone());
        session.media_files.push(media_id.clone());
        let mut attempt = RecordingAttempt::new(
            attempt_id.clone(),
            id,
            5440,
            1,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            started,
        );
        attempt.media_files.push(media_id.clone());
        attempt.mark_running(started).unwrap();
        let mut media = MediaFile::new(
            media_id.clone(),
            id,
            MediaFileOwner::attempt(attempt_id.clone()),
            MediaFileKind::Video,
            format!("C:/rec/{id}.flv"),
            format!("{id}.flv"),
            started,
        );
        media.mark_writing().unwrap();
        media.begin_finalizing().unwrap();
        media.close(ended_at, 1024, Some(30.0)).unwrap();
        attempt.begin_finalizing(AttemptEndCause::EngineExited, ended_at).unwrap();
        attempt.complete(1, ended_at).unwrap();
        session.end(LiveEndReason::Offline, ended_at).unwrap();
        store.sessions.push(session);
        store.attempts.push(attempt);
        store.media_files.push(media);
    }

    #[test]
    fn prune_removes_only_oldest_ended_sessions_and_their_entities() {
        let mut store = sample_store();
        push_finished_session(&mut store, "old", at(100));
        push_finished_session(&mut store, "new", at(200));
        assert!(store.validate().is_empty(), "fixture must satisfy store invariants");
        assert_eq!(store.prune_finished_sessions(1), 1);
        assert_eq!(store.sessions.len(), 2, "one active + newest ended remains");
        assert!(store.sessions.iter().any(|session| session.id == "s1"));
        assert!(store.sessions.iter().any(|session| session.id == "new"));
        assert!(store.attempts.iter().all(|attempt| attempt.session_id != "old"));
        assert!(store.media_files.iter().all(|media| media.session_id != "old"));
        assert!(store.validate().is_empty());
        assert_eq!(store.prune_finished_sessions(1), 0);
        assert_eq!(store.prune_finished_sessions(0), 1, "ended history can be cleared while active stays");
        assert!(store.sessions.iter().any(|session| session.id == "s1"));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn loading_enforces_the_finished_history_bound_and_persists_the_trimmed_store() {
        let dir = TempDir::new();
        let mut store = sample_store();
        for index in 0..=FINISHED_SESSION_HISTORY_LIMIT {
            push_finished_session(
                &mut store,
                &format!("bulk-{index}"),
                at(1_000 + index as i64),
            );
        }
        store.save(dir.path()).unwrap();
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert_eq!(
            loaded.store.sessions.len(),
            FINISHED_SESSION_HISTORY_LIMIT + 1,
            "the active session is retained plus at most the configured ended-session bound"
        );
        assert!(loaded.store.sessions.iter().any(|session| session.id == "s1"));
        assert!(!loaded.store.sessions.iter().any(|session| session.id == "bulk-0"));
        assert!(loaded.store.validate().is_empty());
        let persisted = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert_eq!(persisted.store.sessions.len(), loaded.store.sessions.len());
    }

    #[test]
    fn store_roundtrips_through_json_without_losing_fields() {
        let dir = TempDir::new();
        let store = sample_store();
        assert!(store.validate().is_empty());
        store.save(dir.path()).unwrap();
        assert!(store_path(dir.path()).is_file());

        let loaded = RecordingStore::load(dir.path(), EngineKind::Bililive).unwrap();
        assert!(loaded.import.already_imported);
        assert_eq!(loaded.store, store);

        // JSON shape used by the UI/tests stays readable and compact.
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(store_path(dir.path())).unwrap()).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert_eq!(value["legacy_rooms_imported"], true);
        assert_eq!(value["rooms"][0]["room_id"], 5440);
        assert_eq!(value["rooms"][0]["overrides"]["quality"], 25_000);
        assert!(value["rooms"][0]["overrides"].get("engine").is_none());
        assert_eq!(value["media_files"][0]["owner"]["kind"], "attempt");
        assert_eq!(value["media_files"][0]["owner"]["id"], "a1");
        assert_eq!(value["attempts"][0]["trigger"], "auto");
        assert!(value.get("danmaku_captures").is_none());
        assert!(value["sessions"][0].get("danmaku_captures").is_none());
    }

    #[test]
    fn room_danmaku_account_override_round_trips_and_old_store_without_it_inherits() {
        let dir = TempDir::new();
        let mut store = sample_store();
        store.rooms[0].overrides.danmaku_enabled = Some(false);
        store.rooms[0].overrides.danmaku_account =
            Some(crate::recording::DanmakuAccountSelection::Account("acct-dm".into()));
        assert!(store.validate().is_empty());
        store.save(dir.path()).unwrap();

        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg)
            .unwrap()
            .store;
        assert_eq!(loaded, store);
        let value: Value =
            serde_json::from_str(&fs::read_to_string(store_path(dir.path())).unwrap()).unwrap();
        assert_eq!(value["schema_version"], 2, "the per-room account is additive");
        assert_eq!(
            value["rooms"][0]["overrides"]["danmaku_account"],
            serde_json::json!({"account": "acct-dm"})
        );
        assert_eq!(value["rooms"][0]["overrides"]["danmaku_enabled"], false);

        // An explicit anonymous override round-trips too.
        let mut anonymous = store.clone();
        anonymous.rooms[0].overrides.danmaku_account =
            Some(crate::recording::DanmakuAccountSelection::Anonymous);
        anonymous.save(dir.path()).unwrap();
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg)
            .unwrap()
            .store;
        assert_eq!(
            loaded.rooms[0].overrides.danmaku_account,
            Some(crate::recording::DanmakuAccountSelection::Anonymous)
        );

        // A store written before Phase 2a has no danmaku_account field: the
        // room inherits the global selection (None) and the old JSON loads.
        let mut old = serde_json::to_value(&store).unwrap();
        old["rooms"][0]["overrides"]
            .as_object_mut()
            .unwrap()
            .remove("danmaku_account");
        write_raw_store(dir.path(), &old.to_string());
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg)
            .unwrap()
            .store;
        assert_eq!(loaded.rooms[0].overrides.danmaku_account, None);
        assert_eq!(loaded.rooms[0].overrides.danmaku_enabled, Some(false));
        let mut expected = store;
        expected.rooms[0].overrides.danmaku_account = None;
        assert_eq!(loaded, expected);
    }

    #[test]
    fn v1_store_with_legacy_standalone_danmaku_loads_and_drops_only_legacy_rows() {
        let dir = TempDir::new();
        // Realistic schema-1 document: one ended session with a video and a
        // legacy standalone capture XML, one ended session that already uses
        // the additive session-bound arrays (written while the schema was
        // still 1), plus a linked legacy capture row.
        let fixture = serde_json::json!({
            "schema_version": 1,
            "legacy_rooms_imported": true,
            "rooms": [{"room_id": 5440, "auto_record": true, "name": "主播", "title": "标题"}],
            "sessions": [
                {
                    "id": "s-video", "room_id": 5440, "state": "ended",
                    "end_reason": "offline", "attempts": ["a-video"],
                    "media_files": ["v-video", "x-legacy"],
                    "danmaku_captures": ["d-legacy"]
                },
                {
                    "id": "s-bound", "room_id": 5441, "state": "ended",
                    "end_reason": "offline", "attempts": ["a-bound"],
                    "media_files": ["v-bound", "x-bound"],
                    "danmaku_captures": [], "danmaku_session": "ds-bound"
                }
            ],
            "attempts": [
                {
                    "id": "a-video", "session_id": "s-video", "room_id": 5440, "seq": 1,
                    "trigger": "auto", "engine": "ffmpeg", "state": "completed",
                    "media_files": ["v-video"]
                },
                {
                    "id": "a-bound", "session_id": "s-bound", "room_id": 5441, "seq": 1,
                    "trigger": "manual", "engine": "ffmpeg", "state": "completed",
                    "media_files": ["v-bound", "x-bound"]
                }
            ],
            "media_files": [
                {
                    "id": "v-video", "session_id": "s-video",
                    "owner": {"kind": "attempt", "id": "a-video"}, "kind": "video",
                    "state": "closed", "path": "C:/rec/a.flv", "relative_path": "a.flv",
                    "size_bytes": 128
                },
                {
                    "id": "x-legacy", "session_id": "",
                    "owner": {"kind": "danmaku_capture", "id": "d-legacy"},
                    "kind": "danmaku", "state": "closed",
                    "path": "C:/rec/danmaku/5440/a.xml",
                    "relative_path": "danmaku/5440/a.xml", "size_bytes": 64
                },
                {
                    "id": "v-bound", "session_id": "s-bound",
                    "owner": {"kind": "attempt", "id": "a-bound"}, "kind": "video",
                    "state": "closed", "path": "C:/rec/b.flv", "relative_path": "b.flv",
                    "size_bytes": 256
                },
                {
                    "id": "x-bound", "session_id": "s-bound",
                    "owner": {"kind": "attempt", "id": "a-bound"}, "kind": "danmaku",
                    "state": "closed", "path": "C:/rec/b.xml", "relative_path": "b.xml",
                    "size_bytes": 200
                }
            ],
            "danmaku_captures": [
                {
                    "id": "d-legacy", "session_id": "", "room_id": 5440,
                    "state": "stopped", "stop_reason": "disabled",
                    "media_files": ["x-legacy"]
                },
                {
                    "id": "d-linked", "session_id": "s-video", "room_id": 5440,
                    "state": "stopped", "stop_reason": "session_ended",
                    "media_files": []
                }
            ],
            "danmaku_sessions": [
                {
                    "id": "ds-bound", "session_id": "s-bound", "room_id": 5441,
                    "state": "stopped", "stop_reason": "session_ended",
                    "ended_at": "2026-12-26T12:05:00Z",
                    "bindings": ["b-bound"]
                }
            ],
            "danmaku_bindings": [
                {
                    "id": "b-bound", "session_id": "s-bound",
                    "danmaku_session_id": "ds-bound", "attempt_id": "a-bound",
                    "engine": "ffmpeg", "ordinal": 0, "video_media_id": "v-bound",
                    "xml_media_id": "x-bound", "state": "sealed",
                    "anchor_tick_ms": 1, "anchor_unix_ms": 1767000000000i64,
                    "rows": 2, "bytes": 200
                }
            ]
        });
        write_raw_store(dir.path(), &fixture.to_string());

        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        let store = &loaded.store;
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        assert_eq!(loaded.store.schema_version, SCHEMA_VERSION);
        // Video history, attempts and sessions survive; only legacy rows go.
        assert_eq!(store.sessions.len(), 2);
        assert_eq!(store.attempts.len(), 2);
        assert_eq!(
            store.media_files.len(),
            3,
            "legacy-owned XML is dropped; both videos and the bound XML stay"
        );
        assert!(store.media_files.iter().all(|media| media.id != "x-legacy"));
        assert_eq!(
            store.sessions[0].media_files,
            vec!["v-video".to_string()],
            "dangling reference to the dropped legacy XML is removed"
        );
        assert_eq!(store.attempts[0].media_files, vec!["v-video".to_string()]);
        // The session-bound domain is preserved and still valid.
        assert_eq!(store.danmaku_sessions.len(), 1);
        assert_eq!(store.danmaku_sessions[0].id, "ds-bound");
        assert_eq!(store.danmaku_bindings.len(), 1);
        assert_eq!(store.danmaku_bindings[0].state, DanmakuBindingState::Sealed);
        assert_eq!(store.sessions[1].danmaku_session.as_deref(), Some("ds-bound"));

        // load() persisted the normalized schema-2 document.
        let saved_text = fs::read_to_string(store_path(dir.path())).unwrap();
        let saved: Value = serde_json::from_str(&saved_text).unwrap();
        assert_eq!(saved["schema_version"], 2);
        assert!(saved.get("danmaku_captures").is_none());
        for session in saved["sessions"].as_array().unwrap() {
            assert!(session.get("danmaku_captures").is_none());
        }
        assert!(saved["media_files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|media| media["owner"]["kind"] != "danmaku_capture"));
        assert_eq!(saved["media_files"].as_array().unwrap().len(), 3);
        assert_eq!(saved["danmaku_bindings"].as_array().unwrap().len(), 1);

        // A second load is stable and no longer needs migration.
        let again = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap().store;
        assert_eq!(&again, store);
        assert!(again.validate().is_empty(), "{:?}", again.validate());
    }

    #[test]
    fn load_creates_and_persists_an_empty_store() {
        let dir = TempDir::new();
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(!loaded.import.already_imported);
        assert!(!loaded.import.failed());
        assert!(loaded.import.warnings.is_empty());
        assert!(loaded.store.legacy_rooms_imported);
        assert!(loaded.store.rooms.is_empty());
        assert!(store_path(dir.path()).is_file());

        let again = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(again.import.already_imported);
        assert_eq!(again.store, loaded.store);
    }

    #[test]
    fn only_the_active_engines_legacy_file_is_imported() {
        let ffmpeg_rooms = r#"[
            {"room_id":5440,"auto_record":true,"name":"FF主播","title":"FF标题"},
            {"room_id":100,"auto_record":true,"name":"仅FFmpeg","title":"F"}
        ]"#;
        let v2_rooms = r#"[
            {"room_id":5440,"auto_record":false,"name":"V2主播","title":"V2标题"},
            {"room_id":200,"auto_record":true,"name":"仅录播姬","title":"V2"}
        ]"#;

        // Active engine = FFmpeg: only ffmpeg-rooms.json is imported. Room 200
        // exists with auto_record=true only in the inactive v2 file and must
        // not be imported/activated.
        let dir = TempDir::new();
        fs::write(dir.path().join(FFMPEG_ROOMS_FILE), ffmpeg_rooms).unwrap();
        fs::write(dir.path().join(V2_ROOMS_FILE), v2_rooms).unwrap();
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(!loaded.import.failed());
        assert!(loaded.store.legacy_rooms_imported);
        assert_eq!(
            loaded
                .store
                .rooms
                .iter()
                .map(|room| room.room_id)
                .collect::<Vec<_>>(),
            vec![5440, 100]
        );
        let room = loaded
            .store
            .rooms
            .iter()
            .find(|room| room.room_id == 5440)
            .unwrap();
        assert!(room.auto_record);
        assert_eq!(room.name, "FF主播");
        assert_eq!(room.title, "FF标题");
        assert!(loaded.store.rooms.iter().all(|room| room.room_id != 200));

        // Changing/replacing legacy files later must not re-import.
        fs::write(
            dir.path().join(FFMPEG_ROOMS_FILE),
            r#"[{"room_id":999,"auto_record":true,"name":"新的","title":"新的"}]"#,
        )
        .unwrap();
        let again = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(again.import.already_imported);
        assert_eq!(again.store, loaded.store);
        assert!(again.store.rooms.iter().all(|room| room.room_id != 999));

        // The legacy files themselves are never modified by the app.
        assert!(fs::read_to_string(dir.path().join(FFMPEG_ROOMS_FILE))
            .unwrap()
            .contains("新的"));

        // Active engine = BililiveRecorder on a fresh data dir: only
        // v2-rooms.json is imported, and the FFmpeg-only room 100 is absent.
        let dir2 = TempDir::new();
        fs::write(dir2.path().join(FFMPEG_ROOMS_FILE), ffmpeg_rooms).unwrap();
        fs::write(dir2.path().join(V2_ROOMS_FILE), v2_rooms).unwrap();
        let loaded = RecordingStore::load(dir2.path(), EngineKind::Bililive).unwrap();
        assert_eq!(
            loaded
                .store
                .rooms
                .iter()
                .map(|room| room.room_id)
                .collect::<Vec<_>>(),
            vec![5440, 200]
        );
        let room = loaded
            .store
            .rooms
            .iter()
            .find(|room| room.room_id == 5440)
            .unwrap();
        assert!(!room.auto_record);
        assert_eq!(room.name, "V2主播");
        assert_eq!(room.title, "V2标题");
        assert!(loaded.store.rooms.iter().all(|room| room.room_id != 100));

        // Mesio shares FFmpeg's managed roster and imports it once.
        let dir3 = TempDir::new();
        fs::write(dir3.path().join(FFMPEG_ROOMS_FILE), ffmpeg_rooms).unwrap();
        fs::write(dir3.path().join(V2_ROOMS_FILE), v2_rooms).unwrap();
        let loaded = RecordingStore::load(dir3.path(), EngineKind::Mesio).unwrap();
        assert!(!loaded.import.failed());
        assert_eq!(
            loaded.store.rooms.iter().map(|room| room.room_id).collect::<Vec<_>>(),
            vec![5440, 100]
        );
        assert!(loaded.store.legacy_rooms_imported);

    // The embedded BililiveRecorder engine shares the managed FFmpeg roster too.
        let dir4 = TempDir::new();
        fs::write(dir4.path().join(FFMPEG_ROOMS_FILE), ffmpeg_rooms).unwrap();
        fs::write(dir4.path().join(V2_ROOMS_FILE), v2_rooms).unwrap();
        let loaded = RecordingStore::load(dir4.path(), EngineKind::BililiveFlv).unwrap();
        assert_eq!(
            loaded.store.rooms.iter().map(|room| room.room_id).collect::<Vec<_>>(),
            vec![5440, 100]
        );
        assert!(loaded.store.legacy_rooms_imported);
    }

    #[test]
    fn legacy_import_failures_leave_the_gate_open_and_are_reported() {
        let dir = TempDir::new();
        let legacy_path = dir.path().join(FFMPEG_ROOMS_FILE);

        // Corrupt JSON: store still loads, the report carries the failure, and
        // the one-time gate is not sealed.
        fs::write(&legacy_path, "{not json").unwrap();
        let first = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        let error = first.import.error.as_deref().unwrap_or_else(|| {
            panic!("corrupt legacy file must be reported");
        });
        assert!(error.contains("ffmpeg-rooms.json"), "{error}");
        assert!(first.import.failed());
        assert!(!first.import.already_imported);
        assert!(!first.store.legacy_rooms_imported);
        assert!(first.store.rooms.is_empty());
        // The app created its own new-format store; the legacy file is untouched.
        assert!(store_path(dir.path()).is_file());
        assert_eq!(fs::read_to_string(&legacy_path).unwrap(), "{not json");
        // The legacy file was not moved or deleted by the failed import.
        assert!(!dir.path().join(STORE_DIR).join(FFMPEG_ROOMS_FILE).exists());

        // Still broken: retried on the next load, still reported, still open.
        let second = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(second.import.failed());
        assert!(!second.store.legacy_rooms_imported);

        // A malformed row rejects the whole file: no partial import and no seal.
        fs::write(
            &legacy_path,
            r#"[
                {"room_id":5440,"auto_record":true,"name":"主播","title":"标题"},
                {"room_id":0,"auto_record":true,"name":"坏行","title":"坏行"}
            ]"#,
        )
        .unwrap();
        let third = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(third.import.failed());
        assert!(third.store.rooms.is_empty());
        assert!(!third.store.legacy_rooms_imported);

        // Fixed file: the next startup retries and succeeds, then seals.
        fs::write(
            &legacy_path,
            r#"[{"room_id":5440,"auto_record":true,"name":"主播","title":"标题"}]"#,
        )
        .unwrap();
        let fourth = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(!fourth.import.failed());
        assert_eq!(fourth.import.rooms_added, 1);
        assert!(fourth.store.legacy_rooms_imported);
        assert_eq!(fourth.store.rooms.len(), 1);
        assert_eq!(fourth.store.rooms[0].room_id, 5440);

        let fifth = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(fifth.import.already_imported);
        assert_eq!(fifth.store, fourth.store);
    }

    #[test]
    fn legacy_merge_never_overwrites_pool_rooms_and_is_idempotent() {
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };
        let mut manual = Room::new(5440, false, at(0));
        manual.name = "手动".into();
        store.rooms.push(manual);

        let rows = vec![
            LegacyManagedRoom {
                room_id: 5440,
                auto_record: true,
                name: "旧主播".into(),
                title: "旧标题".into(),
            },
            LegacyManagedRoom {
                room_id: 100,
                auto_record: true,
                name: "旧房间".into(),
                title: "旧".into(),
            },
            LegacyManagedRoom {
                room_id: 100,
                auto_record: false,
                name: "重复行".into(),
                title: "重复".into(),
            },
            LegacyManagedRoom {
                room_id: 0,
                auto_record: true,
                name: String::new(),
                title: String::new(),
            },
        ];
        let first = store.merge_legacy_rooms(&rows);
        assert_eq!(first.rooms_added, 1);
        assert_eq!(first.rooms_skipped_existing, 1);
        assert!(!first.already_imported);
        assert!(!first.failed());
        assert!(first
            .warnings
            .iter()
            .any(|warning| warning.contains("重复出现")));
        assert!(first
            .warnings
            .iter()
            .any(|warning| warning.contains("直播间号为 0")));

        // Pre-existing room keeps its value; only missing room 100 is added.
        let existing = store
            .rooms
            .iter()
            .find(|room| room.room_id == 5440)
            .unwrap();
        assert!(!existing.auto_record);
        assert_eq!(existing.name, "手动");
        let added = store
            .rooms
            .iter()
            .find(|room| room.room_id == 100)
            .unwrap();
        assert!(added.auto_record);
        assert_eq!(added.name, "旧房间");
        assert_eq!(store.rooms.len(), 2);

        let snapshot = store.clone();
        let second = store.merge_legacy_rooms(&rows);
        assert_eq!(second.rooms_added, 0);
        assert_eq!(second.rooms_skipped_existing, 2);
        assert_eq!(store, snapshot, "second merge must not change the pool");
        assert_eq!(store.rooms.len(), 2);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn open_surfaces_import_failures_without_sealing_or_blocking_startup() {
        let dir = TempDir::new();
        fs::write(dir.path().join(FFMPEG_ROOMS_FILE), "{not json").unwrap();

        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(0)).unwrap();
        assert!(outcome.import.failed());
        assert!(outcome
            .import
            .error
            .as_deref()
            .unwrap()
            .contains("ffmpeg-rooms.json"));
        assert!(!outcome.store.legacy_rooms_imported);
        assert!(!outcome.recovery.changed());
        assert!(outcome.store.rooms.is_empty());

        // The one-time gate is still open, so the next open retries and keeps
        // reporting the same actionable failure.
        let again = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(1)).unwrap();
        assert!(again.import.failed());
        assert!(!again.store.legacy_rooms_imported);
    }

    #[test]
    fn import_once_gate_is_sticky_and_survives_retries() {
        let dir = TempDir::new();
        fs::write(
            dir.path().join(FFMPEG_ROOMS_FILE),
            r#"[{"room_id":5440,"auto_record":true,"name":"主播","title":"标题"}]"#,
        )
        .unwrap();
        let mut store = RecordingStore::default();
        let first = store.import_legacy_once(dir.path(), EngineKind::Ffmpeg);
        assert!(!first.already_imported);
        assert_eq!(first.rooms_added, 1);
        assert!(!first.failed());
        assert!(store.legacy_rooms_imported);

        let snapshot = store.clone();
        let second = store.import_legacy_once(dir.path(), EngineKind::Bililive);
        assert!(second.already_imported);
        assert_eq!(second.rooms_added, 0);
        assert!(second.warnings.is_empty());
        assert_eq!(store, snapshot);

        // Even a newly appeared legacy file is not read after the gate closes.
        fs::write(
            dir.path().join(V2_ROOMS_FILE),
            r#"[{"room_id":999,"auto_record":true,"name":"x","title":"y"}]"#,
        )
        .unwrap();
        let third = store.import_legacy_once(dir.path(), EngineKind::Bililive);
        assert!(third.already_imported);
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store, snapshot);
    }

    #[test]
    fn invalid_store_files_are_rejected_without_overwriting() {
        let empty_arrays = r#""rooms":[],"sessions":[],"attempts":[],"media_files":[]"#;
        let cases = [
            ("empty object", "{}".to_string()),
            ("foreign object", r#"{"hello":"world"}"#.to_string()),
            (
                "missing arrays",
                r#"{"schema_version":2,"rooms":[],"sessions":[],"attempts":[]}"#
                    .to_string(),
            ),
            (
                "array of wrong type",
                r#"{"schema_version":2,"rooms":{},"sessions":[],"attempts":[],"media_files":[]}"#
                    .to_string(),
            ),
            ("top-level array", "[]".to_string()),
            (
                "missing schema_version with arrays",
                format!("{{{empty_arrays}}}"),
            ),
            (
                "non-integer schema_version",
                format!(r#"{{"schema_version":"1",{empty_arrays}}}"#),
            ),
        ];

        for (label, text) in cases {
            let dir = TempDir::new();
            write_raw_store(dir.path(), &text);
            let error = RecordingStore::load(dir.path(), EngineKind::Ffmpeg)
                .err()
                .unwrap_or_else(|| panic!("{label} must be rejected"));
            assert!(
                matches!(error, StoreError::InvalidStore { .. }),
                "{label}: unexpected error {error:?}"
            );
            assert_eq!(
                fs::read_to_string(store_path(dir.path())).unwrap(),
                text,
                "{label}: rejected store must not be overwritten"
            );
        }
    }

    #[test]
    fn unsupported_schema_versions_are_rejected_without_overwriting() {
        for version in [0_u32, SCHEMA_VERSION + 1] {
            let dir = TempDir::new();
            let text = format!(
                r#"{{"schema_version":{version},"rooms":[],"sessions":[],"attempts":[],"media_files":[]}}"#
            );
            write_raw_store(dir.path(), &text);
            let error = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap_err();
            assert!(
                matches!(error, StoreError::UnsupportedSchema { .. }),
                "version {version}: unexpected error {error:?}"
            );
            assert_eq!(
                fs::read_to_string(store_path(dir.path())).unwrap(),
                text,
                "version {version}: rejected store must not be overwritten"
            );
        }
    }

    #[test]
    fn quarantine_store_preserves_invalid_bytes_for_diagnosis() {
        let dir = TempDir::new();
        write_raw_store(dir.path(), "{}");
        let backup = RecordingStore::quarantine_store(dir.path()).unwrap();
        assert!(backup.is_file());
        assert_eq!(fs::read_to_string(&backup).unwrap(), "{}");
        assert!(!store_path(dir.path()).exists());
        assert_eq!(backup.parent(), store_path(dir.path()).parent());

        // After quarantine the app can create its own fresh, valid store.
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(loaded.store.rooms.is_empty());
        assert!(store_path(dir.path()).is_file());
    }

    #[test]
    fn recovery_repairs_non_terminal_entities_and_is_idempotent() {
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };

        let mut live = LiveSession::start("s-live", 5440, at(0));
        live.attempts = vec![
            "a-preparing".into(),
            "a-running".into(),
            "a-done".into(),
        ];
        live.media_files = vec![
            "f-ok".into(),
            "f-empty".into(),
            "f-gone".into(),
            "f-closed".into(),
        ];
        store.sessions.push(live);
        let mut ended = LiveSession::start("s-ended", 5441, at(0));
        ended.end(LiveEndReason::Offline, at(1)).unwrap();
        let ended_before = ended.clone();
        store.sessions.push(ended);

        let preparing = RecordingAttempt::new(
            "a-preparing",
            "s-live",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        let mut running = RecordingAttempt::new(
            "a-running",
            "s-live",
            5440,
            1,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        running.media_files = vec!["f-ok".into(), "f-empty".into(), "f-gone".into()];
        running.mark_running(at(1)).unwrap();
        let mut done = RecordingAttempt::new(
            "a-done",
            "s-live",
            5440,
            2,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        done.media_files = vec!["f-closed".into()];
        done.mark_running(at(1)).unwrap();
        done.begin_finalizing(AttemptEndCause::EngineExited, at(2))
            .unwrap();
        done.complete(1, at(3)).unwrap();
        let done_before = done.clone();
        store.attempts.extend([preparing, running, done]);

        let mut ok_file = MediaFile::new(
            "f-ok",
            "s-live",
            MediaFileOwner::attempt("a-running"),
            MediaFileKind::Video,
            "C:/rec/ok.flv",
            "ok.flv",
            at(0),
        );
        ok_file.mark_writing().unwrap();
        let empty_file = MediaFile::new(
            "f-empty",
            "s-live",
            MediaFileOwner::attempt("a-running"),
            MediaFileKind::Video,
            "C:/rec/empty.flv",
            "empty.flv",
            at(0),
        );
        let mut gone_file = MediaFile::new(
            "f-gone",
            "s-live",
            MediaFileOwner::attempt("a-running"),
            MediaFileKind::Video,
            "C:/rec/gone.flv",
            "gone.flv",
            at(0),
        );
        gone_file.begin_finalizing().unwrap();
        let mut closed_file = MediaFile::new(
            "f-closed",
            "s-live",
            MediaFileOwner::attempt("a-done"),
            MediaFileKind::Video,
            "C:/rec/closed.flv",
            "closed.flv",
            at(0),
        );
        closed_file.mark_writing().unwrap();
        closed_file.begin_finalizing().unwrap();
        closed_file.close(at(1), 55, Some(10.0)).unwrap();
        let closed_before = closed_file.clone();
        store
            .media_files
            .extend([ok_file, empty_file, gone_file, closed_file]);

        assert!(store.validate().is_empty(), "{:?}", store.validate());

        let sizes: &[(&str, u64)] = &[("C:/rec/ok.flv", 100), ("C:/rec/empty.flv", 0)];
        let report = store.recover_after_restart_with(at(10), |path| {
            match sizes.iter().find(|(known, _)| *known == path) {
                Some((_, size)) => FileObservation::File { size_bytes: *size },
                None => FileObservation::Missing,
            }
        });
        assert!(report.changed());
        assert_eq!(report.sessions_ended, 1);
        assert_eq!(report.attempts_interrupted, 2);
        assert_eq!(report.media_files_closed, 1);
        assert_eq!(report.media_files_failed, 1);
        assert_eq!(report.media_files_missing, 1);
        assert_eq!(report.media_files_unresolved, 0);

        let live = store.sessions.iter().find(|s| s.id == "s-live").unwrap();
        assert_eq!(live.state, LiveSessionState::Ended);
        assert_eq!(live.end_reason, Some(LiveEndReason::Interrupted));
        assert_eq!(live.ended_at, Some(at(10)));
        assert_eq!(live.updated_at, at(10));
        assert_eq!(
            store.sessions.iter().find(|s| s.id == "s-ended").unwrap(),
            &ended_before
        );

        let preparing = store
            .attempts
            .iter()
            .find(|a| a.id == "a-preparing")
            .unwrap();
        assert_eq!(preparing.state, AttemptState::Failed);
        assert_eq!(preparing.end_cause, Some(AttemptEndCause::Interrupted));
        assert_eq!(preparing.ended_at, Some(at(10)));
        assert!(preparing.error.is_some());
        let running = store
            .attempts
            .iter()
            .find(|a| a.id == "a-running")
            .unwrap();
        assert_eq!(running.state, AttemptState::Failed);
        assert_eq!(running.end_cause, Some(AttemptEndCause::Interrupted));
        assert_eq!(running.ended_at, Some(at(10)));
        assert_eq!(
            running.error.as_ref().unwrap().kind.as_deref(),
            Some("interrupted")
        );
        assert_eq!(
            store.attempts.iter().find(|a| a.id == "a-done").unwrap(),
            &done_before
        );

        let ok_file = store.media_files.iter().find(|f| f.id == "f-ok").unwrap();
        assert_eq!(ok_file.state, MediaFileState::Closed);
        assert_eq!(ok_file.size_bytes, 100);
        assert_eq!(ok_file.closed_at, Some(at(10)));
        assert_eq!(ok_file.error, None);
        let empty_file = store
            .media_files
            .iter()
            .find(|f| f.id == "f-empty")
            .unwrap();
        assert_eq!(empty_file.state, MediaFileState::Failed);
        assert!(empty_file.error.is_some());
        assert_eq!(empty_file.closed_at, Some(at(10)));
        let gone_file = store
            .media_files
            .iter()
            .find(|f| f.id == "f-gone")
            .unwrap();
        assert_eq!(gone_file.state, MediaFileState::Missing);
        assert!(gone_file.error.is_some());
        assert_eq!(
            store
                .media_files
                .iter()
                .find(|f| f.id == "f-closed")
                .unwrap(),
            &closed_before
        );

        assert!(store.validate().is_empty(), "{:?}", store.validate());

        // Second pass changes nothing and reports nothing.
        let snapshot = store.clone();
        let second = store.recover_after_restart_with(at(11), |_| {
            FileObservation::Unavailable {
                message: "must not be consulted for terminal files".into(),
            }
        });
        assert_eq!(second, RecoveryReport::default());
        assert!(!second.changed());
        assert_eq!(store, snapshot);
    }

    #[test]
    fn recovery_distinguishes_transient_io_errors_from_missing_and_non_files() {
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };
        store.sessions.push(LiveSession::start("s1", 5440, at(0)));
        let mut attempt = RecordingAttempt::new(
            "a1",
            "s1",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        attempt.media_files = vec!["f-io".into(), "f-dir".into()];
        attempt.mark_running(at(1)).unwrap();
        store.attempts.push(attempt);
        let io_file = MediaFile::new(
            "f-io",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            "C:/rec/io.flv",
            "io.flv",
            at(0),
        );
        let dir_file = MediaFile::new(
            "f-dir",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            "C:/rec/dir.flv",
            "dir.flv",
            at(0),
        );
        store.media_files.extend([io_file, dir_file]);
        store.sessions[0].attempts.push("a1".into());
        store.sessions[0]
            .media_files
            .extend(["f-io".into(), "f-dir".into()]);
        assert!(store.validate().is_empty(), "{:?}", store.validate());

        let report = store.recover_after_restart_with(at(10), |path| match path {
            "C:/rec/io.flv" => FileObservation::Unavailable {
                message: "access denied".into(),
            },
            "C:/rec/dir.flv" => FileObservation::NotAFile,
            _ => FileObservation::Missing,
        });
        // Transient I/O error: unresolved, not Missing/Failed, no mutation.
        assert_eq!(report.media_files_unresolved, 1);
        assert_eq!(report.media_files_failed, 1);
        assert_eq!(report.media_files_missing, 0);
        assert_eq!(report.media_files_closed, 0);
        assert_eq!(report.attempts_interrupted, 1);
        let io_file = store.media_files.iter().find(|f| f.id == "f-io").unwrap();
        assert_eq!(io_file.state, MediaFileState::Opening);
        assert_eq!(io_file.closed_at, None);
        assert_eq!(io_file.error, None);
        assert_eq!(io_file.size_bytes, 0);
        let dir_file = store.media_files.iter().find(|f| f.id == "f-dir").unwrap();
        assert_eq!(dir_file.state, MediaFileState::Failed);
        assert!(dir_file.error.is_some());
        assert_eq!(dir_file.closed_at, Some(at(10)));
        assert!(store.validate().is_empty(), "{:?}", store.validate());

        // Next recovery: the transient error is gone, the file is closed; the
        // already-failed non-file is terminal and untouched.
        let retry = store.recover_after_restart_with(at(20), |path| {
            if path == "C:/rec/io.flv" {
                FileObservation::File { size_bytes: 5 }
            } else {
                FileObservation::Unavailable {
                    message: "should not be consulted".into(),
                }
            }
        });
        assert_eq!(retry.media_files_closed, 1);
        assert_eq!(retry.media_files_unresolved, 0);
        assert_eq!(retry.media_files_failed, 0);
        assert_eq!(retry.media_files_missing, 0);
        let io_file = store.media_files.iter().find(|f| f.id == "f-io").unwrap();
        assert_eq!(io_file.state, MediaFileState::Closed);
        assert_eq!(io_file.size_bytes, 5);
        assert_eq!(io_file.closed_at, Some(at(20)));
        let dir_file = store.media_files.iter().find(|f| f.id == "f-dir").unwrap();
        assert_eq!(dir_file.state, MediaFileState::Failed);
        assert_eq!(dir_file.closed_at, Some(at(10)));
    }

    #[test]
    fn open_recovers_with_real_filesystem_state_and_persists_it() {
        let dir = TempDir::new();
        let media_path = dir.path().join("rec").join("ok.flv");
        fs::create_dir_all(media_path.parent().unwrap()).unwrap();
        fs::write(&media_path, vec![7u8; 42]).unwrap();

        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };
        store.sessions.push(LiveSession::start("s1", 5440, at(0)));
        let mut attempt = RecordingAttempt::new(
            "a1",
            "s1",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        attempt.mark_running(at(1)).unwrap();
        store.attempts.push(attempt);
        let mut file = MediaFile::new(
            "f1",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            media_path.to_string_lossy().into_owned(),
            "ok.flv",
            at(0),
        );
        file.mark_writing().unwrap();
        store.media_files.push(file);
        store.save(dir.path()).unwrap();

        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(20)).unwrap();
        assert!(outcome.import.already_imported);
        assert_eq!(outcome.recovery.sessions_ended, 1);
        assert_eq!(outcome.recovery.attempts_interrupted, 1);
        assert_eq!(outcome.recovery.media_files_closed, 1);
        assert_eq!(outcome.recovery.media_files_failed, 0);
        assert_eq!(outcome.store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(outcome.store.attempts[0].state, AttemptState::Failed);
        assert_eq!(outcome.store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(outcome.store.media_files[0].size_bytes, 42);
        assert_eq!(outcome.store.media_files[0].closed_at, Some(at(20)));

        // Recovery result is persisted; a plain reload sees the repaired state.
        let reloaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert_eq!(reloaded.store, outcome.store);
        let second = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(21)).unwrap();
        assert!(!second.recovery.changed());
        assert_eq!(second.store, outcome.store);
    }

    #[test]
    fn save_refuses_duplicate_active_sessions_and_load_rejects_them() {
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };
        store
            .sessions
            .push(LiveSession::start("s1", 5440, at(0)));
        store
            .sessions
            .push(LiveSession::start("s2", 5440, at(1)));
        let violations = store.validate();
        assert!(has_violation(&violations, "duplicate_active_session"));
        assert!(!has_violation(&violations, "empty_identity"));

        let dir = TempDir::new();
        let error = store.save(dir.path()).unwrap_err();
        assert!(matches!(
            error,
            StoreError::InvalidInvariants { .. }
        ));
        assert!(!store_path(dir.path()).exists(), "invalid store must not be written");

        // Even a store written by another actor is rejected on load, without
        // overwriting it.
        let invalid_json = serde_json::to_string(&store).unwrap();
        write_raw_store(dir.path(), &invalid_json);
        let load_error = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap_err();
        assert!(matches!(
            load_error,
            StoreError::InvalidInvariants { .. }
        ));
        assert_eq!(
            fs::read_to_string(store_path(dir.path())).unwrap(),
            invalid_json
        );
        // `open` (the startup path) also still rejects a store that repair and
        // recovery cannot fix (a dangling reference), and leaves it untouched.
        let mut unrepairable = sample_store();
        unrepairable.attempts[0].session_id = "missing".into();
        let unrepairable_json = serde_json::to_string(&unrepairable).unwrap();
        let dir_open = TempDir::new();
        write_raw_store(dir_open.path(), &unrepairable_json);
        let open_error =
            RecordingStore::open(dir_open.path(), EngineKind::Ffmpeg, at(10)).unwrap_err();
        assert!(matches!(open_error, StoreError::InvalidInvariants { .. }));
        assert_eq!(
            fs::read_to_string(store_path(dir_open.path())).unwrap(),
            unrepairable_json,
            "an unrepairable store must never be overwritten by the tolerant open"
        );
    }

    #[test]
    fn open_recovers_a_pre_fix_ended_session_with_active_danmaku_and_open_binding() {
        let dir = TempDir::new();
        let mut store = binding_store();
        // Pre-fix M3 state: the LiveSession ended while its DanmakuSession was
        // still Receiving and its binding still Sealing.
        store.sessions[0]
            .end(LiveEndReason::Offline, at(3))
            .unwrap();
        assert_eq!(
            store.danmaku_sessions[0].state,
            DanmakuSessionState::Receiving
        );
        assert_eq!(
            store.danmaku_bindings[0].state,
            DanmakuBindingState::Sealing
        );
        let violations = store.validate();
        assert!(has_violation(&violations, "ended_session_with_active_danmaku"));
        assert!(has_violation(&violations, "ended_session_with_open_binding"));
        let raw = serde_json::to_string(&store).unwrap();
        write_raw_store(dir.path(), &raw);
        // Strict load still rejects the pre-fix state.
        assert!(matches!(
            RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap_err(),
            StoreError::InvalidInvariants { .. }
        ));
        // Startup open repairs + recovers instead of disabling history.
        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap();
        assert_eq!(outcome.store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(
            outcome.store.danmaku_sessions[0].state,
            DanmakuSessionState::Stopped
        );
        assert!(outcome.store.danmaku_sessions[0].ended_at.is_some());
        assert!(outcome.store.danmaku_sessions[0].stop_reason.is_some());
        assert!(outcome.store.danmaku_bindings[0].state.is_terminal());
        assert!(outcome.store.validate().is_empty(), "{:?}", outcome.store.validate());
        // The repaired store is persisted and a second open is stable.
        let reloaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap().store;
        assert_eq!(reloaded, outcome.store);
        let second = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(11)).unwrap();
        assert!(!second.recovery.changed());
        assert_eq!(second.store, outcome.store);
    }

    #[test]
    fn open_repairs_a_pre_fix_completed_attempt_whose_video_has_no_binding() {
        let dir = TempDir::new();
        let mut store = binding_store();
        // Remove the binding and its XML media row: the old H4 bug left a
        // Completed attempt with a Closed non-empty video and no XML at all.
        store.danmaku_bindings.clear();
        store.danmaku_sessions[0].bindings.clear();
        store.media_files.retain(|media| media.id != "x-dm");
        store.sessions[0].media_files.retain(|id| id != "x-dm");
        store.attempts[0].media_files.retain(|id| id != "x-dm");
        store.attempts[0]
            .begin_finalizing(AttemptEndCause::EngineExited, at(2))
            .unwrap();
        store.attempts[0].complete(1, at(3)).unwrap();
        store.sessions[0]
            .end(LiveEndReason::Offline, at(3))
            .unwrap();
        store.danmaku_sessions[0]
            .stop(DanmakuSessionStopReason::SessionEnded, at(3))
            .unwrap();
        let violations = store.validate();
        assert!(has_violation(
            &violations,
            "completed_video_without_danmaku_binding"
        ));
        let raw = serde_json::to_string(&store).unwrap();
        write_raw_store(dir.path(), &raw);
        assert!(matches!(
            RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap_err(),
            StoreError::InvalidInvariants { .. }
        ));
        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap();
        let repaired = &outcome.store;
        assert_eq!(
            repaired.attempts[0].state,
            AttemptState::Completed,
            "history is preserved"
        );
        assert_eq!(repaired.media_files.iter().filter(|m| m.kind == MediaFileKind::Video).count(), 1);
        assert_eq!(repaired.danmaku_bindings.len(), 1);
        let binding = &repaired.danmaku_bindings[0];
        assert_eq!(binding.state, DanmakuBindingState::Failed);
        assert_eq!(binding.video_media_id, "v-dm");
        assert!(binding.error.as_deref().unwrap_or_default().contains("历史数据修复"));
        let xml = repaired
            .media_files
            .iter()
            .find(|media| media.id == binding.xml_media_id)
            .expect("backfilled XML media row");
        assert_eq!(xml.kind, MediaFileKind::Danmaku);
        assert_eq!(xml.state, MediaFileState::Failed);
        assert_eq!(xml.path, "C:/rec/a.xml");
        assert!(repaired.attempts[0].media_files.contains(&xml.id));
        assert!(repaired.sessions[0].media_files.contains(&xml.id));
        assert!(repaired.danmaku_sessions[0].bindings.contains(&binding.id));
        assert!(
            !Path::new(&xml.path).exists(),
            "repair records missing XML evidence; it never fabricates an XML file"
        );
        assert!(repaired.validate().is_empty(), "{:?}", repaired.validate());
        let reloaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap().store;
        assert_eq!(reloaded, outcome.store);
        let second = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(11)).unwrap();
        assert!(!second.recovery.changed());
        assert_eq!(second.store, outcome.store);
    }

    #[test]
    fn rejected_open_repair_does_not_touch_recoverable_temp_xml() {
        fn prepared(with_dangling: bool) -> (TempDir, PathBuf, PathBuf, Vec<u8>) {
            let dir = TempDir::new();
            let rec = dir.path().join("rec");
            fs::create_dir_all(&rec).unwrap();
            let video = rec.join("a.flv");
            fs::write(&video, vec![1u8; 128]).unwrap();
            let mut store = binding_store();
            // Strict load rejects this pre-fix state (Ended session with a
            // still-Sealing binding), so open routes it through open_repairing,
            // whose XML recovery can resolve the binding from the temp XML.
            store.sessions[0].state = LiveSessionState::Ended;
            store.sessions[0].ended_at = Some(at(5));
            store.sessions[0].end_reason = Some(LiveEndReason::Offline);
            store.danmaku_sessions[0].state = DanmakuSessionState::Stopped;
            store.danmaku_sessions[0].ended_at = Some(at(5));
            store.danmaku_sessions[0].stop_reason = Some(DanmakuSessionStopReason::SessionEnded);
            let video_path = video.to_string_lossy().into_owned();
            let xml_path = video.with_extension("xml").to_string_lossy().into_owned();
            {
                let v = store.media_files.iter_mut().find(|m| m.id == "v-dm").unwrap();
                v.path = video_path;
                v.state = MediaFileState::Writing;
            }
            {
                let x = store.media_files.iter_mut().find(|m| m.id == "x-dm").unwrap();
                x.path = xml_path;
                x.state = MediaFileState::Writing;
            }
            let temp = bililiveloom_danmaku::temp_xml_path_for(&video, "b-dm").unwrap();
            fs::create_dir_all(temp.parent().unwrap()).unwrap();
            let temp_bytes = b"<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1767000000000\" room_id=\"1\" session_id=\"s-dm\" segment_id=\"b-dm\">\n<d p=\"0.500,1,25,16777215,1767000000500,0,1001,0\">kept</d>\n<d p=\"1.000,1,25,16777215,1767000001000,0,1001,0\">torn".to_vec();
            fs::write(&temp, &temp_bytes).unwrap();
            store.danmaku_bindings[0].temp_path = Some(temp.to_string_lossy().into_owned());
            if with_dangling {
                // A dangling reference that XML recovery cannot repair.
                store.sessions[0].media_files.push("missing-media".into());
                assert!(has_violation(&store.validate(), "dangling_media_reference"));
            }
            write_raw_store(dir.path(), &serde_json::to_string(&store).unwrap());
            (dir, video, temp, temp_bytes)
        }

        // Rejected store: open must fail and leave the temp XML byte-for-byte
        // untouched, with no final XML published.
        let (dir, video, temp, temp_bytes) = prepared(true);
        let err = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap_err();
        assert!(matches!(err, StoreError::InvalidInvariants { .. }), "{err:?}");
        assert_eq!(
            fs::read(&temp).unwrap(),
            temp_bytes,
            "a rejected store must not rename/promote/quarantine/delete the temp XML"
        );
        assert!(
            !video.with_extension("xml").exists(),
            "a rejected store must not publish a final XML"
        );
        drop(dir);

        // Repairable store: strict load still rejects, but open repairs it and
        // the same recoverable temp is salvaged as before.
        let (dir, video, temp, _) = prepared(false);
        assert!(matches!(
            RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap_err(),
            StoreError::InvalidInvariants { .. }
        ));
        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap();
        assert_eq!(outcome.recovery.xml_salvaged, 1, "{:?}", outcome.recovery);
        assert_eq!(outcome.store.danmaku_bindings[0].state, DanmakuBindingState::Sealed);
        assert!(video.with_extension("xml").is_file());
        assert!(!temp.exists());
        assert!(outcome.store.validate().is_empty(), "{:?}", outcome.store.validate());
    }

    #[test]
    fn store_validation_rejects_dangling_references_and_empty_identities() {
        let mut store = sample_store();
        assert!(store.validate().is_empty());

        // Attempt -> missing session.
        store.attempts[0].session_id = "missing".into();
        assert!(has_violation(
            &store.validate(),
            "dangling_session_reference"
        ));
        store.attempts[0].session_id = "s1".into();

        // Media file owner -> missing attempt.
        store.media_files[0].owner = MediaFileOwner::attempt("missing-attempt");
        assert!(has_violation(&store.validate(), "dangling_attempt_reference"));
        store.media_files[0].owner = MediaFileOwner::attempt("a1");

        // Session -> missing media file.
        store.sessions[0].media_files.push("missing-file".into());
        assert!(has_violation(&store.validate(), "dangling_media_reference"));
        store.sessions[0].media_files.pop();

        // References that differ in session or room.
        store.media_files[0].session_id = "other-session".into();
        let violations = store.validate();
        assert!(has_violation(&violations, "dangling_session_reference"));
        store.media_files[0].session_id = "s1".into();

        store.attempts[0].room_id = 1;
        assert!(has_violation(&store.validate(), "mismatched_session_room"));
        store.attempts[0].room_id = 5440;

        // Empty identities and invalid room ids are rejected.
        let mut room_zero = store.clone();
        room_zero.rooms[0].room_id = 0;
        assert!(has_violation(&room_zero.validate(), "invalid_room_id"));

        let mut empty_session = store.clone();
        empty_session.sessions[0].id = String::new();
        assert!(has_violation(&empty_session.validate(), "empty_identity"));

        let mut empty_attempt = store.clone();
        empty_attempt.attempts[0].id = String::new();
        assert!(has_violation(&empty_attempt.validate(), "empty_identity"));

        let mut empty_path = store.clone();
        empty_path.media_files[0].path = "   ".into();
        assert!(has_violation(&empty_path.validate(), "empty_media_path"));

        // save() refuses all of the above.
        let dir = TempDir::new();
        assert!(matches!(
            room_zero.save(dir.path()).unwrap_err(),
            StoreError::InvalidInvariants { .. }
        ));
        assert!(!store_path(dir.path()).exists());

        // The unmodified sample store still saves.
        store.save(dir.path()).unwrap();
        assert!(store.validate().is_empty());
    }

    #[test]
    fn completed_attempt_requires_a_closed_owned_media_file_in_the_store() {
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };
        store.sessions.push(LiveSession::start("s1", 5440, at(0)));
        store.sessions[0].attempts.push("a1".into());
        let mut attempt = RecordingAttempt::new(
            "a1",
            "s1",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        attempt.mark_running(at(1)).unwrap();
        attempt
            .begin_finalizing(AttemptEndCause::EngineExited, at(2))
            .unwrap();
        // The entity-level method requires a positive count...
        let error = attempt.complete(0, at(3)).unwrap_err();
        assert_eq!(
            error.reason,
            Some("at least one closed owned media file is required")
        );
        assert_eq!(attempt.state, AttemptState::Finalizing);
        attempt.complete(1, at(3)).unwrap();
        store.attempts.push(attempt);

        // ...but the store checks the actual owned file, not the caller's count.
        let violations = store.validate();
        assert!(has_violation(&violations, "completed_without_closed_media"));
        let dir = TempDir::new();
        assert!(matches!(
            store.save(dir.path()).unwrap_err(),
            StoreError::InvalidInvariants { .. }
        ));
        assert!(!store_path(dir.path()).exists());

        // A closed media file owned by the attempt satisfies the invariant.
        let mut file = MediaFile::new(
            "f1",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            "C:/rec/a.flv",
            "a.flv",
            at(1),
        );
        file.mark_writing().unwrap();
        file.begin_finalizing().unwrap();
        let zero = file.close(at(3), 0, None).unwrap_err();
        assert_eq!(zero.reason, Some("media file is empty"));
        assert_eq!(file.state, MediaFileState::Finalizing);
        file.close(at(3), 100, Some(1.0)).unwrap();
        store.media_files.push(file);
        store.attempts[0].media_files.push("f1".into());
        store.sessions[0].media_files.push("f1".into());
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        store.save(dir.path()).unwrap();

        // A Failed attempt without media is fine; an owned closed media file
        // is not required for non-completed terminal states.
        let mut failed_store = RecordingStore::default();
        failed_store.sessions.push(LiveSession::start("s1", 5440, at(0)));
        let mut failed = RecordingAttempt::new(
            "a1",
            "s1",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        failed
            .fail(
                AttemptEndCause::StartFailed,
                AttemptError::new("ffmpeg missing", false),
                at(1),
            )
            .unwrap();
        failed_store.attempts.push(failed);
        assert!(
            failed_store.validate().is_empty(),
            "{:?}",
            failed_store.validate()
        );
    }

    // ---- Session-bound danmaku binding store invariants ---------------------

    fn binding_store() -> RecordingStore {
        let now = at(0);
        let mut store = RecordingStore {
            legacy_rooms_imported: true,
            ..RecordingStore::default()
        };
        let mut session = LiveSession::start("s-dm", 1, now);
        session.attempts.push("a-dm".into());
        session.media_files.push("v-dm".into());
        session.media_files.push("x-dm".into());
        session.danmaku_session = Some("ds-dm".into());
        store.sessions.push(session);
        let mut attempt = RecordingAttempt::new(
            "a-dm",
            "s-dm",
            1,
            1,
            AttemptTrigger::Manual,
            EngineKind::Ffmpeg,
            now,
        );
        attempt.mark_running(at(1)).unwrap();
        attempt.media_files.push("v-dm".into());
        attempt.media_files.push("x-dm".into());
        store.attempts.push(attempt);
        let mut video = MediaFile::new(
            "v-dm",
            "s-dm",
            MediaFileOwner::attempt("a-dm"),
            MediaFileKind::Video,
            "C:/rec/a.flv",
            "a.flv",
            now,
        );
        video.mark_writing().unwrap();
        video.begin_finalizing().unwrap();
        video.close(at(2), 100, None).unwrap();
        store.media_files.push(video);
        let mut xml = MediaFile::new(
            "x-dm",
            "s-dm",
            MediaFileOwner::attempt("a-dm"),
            MediaFileKind::Danmaku,
            "C:/rec/a.xml",
            "a.xml",
            now,
        );
        xml.mark_writing().unwrap();
        store.media_files.push(xml);
        let mut danmaku = DanmakuSession::new(
            "ds-dm",
            "s-dm",
            1,
            DanmakuCaptureOptions::default(),
            now,
        );
        danmaku.state = crate::recording::model::DanmakuSessionState::Receiving;
        danmaku.bindings.push("b-dm".into());
        store.danmaku_sessions.push(danmaku);
        store.danmaku_bindings.push(DanmakuBinding {
            id: "b-dm".into(),
            session_id: "s-dm".into(),
            danmaku_session_id: "ds-dm".into(),
            attempt_id: "a-dm".into(),
            engine: EngineKind::Ffmpeg,
            ordinal: 0,
            video_media_id: "v-dm".into(),
            xml_media_id: "x-dm".into(),
            state: DanmakuBindingState::Sealing,
            anchor_tick_ms: 5,
            anchor_unix_ms: 1_767_000_000_000,
            opened_at: now,
            temp_path: Some("C:/rec/.loom-danmaku/b-dm.xml.tmp".into()),
            ..Default::default()
        });
        store
    }

    #[test]
    fn danmaku_binding_store_validation_and_roundtrip() {
        let store = binding_store();
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        let dir = TempDir::new();
        store.save(dir.path()).unwrap();
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap().store;
        assert_eq!(loaded.danmaku_sessions, store.danmaku_sessions);
        assert_eq!(loaded.danmaku_bindings, store.danmaku_bindings);
        assert_eq!(loaded.sessions[0].danmaku_session.as_deref(), Some("ds-dm"));
        assert_eq!(loaded.danmaku_sessions[0].options, DanmakuCaptureOptions::default());
        assert!(loaded.attempts[0].media_files.contains(&"x-dm".to_string()));
        assert!(loaded.sessions[0].media_files.contains(&"x-dm".to_string()));

        let mut bad = store.clone();
        bad.media_files
            .iter_mut()
            .find(|m| m.id == "x-dm")
            .unwrap()
            .path = "C:/rec/other.xml".into();
        assert!(has_violation(&bad.validate(), "danmaku_path_not_same_base"));

        let mut bad = store.clone();
        bad.danmaku_bindings[0].video_media_id = "missing".into();
        assert!(has_violation(&bad.validate(), "dangling_media_reference"));

        let mut bad = store.clone();
        bad.danmaku_bindings[0].danmaku_session_id = "missing".into();
        assert!(has_violation(&bad.validate(), "dangling_danmaku_reference"));

        let mut bad = store.clone();
        bad.sessions[0].danmaku_session = Some("missing".into());
        assert!(has_violation(&bad.validate(), "dangling_danmaku_reference"));

        let mut bad = store.clone();
        bad.sessions[0].danmaku_session = None;
        assert!(has_violation(&bad.validate(), "mismatched_danmaku_session"));

        let mut bad = store.clone();
        bad.danmaku_sessions.push(DanmakuSession::new(
            "ds-2",
            "s-dm",
            1,
            DanmakuCaptureOptions::default(),
            at(0),
        ));
        assert!(has_violation(&bad.validate(), "duplicate_danmaku_session"));

        let mut bad = store.clone();
        bad.danmaku_sessions[0].room_id = 2;
        assert!(has_violation(&bad.validate(), "mismatched_session_room"));

        let mut bad = store.clone();
        bad.danmaku_sessions[0].bindings.clear();
        assert!(has_violation(&bad.validate(), "binding_not_listed"));

        // Sealing requires non-terminal XML media; Sealed requires the video
        // and XML media to both be Closed.
        let mut bad = store.clone();
        bad.media_files
            .iter_mut()
            .find(|m| m.id == "x-dm")
            .unwrap()
            .state = MediaFileState::Closed;
        assert!(has_violation(&bad.validate(), "binding_state_mismatch"));
        let mut good = bad.clone();
        good.danmaku_bindings[0].state = DanmakuBindingState::Sealed;
        assert!(good.validate().is_empty(), "{:?}", good.validate());

        // A Completed attempt needs every binding terminal (R6).
        let mut bad = store.clone();
        bad.attempts[0].state = AttemptState::Completed;
        assert!(has_violation(&bad.validate(), "completed_with_unsealed_danmaku"));
        let mut good = store.clone();
        good.attempts[0].state = AttemptState::Completed;
        good.danmaku_bindings[0].state = DanmakuBindingState::Failed;
        good.media_files
            .iter_mut()
            .find(|m| m.id == "x-dm")
            .unwrap()
            .state = MediaFileState::Failed;
        assert!(good.validate().is_empty(), "{:?}", good.validate());

        // Duplicate XML, a second Open binding and a dangling video reference.
        let mut bad = store.clone();
        bad.danmaku_bindings[0].state = DanmakuBindingState::Open;
        let mut second = store.danmaku_bindings[0].clone();
        second.id = "b-2".into();
        second.ordinal = 1;
        second.state = DanmakuBindingState::Open;
        second.video_media_id = "missing-video".into();
        bad.danmaku_bindings.push(second);
        bad.danmaku_sessions[0].bindings.push("b-2".into());
        let violations = bad.validate();
        assert!(has_violation(&violations, "duplicate_binding_xml"), "{violations:?}");
        assert!(has_violation(&violations, "multiple_open_bindings"), "{violations:?}");
        assert!(has_violation(&violations, "dangling_media_reference"), "{violations:?}");

        // An attempt-owned Danmaku media row without a binding is invalid.
        let mut bad = store.clone();
        bad.danmaku_bindings.clear();
        bad.danmaku_sessions[0].bindings.clear();
        assert!(has_violation(&bad.validate(), "unbound_danmaku_media"));

        // Saving an invalid store is refused and leaves no file behind.
        let bad_dir = TempDir::new();
        assert!(store_with_invalid(&store).save(bad_dir.path()).is_err());
    }

    fn store_with_invalid(store: &RecordingStore) -> RecordingStore {
        let mut bad = store.clone();
        bad.danmaku_bindings[0].state = DanmakuBindingState::Sealed; // video not Closed -> Sealing below
        bad.media_files
            .iter_mut()
            .find(|m| m.id == "v-dm")
            .unwrap()
            .state = MediaFileState::Writing;
        bad
    }

    #[test]
    fn recovery_salvages_only_verified_accepted_video_and_never_publishes_for_missing_video() {
        // Case 1: accepted non-empty video + Sealing binding with a torn temp.
        let dir = TempDir::new();
        let rec = dir.path().join("rec");
        fs::create_dir_all(&rec).unwrap();
        let video = rec.join("a.flv");
        fs::write(&video, vec![1u8; 128]).unwrap();
        let mut store = binding_store();
        store.sessions[0].state = LiveSessionState::Live;
        store.danmaku_sessions[0].state = crate::recording::model::DanmakuSessionState::Connecting;
        store.attempts[0].state = AttemptState::Running;
        let video_path = video.to_string_lossy().into_owned();
        let xml_path = video.with_extension("xml").to_string_lossy().into_owned();
        {
            let v = store.media_files.iter_mut().find(|m| m.id == "v-dm").unwrap();
            v.path = video_path;
            v.state = MediaFileState::Writing;
        }
        {
            let x = store.media_files.iter_mut().find(|m| m.id == "x-dm").unwrap();
            x.path = xml_path;
            x.state = MediaFileState::Writing;
        }
        let temp = bililiveloom_danmaku::temp_xml_path_for(&video, "b-dm").unwrap();
        fs::create_dir_all(temp.parent().unwrap()).unwrap();
        fs::write(
            &temp,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1767000000000\" room_id=\"1\" session_id=\"s-dm\" segment_id=\"b-dm\">\n<d p=\"0.500,1,25,16777215,1767000000500,0,1001,0\">kept</d>\n<d p=\"1.000,1,25,16777215,1767000001000,0,1001,0\">torn",
        )
        .unwrap();
        store.danmaku_bindings[0].temp_path = Some(temp.to_string_lossy().into_owned());
        store.save(dir.path()).unwrap();
        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap();
        let report = outcome.recovery.clone();
        assert_eq!(report.xml_salvaged, 1, "{report:?}");
        assert_eq!(report.danmaku_bindings_recovered, 1, "{report:?}");
        assert_eq!(report.danmaku_sessions_stopped, 1, "{report:?}");
        let store = outcome.store;
        let binding = &store.danmaku_bindings[0];
        assert_eq!(binding.state, DanmakuBindingState::Sealed, "{:?}", binding.error);
        assert_eq!(binding.rows, 1);
        assert!(binding.temp_path.is_none());
        assert!(binding.error.is_none());
        let xml_media = store.media_files.iter().find(|m| m.id == "x-dm").unwrap();
        assert_eq!(xml_media.state, MediaFileState::Closed);
        assert!(xml_media.size_bytes > 0);
        let video_media = store.media_files.iter().find(|m| m.id == "v-dm").unwrap();
        assert_eq!(video_media.state, MediaFileState::Closed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(
            store.danmaku_sessions[0].state,
            crate::recording::model::DanmakuSessionState::Stopped
        );
        assert_eq!(store.danmaku_sessions[0].stop_reason, Some(DanmakuSessionStopReason::Interrupted));
        let final_xml = video.with_extension("xml");
        let text = fs::read_to_string(&final_xml).unwrap();
        assert!(text.contains("kept") && !text.contains("torn"), "{text}");
        assert!(text.trim_end().ends_with("</i>"));
        assert!(!temp.exists(), "temp promoted/removed");
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        // Idempotent second recovery pass.
        let mut again = store.clone();
        let report2 = again.recover_danmaku_bindings(at(11));
        assert!(!report2.changed(), "{report2:?}");
        assert_eq!(again.danmaku_bindings[0].state, DanmakuBindingState::Sealed);

        // Case 2: zero-byte video → binding/XML failed, temp deleted, no XML.
        let dir = TempDir::new();
        let rec = dir.path().join("rec");
        fs::create_dir_all(&rec).unwrap();
        let video2 = rec.join("b.flv");
        fs::write(&video2, Vec::<u8>::new()).unwrap();
        let mut store = binding_store();
        {
            let v = store.media_files.iter_mut().find(|m| m.id == "v-dm").unwrap();
            v.path = video2.to_string_lossy().into_owned();
            v.state = MediaFileState::Writing;
        }
        {
            let x = store.media_files.iter_mut().find(|m| m.id == "x-dm").unwrap();
            x.path = video2.with_extension("xml").to_string_lossy().into_owned();
            x.state = MediaFileState::Writing;
        }
        let temp = bililiveloom_danmaku::temp_xml_path_for(&video2, "b-dm").unwrap();
        fs::create_dir_all(temp.parent().unwrap()).unwrap();
        fs::write(&temp, "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1\" room_id=\"1\" session_id=\"s-dm\" segment_id=\"b-dm\">\n").unwrap();
        store.danmaku_bindings[0].temp_path = Some(temp.to_string_lossy().into_owned());
        store.save(dir.path()).unwrap();
        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap();
        let store = outcome.store;
        assert_eq!(store.danmaku_bindings[0].state, DanmakuBindingState::Failed);
        assert!(store.danmaku_bindings[0].error.as_deref().unwrap_or_default().contains("未通过校验"));
        assert_eq!(
            store.media_files.iter().find(|m| m.id == "x-dm").unwrap().state,
            MediaFileState::Failed
        );
        assert!(!video2.with_extension("xml").exists(), "never publishes XML for an empty video");
        assert!(!temp.exists(), "temp deleted for an unaccepted video");
        assert!(store.validate().is_empty(), "{:?}", store.validate());

        // Case 3: crash after the actor published the XML but before the store
        // saved the terminal state → adopt the complete existing final.
        let dir = TempDir::new();
        let rec = dir.path().join("rec");
        fs::create_dir_all(&rec).unwrap();
        let video3 = rec.join("c.flv");
        fs::write(&video3, vec![2u8; 64]).unwrap();
        let final3 = video3.with_extension("xml");
        fs::write(
            &final3,
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<i recording_start_time_ms=\"1767000000000\" room_id=\"1\" session_id=\"s-dm\" segment_id=\"b-dm\">\n<d p=\"0.100,1,25,16777215,1767000000100,0,1001,0\">adopted</d>\n</i>\n",
        )
        .unwrap();
        let mut store = binding_store();
        {
            let v = store.media_files.iter_mut().find(|m| m.id == "v-dm").unwrap();
            v.path = video3.to_string_lossy().into_owned();
            v.state = MediaFileState::Writing;
        }
        {
            let x = store.media_files.iter_mut().find(|m| m.id == "x-dm").unwrap();
            x.path = final3.to_string_lossy().into_owned();
            x.state = MediaFileState::Finalizing;
        }
        store.danmaku_bindings[0].temp_path = None;
        store.save(dir.path()).unwrap();
        let outcome = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(10)).unwrap();
        let store = outcome.store;
        assert_eq!(store.danmaku_bindings[0].state, DanmakuBindingState::Sealed);
        assert_eq!(store.danmaku_bindings[0].rows, 1);
        assert_eq!(
            store.media_files.iter().find(|m| m.id == "x-dm").unwrap().state,
            MediaFileState::Closed
        );
        assert!(store.validate().is_empty(), "{:?}", store.validate());
    }

    #[test]
    fn m3_session_level_invariants_and_old_store_compatibility() {
        let store = binding_store();
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        // Ended LiveSession with a still-receiving DanmakuSession and an open
        // binding fails both session-level rules (M3).
        let mut bad = store.clone();
        bad.sessions[0].state = LiveSessionState::Ended;
        bad.sessions[0].ended_at = Some(at(5));
        let violations = bad.validate();
        assert!(has_violation(&violations, "ended_session_with_active_danmaku"), "{violations:?}");
        assert!(has_violation(&violations, "ended_session_with_open_binding"), "{violations:?}");
        // Stopped DanmakuSession must carry ended_at + stop_reason.
        bad.danmaku_sessions[0].state = DanmakuSessionState::Stopped;
        bad.danmaku_sessions[0].stop_reason = Some(DanmakuSessionStopReason::SessionEnded);
        bad.danmaku_sessions[0].ended_at = None;
        bad.danmaku_bindings[0].state = DanmakuBindingState::Failed;
        bad.media_files
            .iter_mut()
            .find(|m| m.id == "x-dm")
            .unwrap()
            .state = MediaFileState::Failed;
        assert!(has_violation(&bad.validate(), "stopped_danmaku_missing_reason"));
        // Complete stopped state validates.
        let mut good = bad.clone();
        good.danmaku_sessions[0].ended_at = Some(at(5));
        assert!(good.validate().is_empty(), "{:?}", good.validate());
        let mut missing_reason = good.clone();
        missing_reason.danmaku_sessions[0].stop_reason = None;
        assert!(has_violation(&missing_reason.validate(), "stopped_danmaku_missing_reason"));
        // Old stores: an Ended LiveSession without a danmaku_session is untouched.
        let mut old = RecordingStore::default();
        let mut session = LiveSession::start("old-ended", 1, at(0));
        session.state = LiveSessionState::Ended;
        session.ended_at = Some(at(1));
        old.sessions.push(session);
        assert!(old.validate().is_empty(), "{:?}", old.validate());
        // Saving an invalid Ended+active-danmaku store is refused.
        let dir = TempDir::new();
        let mut invalid = store.clone();
        invalid.sessions[0].state = LiveSessionState::Ended;
        invalid.sessions[0].ended_at = Some(at(5));
        assert!(invalid.save(dir.path()).is_err());
    }

    #[test]
    fn h4_completed_attempt_with_danmaku_requires_a_binding_for_every_closed_video() {
        let mut store = binding_store();
        store.attempts[0].state = AttemptState::Completed;
        store.danmaku_bindings[0].state = DanmakuBindingState::Sealed;
        store
            .media_files
            .iter_mut()
            .find(|m| m.id == "x-dm")
            .unwrap()
            .state = MediaFileState::Closed;
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        // Remove the binding + its XML media: the Closed non-empty video now has
        // no binding while the session has session-bound danmaku.
        let mut bad = store.clone();
        bad.danmaku_bindings.clear();
        bad.danmaku_sessions[0].bindings.clear();
        bad.media_files.retain(|m| m.id != "x-dm");
        bad.attempts[0].media_files.retain(|id| id != "x-dm");
        bad.sessions[0].media_files.retain(|id| id != "x-dm");
        let violations = bad.validate();
        assert!(has_violation(&violations, "completed_video_without_danmaku_binding"), "{violations:?}");
        // A session without session-bound danmaku is not affected.
        let mut legacy = bad.clone();
        legacy.sessions[0].danmaku_session = None;
        legacy.danmaku_sessions.clear();
        assert!(legacy.validate().is_empty(), "{:?}", legacy.validate());
    }

    #[test]
    fn m4_pruning_a_failed_danmaku_session_removes_its_retained_temp_safely() {
        let dir = TempDir::new();
        let rec = dir.path().join("rec");
        fs::create_dir_all(&rec).unwrap();
        let mut store = binding_store();
        let temp_dir = rec.join(TEMP_XML_DIR_NAME);
        fs::create_dir_all(&temp_dir).unwrap();
        let temp = temp_dir.join("b-dm.xml.tmp");
        fs::write(&temp, b"partial").unwrap();
        let outside = rec.join("outside.xml.tmp");
        fs::write(&outside, b"keep").unwrap();
        let wrong_name = temp_dir.join("keep.txt");
        fs::write(&wrong_name, b"keep").unwrap();
        store.sessions[0].state = LiveSessionState::Ended;
        store.sessions[0].ended_at = Some(at(5));
        store.sessions[0].end_reason = Some(LiveEndReason::Offline);
        store.danmaku_sessions[0].state = DanmakuSessionState::Stopped;
        store.danmaku_sessions[0].ended_at = Some(at(5));
        store.danmaku_sessions[0].stop_reason = Some(DanmakuSessionStopReason::SessionEnded);
        store.danmaku_bindings[0].state = DanmakuBindingState::Failed;
        store.danmaku_bindings[0].temp_path = Some(temp.to_string_lossy().into_owned());
        store.danmaku_bindings[0].error = Some("collision".into());
        store
            .media_files
            .iter_mut()
            .find(|m| m.id == "x-dm")
            .unwrap()
            .state = MediaFileState::Failed;
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        let removed = store.prune_finished_sessions(0);
        assert_eq!(removed, 1);
        assert!(!temp.exists(), "M4: retained temp of the pruned failed session is removed");
        assert!(outside.exists(), "only .loom-danmaku/*.xml.tmp paths are ever removed");
        assert!(wrong_name.exists(), "non-.xml.tmp files are untouched");
        assert!(store.sessions.is_empty() && store.danmaku_sessions.is_empty() && store.danmaku_bindings.is_empty());
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        // The media row for the pruned session is gone, so a later recovery
        // sweep would no longer have found the temp; pruning did.
        fs::remove_dir_all(dir.path()).unwrap();
    }

    #[test]
    fn legacy_monitor_fields_load_cleanly_and_attempt_snapshot_round_trips_without_schema_bump() {
        use crate::recording::AttemptConfigSnapshot;

        let dir = TempDir::new();
        let mut store = sample_store();
        // Old Manual/Off rows had auto_record=false; that stays authoritative.
        store.rooms[0].auto_record = false;
        // Deliberately invalid content values: a snapshot is immutable
        // historical evidence, never validated or used to resume work.
        let snapshot = AttemptConfigSnapshot {
            quality: 0,
            records_dir: String::new(),
            segment_mode: crate::models::RecorderSegmentMode::Time,
            segment_minutes: 0,
            save_cover: true,
            ..Default::default()
        };
        store.attempts[0].config = Some(snapshot.clone());
        assert!(
            store.validate().is_empty(),
            "config snapshot values must not be validated: {:?}",
            store.validate()
        );
        // Write raw JSON carrying the removed legacy monitor key and a
        // current-live skip marker.
        let mut value = serde_json::to_value(&store).unwrap();
        value["rooms"][0]["monitor_mode"] = serde_json::json!("off");
        value["rooms"][0]["skip_live"] = serde_json::json!({
            "live_started_at": null,
            "skipped_at": "2026-12-28T10:00:00Z"
        });
        write_raw_store(dir.path(), &value.to_string());

        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg)
            .unwrap()
            .store;
        let room = &loaded.rooms[0];
        assert!(!room.auto_record, "legacy Off rows stay auto_record=false");
        assert_eq!(
            room.skip_live.as_ref().and_then(|skip| skip.live_started_at),
            None,
            "skip_live loads across restart"
        );
        assert!(room.skip_live.is_some());
        assert_eq!(loaded.attempts[0].config, Some(snapshot));
        assert!(loaded.validate().is_empty(), "{:?}", loaded.validate());
        // Re-saving the loaded store writes only the current shape.
        loaded.save(dir.path()).unwrap();

        let saved: Value =
            serde_json::from_str(&fs::read_to_string(store_path(dir.path())).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], 2, "removing the fields is schema-compatible");
        assert_eq!(saved["rooms"][0]["auto_record"], false);
        assert!(
            saved["rooms"][0].get("monitor_mode").is_none(),
            "removed monitor_mode is not written back: {saved}"
        );
        assert_eq!(
            saved["rooms"][0]["skip_live"]["skipped_at"],
            "2026-12-28T10:00:00Z",
            "skip_live round-trips: {saved}"
        );
        assert_eq!(saved["attempts"][0]["config"]["save_cover"], true);
    }

    #[test]
    fn schema_one_store_keeps_attempt_config_and_normalizes_to_schema_two() {
        use crate::recording::AttemptConfigSnapshot;

        let dir = TempDir::new();
        let mut store = sample_store();
        let snapshot = AttemptConfigSnapshot {
            quality: 8000,
            records_dir: "D:/rec".into(),
            save_cover: true,
            ..Default::default()
        };
        store.attempts[0].config = Some(snapshot.clone());
        let mut value = serde_json::to_value(&store).unwrap();
        value["schema_version"] = serde_json::json!(1);
        write_raw_store(dir.path(), &value.to_string());

        let outcome = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert_eq!(outcome.store.schema_version, SCHEMA_VERSION);
        assert_eq!(outcome.store.attempts[0].config, Some(snapshot.clone()));
        let saved: Value =
            serde_json::from_str(&fs::read_to_string(store_path(dir.path())).unwrap()).unwrap();
        assert_eq!(saved["schema_version"], 2);
        assert_eq!(saved["attempts"][0]["config"]["quality"], 8000);
        assert_eq!(saved["attempts"][0]["config"]["records_dir"], "D:/rec");
    }

    #[test]
    fn old_attempt_rows_without_config_load_none() {
        let dir = TempDir::new();
        let mut value = serde_json::to_value(sample_store()).unwrap();
        value["schema_version"] = serde_json::json!(SCHEMA_VERSION);
        let attempts = value["attempts"].as_array_mut().unwrap();
        attempts[0].as_object_mut().unwrap().remove("config");
        write_raw_store(dir.path(), &value.to_string());
        let loaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg)
            .unwrap()
            .store;
        assert!(loaded.attempts[0].config.is_none());
    }
}
