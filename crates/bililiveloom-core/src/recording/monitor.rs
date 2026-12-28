//! Per-room monitoring intent and "skip this live" state.
//!
//! This module is pure: it holds the persisted small value types plus the
//! observation rules used by the supervisor. All side effects (store/mirror
//! writes, the in-memory stop barrier) live in the backend.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::models::{LiveRoomInfo, RecorderRoom};

/// How a room is monitored. The recording store's `Room` is authoritative; the
/// managed-room mirror carries the same value for older readers.
///
/// * `Auto`   - poll, notify and start recording automatically when live.
/// * `Manual` - poll and notify, but only an explicit start records.
/// * `Off`    - do not poll or auto-start at all. An active recording keeps
///   running (including its one-shot fallback).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode {
    /// Poll and notify, but never auto-start (the legacy `auto_record: false`).
    #[default]
    Manual,
    Auto,
    Off,
}

impl MonitorMode {
    /// Effective mode from the two persisted representations.
    ///
    /// `auto_record` stays the compatibility projection: `true` always means
    /// `Auto` (legacy rows have no `monitor_mode`), and `false` means `Off`
    /// only when `monitor_mode` explicitly says so. Everything else is
    /// `Manual` so legacy `auto_record: false` rows keep their old meaning.
    pub fn resolve(auto_record: bool, explicit: Option<Self>) -> Self {
        if auto_record {
            Self::Auto
        } else if explicit == Some(Self::Off) {
            Self::Off
        } else {
            Self::Manual
        }
    }

    /// Label used by the monitor tab and dashboard badges.
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动监控",
            Self::Manual => "手动监控",
            Self::Off => "监控已停",
        }
    }
}

/// Number of consecutive successful non-live polls that confirms the live has
/// ended. One transient `live_status: 0` must not un-skip the same live.
pub const CONFIRMED_OFFLINE_POLLS: u32 = 2;

/// Why a room is skipped until the current live ends.
///
/// `live_started_at` is Bilibili's live start time (`live_time`). When known it
/// makes the skip identity-keyed: the same broadcast (or an earlier/corrected
/// start time) stays skipped; a start time after `skipped_at` is a new
/// broadcast and clears it. When unknown (`None`) the skip stays conservative
/// until the room is confirmed offline, so a restart while the stream is live
/// cannot auto-record it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SkipMarker {
    pub live_started_at: Option<DateTime<Utc>>,
    pub skipped_at: DateTime<Utc>,
}

impl Default for SkipMarker {
    fn default() -> Self {
        Self {
            live_started_at: None,
            skipped_at: Utc::now(),
        }
    }
}

impl SkipMarker {
    /// Marker for the live currently cached for a room. A missing/unknown
    /// `live_time` produces the conservative unkeyed marker.
    pub fn for_live(info: &LiveRoomInfo, skipped_at: DateTime<Utc>) -> Self {
        Self {
            live_started_at: info.live_started_at,
            skipped_at,
        }
    }

    /// Whether this marker still applies to the observed room state.
    ///
    /// While live:
    /// * same `live_started_at` as the skip -> still skipped;
    /// * current live start unknown -> still skipped (conservative);
    /// * current live start older than/equal to `skipped_at` -> still skipped
    ///   (API clock correction; the identity may move backwards);
    /// * current live start after `skipped_at` -> a new broadcast, no longer
    ///   skipped.
    ///
    /// Not live: the marker no longer applies to the current state. Clearing
    /// the persisted marker on a successful poll is governed by
    /// [`observe_poll`] so a single transient offline poll cannot un-skip the
    /// same live.
    pub fn applies(&self, info: &LiveRoomInfo) -> bool {
        if info.live_status != 1 {
            return false;
        }
        match (self.live_started_at, info.live_started_at) {
            (Some(marker_start), Some(current)) => {
                current == marker_start || current <= self.skipped_at
            }
            // Keyed skip but the current live start is unknown: keep it.
            (Some(_), None) => true,
            // Unkeyed skip: conservative until confirmed offline.
            (None, _) => true,
        }
    }
}

/// Result of observing one successful poll for a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PollObservation {
    /// Consecutive successful non-live polls, including this one (reset to 0
    /// by a live poll). Reset by the caller on modes that stop polling.
    pub offline_streak: u32,
    /// `offline_streak` reached [`CONFIRMED_OFFLINE_POLLS`].
    pub confirmed_offline: bool,
    /// The persisted skip marker should be cleared.
    pub clear_skip: bool,
    /// A live poll showed a new broadcast identity (start time after
    /// `skipped_at`) so the old skip no longer applies.
    pub new_live: bool,
}

/// Observe a successful poll against the persisted skip marker.
///
/// * live + marker still applies -> keep (streak resets);
/// * live + keyed marker no longer applies (new broadcast) -> clear;
/// * non-live -> bump the streak; on the second consecutive successful
///   non-live poll clear any marker (a keyed marker whose `live_time` is
///   missing also falls back to this rule);
/// * poll failures never reach this function and therefore never count.
pub fn observe_poll(
    marker: Option<&SkipMarker>,
    info: &LiveRoomInfo,
    previous_offline_streak: u32,
) -> PollObservation {
    if info.live_status == 1 {
        let applies = marker.is_some_and(|marker| marker.applies(info));
        let new_live = marker.is_some() && !applies;
        PollObservation {
            offline_streak: 0,
            confirmed_offline: false,
            clear_skip: new_live,
            new_live,
        }
    } else {
        let offline_streak = previous_offline_streak.saturating_add(1);
        let confirmed_offline = offline_streak >= CONFIRMED_OFFLINE_POLLS;
        PollObservation {
            offline_streak,
            confirmed_offline,
            clear_skip: confirmed_offline && marker.is_some(),
            new_live: false,
        }
    }
}

/// Project the authoritative mode/marker into the desktop `RecorderRoom`.
/// An `Off` room never reports a live status, even while its cached poll
/// result is stale, because it is no longer being polled.
pub fn project_recorder_room(
    room: &mut RecorderRoom,
    mode: MonitorMode,
    skip_current_live: bool,
    live_status: u8,
) {
    room.monitor_mode = mode;
    room.skip_current_live = skip_current_live;
    room.auto_record = mode == MonitorMode::Auto;
    room.is_streaming = mode != MonitorMode::Off && live_status == 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + seconds, 0).unwrap()
    }

    fn live(live_started_at: Option<DateTime<Utc>>) -> LiveRoomInfo {
        LiveRoomInfo {
            room_id: 1,
            live_status: 1,
            live_started_at,
            ..Default::default()
        }
    }

    fn offline() -> LiveRoomInfo {
        LiveRoomInfo {
            room_id: 1,
            live_status: 0,
            ..Default::default()
        }
    }

    #[test]
    fn mode_resolution_keeps_legacy_auto_record_meaning() {
        assert_eq!(MonitorMode::resolve(true, None), MonitorMode::Auto);
        assert_eq!(MonitorMode::resolve(true, Some(MonitorMode::Manual)), MonitorMode::Auto);
        assert_eq!(MonitorMode::resolve(false, None), MonitorMode::Manual);
        assert_eq!(MonitorMode::resolve(false, Some(MonitorMode::Manual)), MonitorMode::Manual);
        assert_eq!(MonitorMode::resolve(false, Some(MonitorMode::Off)), MonitorMode::Off);
        assert_eq!(MonitorMode::default(), MonitorMode::Manual);
        assert_eq!(
            serde_json::to_value(MonitorMode::Off).unwrap(),
            serde_json::json!("off")
        );
        assert_eq!(
            serde_json::from_str::<MonitorMode>("\"auto\"").unwrap(),
            MonitorMode::Auto
        );
    }

    #[test]
    fn skip_marker_serde_defaults_and_round_trip() {
        // Missing fields load with the conservative defaults.
        let marker: SkipMarker = serde_json::from_str("{}").unwrap();
        assert_eq!(marker.live_started_at, None);
        let mut marker = SkipMarker {
            live_started_at: Some(at(100)),
            skipped_at: at(200),
        };
        let round: SkipMarker = serde_json::from_str(&serde_json::to_string(&marker).unwrap()).unwrap();
        assert_eq!(round, marker);
        let json = serde_json::to_value(marker.clone()).unwrap();
        assert!(json.get("live_started_at").is_some());
        marker.live_started_at = None;
        let round: SkipMarker = serde_json::from_str(&serde_json::to_string(&marker).unwrap()).unwrap();
        assert_eq!(round.live_started_at, None);
    }

    #[test]
    fn keyed_skip_applies_to_same_unknown_and_corrected_start_but_not_new_live() {
        let marker = SkipMarker {
            live_started_at: Some(at(100)),
            skipped_at: at(200),
        };
        assert!(marker.applies(&live(Some(at(100)))), "same broadcast");
        assert!(marker.applies(&live(None)), "unknown current identity stays skipped");
        assert!(marker.applies(&live(Some(at(90)))), "API correction moved start earlier");
        assert!(marker.applies(&live(Some(at(150)))), "start within the skip window");
        assert!(!marker.applies(&live(Some(at(201)))), "new broadcast after the skip");
        assert!(!marker.applies(&offline()), "not live");
        assert!(!marker.applies(&LiveRoomInfo { live_status: 2, ..live(Some(at(100))) }), "replay is not live");
    }

    #[test]
    fn unkeyed_skip_applies_whenever_live_and_needs_confirmed_offline() {
        let marker = SkipMarker {
            live_started_at: None,
            skipped_at: at(200),
        };
        assert!(marker.applies(&live(None)));
        assert!(marker.applies(&live(Some(at(999)))));
        assert!(!marker.applies(&offline()));

        // A single successful non-live poll is not enough: the same live
        // (even at the same start time) stays skipped.
        let one = observe_poll(Some(&marker), &offline(), 0);
        assert_eq!(one.offline_streak, 1);
        assert!(!one.confirmed_offline);
        assert!(!one.clear_skip);
        let back = observe_poll(Some(&marker), &live(Some(at(100))), one.offline_streak);
        assert_eq!(back.offline_streak, 0);
        assert!(!back.clear_skip);

        // Two consecutive successful non-live polls confirm the end.
        let two = observe_poll(Some(&marker), &offline(), one.offline_streak);
        assert!(two.confirmed_offline);
        assert!(two.clear_skip);
    }

    #[test]
    fn keyed_skip_clears_on_new_live_or_confirmed_offline_and_survives_restart() {
        let marker = SkipMarker {
            live_started_at: Some(at(100)),
            skipped_at: at(200),
        };
        // Same live after a transient offline poll: still skipped.
        let one = observe_poll(Some(&marker), &offline(), 0);
        assert!(!one.clear_skip);
        let same = observe_poll(Some(&marker), &live(Some(at(100))), one.offline_streak);
        assert!(same.offline_streak == 0 && !same.clear_skip);

        // A restart while the same live is still running: same identity keeps it.
        let same_after_restart = observe_poll(Some(&marker), &live(Some(at(100))), 0);
        assert!(!same_after_restart.clear_skip && !same_after_restart.new_live);

        // New live after app downtime: start time after skipped_at clears it.
        let new_live = observe_poll(Some(&marker), &live(Some(at(400))), 0);
        assert!(new_live.clear_skip && new_live.new_live);

        // Missing live_time falls back to confirmed-offline only.
        let unknown_live = observe_poll(Some(&marker), &live(None), 0);
        assert!(!unknown_live.clear_skip);
        let first_offline = observe_poll(Some(&marker), &offline(), 0);
        assert!(!first_offline.clear_skip);
        let confirmed = observe_poll(Some(&marker), &offline(), first_offline.offline_streak);
        assert!(confirmed.clear_skip);
    }

    #[test]
    fn observe_poll_without_marker_never_asks_to_clear_and_failures_are_not_observed() {
        let live_obs = observe_poll(None, &live(None), 5);
        assert_eq!(live_obs.offline_streak, 0);
        assert!(!live_obs.clear_skip && !live_obs.new_live && !live_obs.confirmed_offline);

        let first = observe_poll(None, &offline(), 0);
        assert!(!first.confirmed_offline);
        let second = observe_poll(None, &offline(), first.offline_streak);
        assert!(second.confirmed_offline);
        assert!(!second.clear_skip, "nothing to clear without a marker");
        // The caller still removes the transient barrier on confirmed offline.
    }

    #[test]
    fn skip_marker_for_live_keys_on_live_start_time() {
        let keyed = SkipMarker::for_live(&live(Some(at(100))), at(200));
        assert_eq!(keyed.live_started_at, Some(at(100)));
        assert_eq!(keyed.skipped_at, at(200));
        let unkeyed = SkipMarker::for_live(&live(None), at(200));
        assert_eq!(unkeyed.live_started_at, None);
    }

    #[test]
    fn legacy_room_rows_map_auto_record_and_new_monitor_fields_round_trip() {
        use crate::recording::Room;

        let auto: Room = serde_json::from_str(
            r#"{"room_id":5440,"auto_record":true,"name":"主播","title":"标题"}"#,
        )
        .unwrap();
        assert_eq!(auto.monitor_mode, None);
        assert_eq!(auto.skip_live, None);
        assert_eq!(auto.effective_monitor_mode(), MonitorMode::Auto);

        let manual: Room =
            serde_json::from_str(r#"{"room_id":5441,"auto_record":false}"#).unwrap();
        assert_eq!(manual.effective_monitor_mode(), MonitorMode::Manual);

        let mut room = auto.clone();
        room.set_monitor_mode(MonitorMode::Off);
        assert!(!room.auto_record, "auto_record is the compatibility projection");
        room.skip_live = Some(SkipMarker {
            live_started_at: Some(at(100)),
            skipped_at: at(200),
        });
        let json = serde_json::to_value(&room).unwrap();
        assert_eq!(json["monitor_mode"], "off");
        assert_eq!(json["auto_record"], false);
        let round: Room = serde_json::from_value(json).unwrap();
        assert_eq!(round.effective_monitor_mode(), MonitorMode::Off);
        assert_eq!(round.skip_live, room.skip_live);

        room.set_monitor_mode(MonitorMode::Auto);
        assert!(room.auto_record);
        assert_eq!(room.effective_monitor_mode(), MonitorMode::Auto);
        room.set_monitor_mode(MonitorMode::Manual);
        assert!(!room.auto_record);
        assert_eq!(room.effective_monitor_mode(), MonitorMode::Manual);

        let mirror: crate::models::FfmpegManagedRoom =
            serde_json::from_str(r#"{"room_id":5440,"auto_record":true}"#).unwrap();
        assert_eq!(mirror.monitor_mode, None);
        assert_eq!(mirror.skip_live, None);
        assert_eq!(mirror.effective_monitor_mode(), MonitorMode::Auto);
        let mirror_off: crate::models::FfmpegManagedRoom = serde_json::from_str(
            r#"{"room_id":5440,"auto_record":false,"monitor_mode":"off","skip_live":{"live_started_at":null,"skipped_at":"2026-12-28T10:00:00Z"}}"#,
        )
        .unwrap();
        assert_eq!(mirror_off.effective_monitor_mode(), MonitorMode::Off);
        assert!(mirror_off.skip_live.is_some());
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

    #[test]
    fn room_monitor_fields_and_skip_marker_persist_through_store_save_load() {
        use crate::recording::{EngineKind, RecordingStore, Room};

        let dir = std::env::temp_dir().join(format!(
            "blt-monitor-store-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = SkipMarker {
            live_started_at: Some(at(100)),
            skipped_at: at(200),
        };
        let mut room = Room::new(5440, false, at(0));
        room.set_monitor_mode(MonitorMode::Off);
        room.skip_live = Some(marker.clone());
        let mut store = RecordingStore::default();
        store.rooms.push(room);
        store.save(&dir).unwrap();
        let loaded = RecordingStore::load(&dir, EngineKind::Ffmpeg).unwrap().store;
        let room = loaded.rooms.iter().find(|room| room.room_id == 5440).unwrap();
        assert_eq!(room.effective_monitor_mode(), MonitorMode::Off);
        assert_eq!(room.monitor_mode, Some(MonitorMode::Off));
        assert!(!room.auto_record);
        assert_eq!(room.skip_live, Some(marker));
        assert_eq!(loaded.schema_version, crate::recording::SCHEMA_VERSION);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
