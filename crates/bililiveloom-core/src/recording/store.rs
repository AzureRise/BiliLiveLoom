//! Durable recording store: load/save, one-time legacy room import and
//! startup recovery.
//!
//! The store is a single JSON document at `<data_dir>/recording/store.json`,
//! written atomically through [`crate::fsutil::write_json`]. Legacy
//! `ffmpeg-rooms.json` / `v2-rooms.json` files are read exactly once (gated by
//! `legacy_rooms_imported`) and are never modified. Recovery is a pure state
//! pass with injectable file-size lookup so it can be tested without disk I/O.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use super::model::{
    DanmakuCapture, DanmakuCaptureState, DanmakuStopReason, EngineKind, LiveEndReason,
    LiveSession, MediaFile, MediaFileState, RecordingAttempt, Room,
};
use crate::fsutil::write_json;

/// Current on-disk schema version.
pub const SCHEMA_VERSION: u32 = 1;
/// Sub-directory under the app data directory that holds the store.
pub const STORE_DIR: &str = "recording";
/// Store file name.
pub const STORE_FILE: &str = "store.json";
/// Legacy room list written by the in-process FFmpeg engine.
pub const FFMPEG_ROOMS_FILE: &str = "ffmpeg-rooms.json";
/// Legacy room mirror written for the BililiveRecorder engine.
pub const V2_ROOMS_FILE: &str = "v2-rooms.json";

/// `<data_dir>/recording/store.json`
pub fn store_path(data_dir: &Path) -> PathBuf {
    data_dir.join(STORE_DIR).join(STORE_FILE)
}

/// Store I/O or schema failure.
#[derive(Debug)]
pub enum StoreError {
    Io { path: PathBuf, message: String },
    Json { path: PathBuf, message: String },
    UnsupportedSchema { found: u32, supported: u32 },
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
                "录制存储版本 {found} 高于当前支持的版本 {supported}，已拒绝加载以免损坏数据"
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

/// Result of a legacy-room import pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// The one-time gate had already been crossed; nothing was read.
    pub already_imported: bool,
    pub rooms_added: usize,
    /// Legacy rows whose `room_id` was already present in the pool. Existing
    /// rows are never overwritten by the import.
    pub rooms_skipped_existing: usize,
    /// Rooms present in both legacy files (whichever value won).
    pub conflicts: usize,
    pub warnings: Vec<String>,
}

impl ImportReport {
    pub fn changed(&self) -> bool {
        self.rooms_added > 0
    }
}

/// Counts of entities repaired by startup recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub sessions_ended: usize,
    pub attempts_interrupted: usize,
    pub media_files_closed: usize,
    pub media_files_failed: usize,
    pub media_files_missing: usize,
    pub danmaku_captures_stopped: usize,
}

impl RecoveryReport {
    pub fn changed(&self) -> bool {
        self.sessions_ended > 0
            || self.attempts_interrupted > 0
            || self.media_files_closed > 0
            || self.media_files_failed > 0
            || self.media_files_missing > 0
            || self.danmaku_captures_stopped > 0
    }
}

/// The whole recording domain store. Unknown JSON fields are ignored and every
/// missing field falls back to a default, so older/newer files stay readable
/// within the supported schema version.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingStore {
    pub schema_version: u32,
    /// One-time gate for importing the legacy room files.
    pub legacy_rooms_imported: bool,
    pub rooms: Vec<Room>,
    pub sessions: Vec<LiveSession>,
    pub attempts: Vec<RecordingAttempt>,
    pub media_files: Vec<MediaFile>,
    pub danmaku_captures: Vec<DanmakuCapture>,
}

impl Default for RecordingStore {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            legacy_rooms_imported: false,
            rooms: Vec::new(),
            sessions: Vec::new(),
            attempts: Vec::new(),
            media_files: Vec::new(),
            danmaku_captures: Vec::new(),
        }
    }
}

impl RecordingStore {
    fn read(path: &Path) -> Result<Self, StoreError> {
        let text = fs::read_to_string(path).map_err(|err| StoreError::Io {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        let store: Self = serde_json::from_str(&text).map_err(|err| StoreError::Json {
            path: path.to_path_buf(),
            message: err.to_string(),
        })?;
        if store.schema_version > SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchema {
                found: store.schema_version,
                supported: SCHEMA_VERSION,
            });
        }
        Ok(store)
    }

    /// Load the store, creating it if missing. On the first successful load the
    /// legacy room files are imported once; later loads never re-import, even
    /// if the legacy files later change or reappear.
    ///
    /// `preferred_engine` only decides which legacy file wins when both files
    /// list the same room id. Startup recovery is **not** run here; use
    /// [`Self::open`] for the load + recover + persist sequence.
    pub fn load(data_dir: &Path, preferred_engine: EngineKind) -> Result<Self, StoreError> {
        let path = store_path(data_dir);
        let existed = path.is_file();
        let mut store = if existed {
            Self::read(&path)?
        } else {
            Self::default()
        };
        let mut dirty = !existed;

        if store.schema_version < SCHEMA_VERSION {
            store.schema_version = SCHEMA_VERSION;
            dirty = true;
        }
        if !store.legacy_rooms_imported {
            let _ = store.import_legacy_once(data_dir, preferred_engine);
            dirty = true;
        }
        if dirty {
            store.save(data_dir)?;
        }
        Ok(store)
    }

    /// Persist atomically to `<data_dir>/recording/store.json`. The current
    /// schema version is always written, regardless of the in-memory value.
    pub fn save(&self, data_dir: &Path) -> Result<(), StoreError> {
        let path = store_path(data_dir);
        let mut snapshot = self.clone();
        snapshot.schema_version = SCHEMA_VERSION;
        write_json(&path, &snapshot).map_err(|err| StoreError::Io {
            path,
            message: err.to_string(),
        })
    }

    /// Load/create and run startup recovery, persisting the store if recovery
    /// changed anything.
    pub fn open(
        data_dir: &Path,
        preferred_engine: EngineKind,
        now: DateTime<Utc>,
    ) -> Result<(Self, RecoveryReport), StoreError> {
        let mut store = Self::load(data_dir, preferred_engine)?;
        let report = store.recover_after_restart(now);
        if report.changed() {
            store.save(data_dir)?;
        }
        Ok((store, report))
    }

    /// One-time legacy import gate. Reads both legacy files, merges missing
    /// rooms additively, sets `legacy_rooms_imported`, and returns a report.
    /// It does not save; [`Self::load`] does. Calling it again is a no-op.
    /// Unreadable/corrupt legacy files become warnings, not errors, so a bad
    /// legacy file can never block startup.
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

        let (ffmpeg, mut read_warnings) = read_legacy_rooms(&data_dir.join(FFMPEG_ROOMS_FILE));
        let (v2, warnings) = read_legacy_rooms(&data_dir.join(V2_ROOMS_FILE));
        read_warnings.extend(warnings);

        let mut report = self.merge_legacy_rooms(&ffmpeg, &v2, preferred_engine);
        read_warnings.append(&mut report.warnings);
        report.warnings = read_warnings;
        self.legacy_rooms_imported = true;
        report
    }

    /// Pure merge of legacy rows into the pool. Only missing rooms are added;
    /// existing pool rows are left untouched, so repeated calls with the same
    /// inputs are idempotent.
    ///
    /// When both legacy files list the same room, `preferred_engine` selects
    /// whose `auto_record` and non-empty name/title win (FFmpeg -> 
    /// `ffmpeg-rooms.json`; Bililive/Mesio -> `v2-rooms.json`). A mismatch in
    /// `auto_record` is also reported as a warning.
    pub fn merge_legacy_rooms(
        &mut self,
        ffmpeg: &[LegacyManagedRoom],
        v2: &[LegacyManagedRoom],
        preferred_engine: EngineKind,
    ) -> ImportReport {
        let (primary, secondary, primary_label) = match preferred_engine {
            EngineKind::Ffmpeg => (ffmpeg, v2, "FFmpeg 引擎"),
            EngineKind::Bililive | EngineKind::Mesio => (v2, ffmpeg, "录播姬引擎"),
        };
        let now = Utc::now();
        let mut report = ImportReport::default();

        // Stable order: primary-file rooms first, then secondary-only rooms.
        let mut order: Vec<u32> = Vec::new();
        for legacy in primary.iter().chain(secondary.iter()) {
            if legacy.room_id == 0 {
                report
                    .warnings
                    .push("忽略旧版直播间记录：直播间号为 0".to_string());
                continue;
            }
            if !order.contains(&legacy.room_id) {
                order.push(legacy.room_id);
            }
        }

        for room_id in order {
            let primary_row = primary.iter().find(|row| row.room_id == room_id);
            let secondary_row = secondary.iter().find(|row| row.room_id == room_id);
            let chosen = match (primary_row, secondary_row) {
                (Some(primary_row), _) => primary_row,
                (None, Some(secondary_row)) => secondary_row,
                (None, None) => continue,
            };
            if primary_row.is_some() && secondary_row.is_some() {
                report.conflicts += 1;
                let primary_auto = primary_row.map(|row| row.auto_record);
                let secondary_auto = secondary_row.map(|row| row.auto_record);
                if primary_auto != secondary_auto {
                    report.warnings.push(format!(
                        "旧版直播间 {room_id} 的自动录制开关在两个引擎间不一致，已采用{primary_label}的设置"
                    ));
                }
            }
            if self.rooms.iter().any(|room| room.room_id == room_id) {
                report.rooms_skipped_existing += 1;
                continue;
            }

            let fallback = secondary_row.filter(|_| primary_row.is_some());
            let name = if chosen.name.trim().is_empty() {
                fallback.map(|row| row.name.clone()).unwrap_or_default()
            } else {
                chosen.name.clone()
            };
            let title = if chosen.title.trim().is_empty() {
                fallback.map(|row| row.title.clone()).unwrap_or_default()
            } else {
                chosen.title.clone()
            };

            self.rooms.push(Room {
                room_id,
                auto_record: chosen.auto_record,
                name,
                title,
                created_at: now,
                updated_at: now,
                ..Room::default()
            });
            report.rooms_added += 1;
        }
        report
    }

    /// Repair state left behind by an unclean shutdown. Uses the filesystem to
    /// observe sizes for non-terminal media files.
    ///
    /// - Live/Ending sessions become Ended with `Interrupted`.
    /// - Non-terminal attempts become Failed with `Interrupted`.
    /// - Non-terminal media files are finalized: non-empty on-disk files become
    ///   Closed (size refreshed), empty files become Failed, and missing files
    ///   become Missing.
    /// - Non-terminal danmaku captures become Stopped with `Interrupted`.
    ///
    /// The pass is idempotent: running it again reports no changes.
    pub fn recover_after_restart(&mut self, now: DateTime<Utc>) -> RecoveryReport {
        self.recover_after_restart_with(now, |path| {
            fs::metadata(path).ok().map(|meta| meta.len())
        })
    }

    /// Same as [`Self::recover_after_restart`] with an injectable file-size
    /// lookup (`Some(len)` if the file exists, `None` if it is missing).
    pub fn recover_after_restart_with<F>(
        &mut self,
        now: DateTime<Utc>,
        file_size: F,
    ) -> RecoveryReport
    where
        F: Fn(&str) -> Option<u64>,
    {
        let mut report = RecoveryReport::default();

        for session in &mut self.sessions {
            if !session.state.is_terminal()
                && session
                    .end(LiveEndReason::Interrupted, now)
                    .is_ok()
            {
                report.sessions_ended += 1;
            }
        }

        for attempt in &mut self.attempts {
            if !attempt.state.is_terminal()
                && attempt
                    .interrupt(
                        "应用上次退出时录制尝试尚未结束，已标记为中断",
                        now,
                    )
                    .is_ok()
            {
                report.attempts_interrupted += 1;
            }
        }

        for file in &mut self.media_files {
            if file.state.is_terminal() {
                continue;
            }
            if file.state != MediaFileState::Finalizing
                && file.begin_finalizing().is_err()
            {
                continue;
            }
            let observed = file_size(&file.path);
            match observed {
                Some(size) if size > 0 => {
                    if file.close(now, size, None).is_ok() {
                        report.media_files_closed += 1;
                    }
                }
                Some(_) => {
                    if file.fail(now, "录制文件为空，已标记为失败").is_ok() {
                        report.media_files_failed += 1;
                    }
                }
                None => {
                    if file.mark_missing(now, "重启恢复时未找到录制文件").is_ok() {
                        report.media_files_missing += 1;
                    }
                }
            }
        }

        for capture in &mut self.danmaku_captures {
            if capture.state != DanmakuCaptureState::Stopped
                && capture
                    .stop(DanmakuStopReason::Interrupted, now)
                    .is_ok()
            {
                report.danmaku_captures_stopped += 1;
            }
        }

        report
    }
}

fn read_legacy_rooms(path: &Path) -> (Vec<LegacyManagedRoom>, Vec<String>) {
    match fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str::<Vec<LegacyManagedRoom>>(&text) {
            Ok(rooms) => (rooms, Vec::new()),
            Err(err) => (
                Vec::new(),
                vec![format!(
                    "无法解析旧版直播间文件 {}：{err}",
                    path.display()
                )],
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), Vec::new()),
        Err(err) => (
            Vec::new(),
            vec![format!(
                "无法读取旧版直播间文件 {}：{err}",
                path.display()
            )],
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::model::{
        AttemptEndCause, AttemptState, AttemptTrigger, DanmakuStopReason, LiveEndReason,
        LiveSessionState, MediaFileKind, MediaFileOwner, MediaFileState, RecordingAttempt,
    };
    use std::fs;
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
        session.danmaku_captures.push("d1".into());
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

        let mut capture = DanmakuCapture::new("d1", "s1", 5440, at(1));
        capture.mark_connected().unwrap();
        store.danmaku_captures.push(capture);

        store
    }

    #[test]
    fn store_roundtrips_through_json_without_losing_fields() {
        let dir = TempDir::new();
        let store = sample_store();
        store.save(dir.path()).unwrap();
        assert!(store_path(dir.path()).is_file());

        let loaded = RecordingStore::load(dir.path(), EngineKind::Bililive).unwrap();
        assert_eq!(loaded, store);

        // JSON shape used by the UI/tests stays readable and compact.
        let value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(store_path(dir.path())).unwrap()).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["legacy_rooms_imported"], true);
        assert_eq!(value["rooms"][0]["room_id"], 5440);
        assert_eq!(value["rooms"][0]["overrides"]["quality"], 25_000);
        assert!(value["rooms"][0]["overrides"].get("engine").is_none());
        assert_eq!(value["media_files"][0]["owner"]["kind"], "attempt");
        assert_eq!(value["media_files"][0]["owner"]["id"], "a1");
        assert_eq!(value["attempts"][0]["trigger"], "auto");
        assert_eq!(value["danmaku_captures"][0]["state"], "receiving");
    }

    #[test]
    fn load_creates_and_persists_an_empty_store() {
        let dir = TempDir::new();
        let store = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert!(store.legacy_rooms_imported);
        assert!(store.rooms.is_empty());
        assert!(store_path(dir.path()).is_file());

        let again = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert_eq!(again, store);
    }

    #[test]
    fn legacy_import_is_one_time_and_prefers_the_active_engine() {
        let dir = TempDir::new();
        fs::write(
            dir.path().join(FFMPEG_ROOMS_FILE),
            r#"[
                {"room_id":5440,"auto_record":true,"name":"主播A","title":"标题A"},
                {"room_id":100,"auto_record":false,"name":"仅FFmpeg","title":"F"}
            ]"#,
        )
        .unwrap();
        fs::write(
            dir.path().join(V2_ROOMS_FILE),
            r#"[
                {"room_id":5440,"auto_record":false,"name":"","title":"标题B"},
                {"room_id":200,"auto_record":true,"name":"仅录播姬","title":"V"}
            ]"#,
        )
        .unwrap();

        // BililiveRecorder is the preferred engine: v2 wins conflicts, but the
        // missing v2 name falls back to the FFmpeg row's non-empty name.
        let store = RecordingStore::load(dir.path(), EngineKind::Bililive).unwrap();
        assert!(store.legacy_rooms_imported);
        assert_eq!(
            store.rooms.iter().map(|r| r.room_id).collect::<Vec<_>>(),
            vec![5440, 200, 100]
        );
        let room = store.rooms.iter().find(|r| r.room_id == 5440).unwrap();
        assert!(!room.auto_record, "v2 setting must win for Bililive");
        assert_eq!(room.name, "主播A");
        assert_eq!(room.title, "标题B");
        assert!(room.overrides.engine.is_none());
        assert!(store.rooms.iter().all(|r| r.overrides == Default::default()));
        assert!(store
            .rooms
            .iter()
            .find(|r| r.room_id == 100)
            .is_some_and(|r| !r.auto_record));
        assert!(store
            .rooms
            .iter()
            .find(|r| r.room_id == 200)
            .is_some_and(|r| r.auto_record));

        // Changing/replacing legacy files later must not re-import.
        fs::write(
            dir.path().join(V2_ROOMS_FILE),
            r#"[{"room_id":999,"auto_record":true,"name":"新的","title":"新的"}]"#,
        )
        .unwrap();
        let again = RecordingStore::load(dir.path(), EngineKind::Bililive).unwrap();
        assert_eq!(again, store);
        assert!(again.rooms.iter().all(|r| r.room_id != 999));

        // The legacy files themselves are never modified by the app.
        assert!(fs::read_to_string(dir.path().join(FFMPEG_ROOMS_FILE))
            .unwrap()
            .contains("主播A"));
    }

    #[test]
    fn legacy_import_never_overwrites_pool_rooms_and_is_idempotent() {
        let ffmpeg = vec![
            LegacyManagedRoom {
                room_id: 5440,
                auto_record: true,
                name: "主播A".into(),
                title: "标题A".into(),
            },
            LegacyManagedRoom {
                room_id: 100,
                auto_record: false,
                name: "仅FFmpeg".into(),
                title: "F".into(),
            },
        ];
        let v2 = vec![
            LegacyManagedRoom {
                room_id: 5440,
                auto_record: false,
                name: String::new(),
                title: "标题B".into(),
            },
            LegacyManagedRoom {
                room_id: 200,
                auto_record: true,
                name: "仅录播姬".into(),
                title: "V".into(),
            },
        ];

        // FFmpeg preferred: ffmpeg wins the conflict and its order comes first.
        let mut store = RecordingStore::default();
        let first = store.merge_legacy_rooms(&ffmpeg, &v2, EngineKind::Ffmpeg);
        assert_eq!(first.rooms_added, 3);
        assert_eq!(first.conflicts, 1);
        assert!(!first.already_imported);
        assert!(first
            .warnings
            .iter()
            .any(|warning| warning.contains("不一致")));
        assert_eq!(
            store.rooms.iter().map(|r| r.room_id).collect::<Vec<_>>(),
            vec![5440, 100, 200]
        );
        let room = store.rooms.iter().find(|r| r.room_id == 5440).unwrap();
        assert!(room.auto_record);
        assert_eq!(room.name, "主播A");
        assert_eq!(room.title, "标题A");

        let snapshot = store.clone();
        let second = store.merge_legacy_rooms(&ffmpeg, &v2, EngineKind::Ffmpeg);
        assert_eq!(second.rooms_added, 0);
        assert_eq!(second.rooms_skipped_existing, 3);
        assert_eq!(store, snapshot, "second merge must not change the pool");
        assert_eq!(store.rooms.len(), 3);

        // Room 0 rows are ignored with a warning.
        let zero = vec![LegacyManagedRoom {
            room_id: 0,
            auto_record: true,
            name: String::new(),
            title: String::new(),
        }];
        let report = store.merge_legacy_rooms(&zero, &[], EngineKind::Ffmpeg);
        assert_eq!(report.rooms_added, 0);
        assert_eq!(report.warnings.len(), 1);
        assert_eq!(store, snapshot);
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
    fn corrupt_legacy_file_is_reported_but_does_not_block_import() {
        let dir = TempDir::new();
        fs::write(dir.path().join(FFMPEG_ROOMS_FILE), "{not json").unwrap();
        fs::write(
            dir.path().join(V2_ROOMS_FILE),
            r#"[{"room_id":200,"auto_record":true,"name":"仅录播姬","title":"V"}]"#,
        )
        .unwrap();
        let mut store = RecordingStore::default();
        let report = store.import_legacy_once(dir.path(), EngineKind::Ffmpeg);
        assert_eq!(report.rooms_added, 1);
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("无法解析旧版直播间文件")));
        assert!(store.legacy_rooms_imported);
        assert_eq!(store.rooms[0].room_id, 200);
    }

    #[test]
    fn recovery_repairs_non_terminal_entities_and_is_idempotent() {
        let mut store = RecordingStore::default();

        store.sessions.push(LiveSession::start("s-live", 5440, at(0)));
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
        done.mark_running(at(1)).unwrap();
        done.begin_finalizing(AttemptEndCause::EngineExited, at(2))
            .unwrap();
        done.complete(at(3)).unwrap();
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

        let mut active_capture = DanmakuCapture::new("d-active", "s-live", 5440, at(0));
        active_capture.mark_connected().unwrap();
        let mut done_capture = DanmakuCapture::new("d-done", "s-live", 5440, at(0));
        done_capture.stop(DanmakuStopReason::Disabled, at(1)).unwrap();
        let done_capture_before = done_capture.clone();
        store
            .danmaku_captures
            .extend([active_capture, done_capture]);

        let sizes: &[(&str, u64)] = &[("C:/rec/ok.flv", 100), ("C:/rec/empty.flv", 0)];
        let report = store.recover_after_restart_with(at(10), |path| {
            sizes
                .iter()
                .find(|(known, _)| *known == path)
                .map(|(_, size)| *size)
        });
        assert!(report.changed());
        assert_eq!(report.sessions_ended, 1);
        assert_eq!(report.attempts_interrupted, 2);
        assert_eq!(report.media_files_closed, 1);
        assert_eq!(report.media_files_failed, 1);
        assert_eq!(report.media_files_missing, 1);
        assert_eq!(report.danmaku_captures_stopped, 1);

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
        assert_eq!(running.error.as_ref().unwrap().kind.as_deref(), Some("interrupted"));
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

        let active_capture = store
            .danmaku_captures
            .iter()
            .find(|c| c.id == "d-active")
            .unwrap();
        assert_eq!(active_capture.state, DanmakuCaptureState::Stopped);
        assert_eq!(
            active_capture.stop_reason,
            Some(DanmakuStopReason::Interrupted)
        );
        assert_eq!(active_capture.ended_at, Some(at(10)));
        assert_eq!(
            store
                .danmaku_captures
                .iter()
                .find(|c| c.id == "d-done")
                .unwrap(),
            &done_capture_before
        );

        // Second pass changes nothing and reports nothing.
        let snapshot = store.clone();
        let second = store.recover_after_restart_with(at(11), |_| Some(123));
        assert_eq!(second, RecoveryReport::default());
        assert!(!second.changed());
        assert_eq!(store, snapshot);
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

        let (opened, report) =
            RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(20)).unwrap();
        assert_eq!(report.sessions_ended, 1);
        assert_eq!(report.attempts_interrupted, 1);
        assert_eq!(report.media_files_closed, 1);
        assert_eq!(report.media_files_failed, 0);
        assert_eq!(opened.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(opened.attempts[0].state, AttemptState::Failed);
        assert_eq!(opened.media_files[0].state, MediaFileState::Closed);
        assert_eq!(opened.media_files[0].size_bytes, 42);
        assert_eq!(opened.media_files[0].closed_at, Some(at(20)));

        // Recovery result is persisted; a plain reload sees the repaired state.
        let reloaded = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap();
        assert_eq!(reloaded, opened);
        let second = RecordingStore::open(dir.path(), EngineKind::Ffmpeg, at(21)).unwrap();
        assert!(!second.1.changed());
        assert_eq!(second.0, opened);
    }

    #[test]
    fn newer_schema_version_is_rejected() {
        let dir = TempDir::new();
        let path = store_path(dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut value: serde_json::Value = serde_json::to_value(RecordingStore::default()).unwrap();
        value["schema_version"] = serde_json::json!(SCHEMA_VERSION + 1);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let error = RecordingStore::load(dir.path(), EngineKind::Ffmpeg).unwrap_err();
        assert!(matches!(error, StoreError::UnsupportedSchema { .. }));
        assert!(error.to_string().contains("高于当前支持"));
    }

}
