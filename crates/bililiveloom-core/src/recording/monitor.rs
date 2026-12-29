//! Per-room monitoring projection helper.
//!
//! The persisted intent is a single boolean (`auto_record`): every room in the
//! pool is always polled and notified, and a room with `auto_record` enabled
//! auto-starts recording when it is live. This module is pure; all side effects
//! (store/mirror writes, caches) live in the backend.

use crate::models::RecorderRoom;

/// Project the authoritative `auto_record` switch and the cached poll status
/// onto the desktop-facing `RecorderRoom`. Every room is polled regardless of
/// the switch, so `is_streaming` always follows the poll status.
pub fn project_recorder_room(room: &mut RecorderRoom, auto_record: bool, live_status: u8) {
    room.auto_record = auto_record;
    room.is_streaming = live_status == 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::{EngineKind, RecordingStore, Room};

    #[test]
    fn projection_sets_auto_record_and_live_status() {
        let mut view = RecorderRoom::default();
        project_recorder_room(&mut view, true, 1);
        assert!(view.auto_record && view.is_streaming);
        project_recorder_room(&mut view, false, 1);
        assert!(!view.auto_record && view.is_streaming, "off-switch rooms are still polled");
        project_recorder_room(&mut view, true, 0);
        assert!(view.auto_record && !view.is_streaming);
    }

    #[test]
    fn legacy_room_rows_with_removed_monitor_fields_load_cleanly() {
        // Old stores carried `monitor_mode`; serde ignores the unknown key and
        // `auto_record` stays authoritative (old Auto -> true, old
        // Manual/Off -> false). A persisted `skip_live` marker is real state
        // and must load again.
        let legacy_auto: Room = serde_json::from_str(
            r#"{"room_id":5440,"auto_record":true,"monitor_mode":"auto","skip_live":{"live_started_at":null,"skipped_at":"2026-12-28T10:00:00Z"}}"#,
        )
        .unwrap();
        assert!(legacy_auto.auto_record);
        assert!(legacy_auto.skip_live.is_some());
        let legacy_manual: Room = serde_json::from_str(
            r#"{"room_id":5441,"auto_record":false,"monitor_mode":"manual"}"#,
        )
        .unwrap();
        assert!(!legacy_manual.auto_record);
        assert!(legacy_manual.skip_live.is_none(), "old JSON without skip_live loads None");
        let legacy_off: Room = serde_json::from_str(
            r#"{"room_id":5442,"auto_record":false,"monitor_mode":"off","skip_live":{"live_started_at":null,"skipped_at":"2026-12-28T10:00:00Z"}}"#,
        )
        .unwrap();
        assert!(!legacy_off.auto_record);
        // auto_record wins even if an old file disagreed with monitor_mode.
        let conflicting: Room = serde_json::from_str(
            r#"{"room_id":5443,"auto_record":true,"monitor_mode":"off"}"#,
        )
        .unwrap();
        assert!(conflicting.auto_record);

        let json = serde_json::to_value(&legacy_auto).unwrap();
        assert!(json.get("monitor_mode").is_none(), "removed field must not be written");
        assert_eq!(json["skip_live"]["skipped_at"], "2026-12-28T10:00:00Z");
        assert_eq!(json["auto_record"], true);
    }

    #[test]
    fn legacy_mirror_rows_with_removed_monitor_fields_load_cleanly() {
        let mut mirror: crate::models::FfmpegManagedRoom = serde_json::from_str(
            r#"{"room_id":5440,"auto_record":true,"monitor_mode":"auto","skip_live":{"live_started_at":null,"skipped_at":"2026-12-28T10:00:00Z"}}"#,
        )
        .unwrap();
        assert!(mirror.auto_record);
        assert!(mirror.skip_live.is_some());
        let json = serde_json::to_value(&mirror).unwrap();
        assert!(json.get("monitor_mode").is_none());
        assert_eq!(json["skip_live"]["skipped_at"], "2026-12-28T10:00:00Z");
        mirror.auto_record = false;

        let off: crate::models::FfmpegManagedRoom = serde_json::from_str(
            r#"{"room_id":5442,"auto_record":false,"monitor_mode":"off"}"#,
        )
        .unwrap();
        assert!(!off.auto_record);
        assert!(off.skip_live.is_none());
    }

    #[test]
    fn boolean_switch_persists_through_store_save_load() {
        let dir = std::env::temp_dir().join(format!(
            "blt-monitor-store-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut store = RecordingStore::default();
        store.rooms.push(Room::new(5440, true, chrono::Utc::now()));
        store.rooms.push(Room::new(5441, false, chrono::Utc::now()));
        store.save(&dir).unwrap();
        let loaded = RecordingStore::load(&dir, EngineKind::Ffmpeg).unwrap().store;
        assert!(loaded.rooms.iter().find(|r| r.room_id == 5440).unwrap().auto_record);
        assert!(!loaded.rooms.iter().find(|r| r.room_id == 5441).unwrap().auto_record);
        assert_eq!(loaded.schema_version, crate::recording::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_attempt_rows_without_config_load_none() {
        let old: crate::recording::RecordingAttempt = serde_json::from_str(
            r#"{"id":"old","session_id":"s","room_id":1,"engine":"ffmpeg","state":"failed"}"#,
        )
        .unwrap();
        assert!(old.config.is_none());
        let json = serde_json::to_value(&old).unwrap();
        assert!(json.get("config").is_none(), "None must not be serialized");
    }
}
