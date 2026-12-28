//! Pure read-only projections of the recording domain store.
//!
//! [`RecordingStore`] is the single source of truth for the History tab, the
//! Rooms "上次录制" hint and the recording statistics on the dashboard. The
//! removed legacy `live.json` event aggregation is not consulted anywhere;
//! these helpers only select, sort and sum entities that already exist in the
//! domain store. Video media rows are used for file lists and totals, so
//! danmaku/cover artefacts never inflate recording counts or sizes.

use super::model::{
    AttemptState, LiveSession, LiveSessionState, MediaFile, MediaFileKind, MediaFileOwner,
    MediaFileState, RecordingAttempt,
};
use super::store::RecordingStore;

/// Counts and sums over video media rows. Used for both a whole session (all
/// attempts) and a single attempt.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MediaTotals {
    pub videos: usize,
    pub bytes: u64,
    pub duration_seconds: f64,
}

/// Recording figures shown on the dashboard: session count, non-ended
/// sessions, and video-only bytes/duration across the whole store.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct RecordingStats {
    pub recordings: usize,
    pub active_recordings: usize,
    pub recorded_bytes: u64,
    pub recordings_duration: f64,
}

/// History sessions newest first: `updated_at` descending, then id for a
/// deterministic order. Includes live and ending sessions (they are listed
/// with a 进行中 / 收尾中 label) and every ended session.
pub fn history_sessions(store: &RecordingStore) -> Vec<&LiveSession> {
    let mut sessions: Vec<&LiveSession> = store.sessions.iter().collect();
    sessions.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    sessions
}

/// Video media rows of one session across all of its attempts, ordered by
/// `opened_at` then id. Danmaku and cover media are excluded.
pub fn session_video_media<'a>(
    store: &'a RecordingStore,
    session: &LiveSession,
) -> Vec<&'a MediaFile> {
    let mut media: Vec<&MediaFile> = store
        .media_files
        .iter()
        .filter(|media| {
            media.session_id == session.id
                && media.kind == MediaFileKind::Video
                && matches!(media.owner, MediaFileOwner::Attempt(_))
        })
        .collect();
    media.sort_by(|left, right| {
        left.opened_at
            .cmp(&right.opened_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    media
}

/// Video media rows owned by a single attempt, ordered by `opened_at` then id.
pub fn attempt_video_media<'a>(
    store: &'a RecordingStore,
    attempt: &RecordingAttempt,
) -> Vec<&'a MediaFile> {
    let mut media: Vec<&MediaFile> = store
        .media_files
        .iter()
        .filter(|media| {
            media.session_id == attempt.session_id
                && media.kind == MediaFileKind::Video
                && matches!(&media.owner, MediaFileOwner::Attempt(owner) if owner == &attempt.id)
        })
        .collect();
    media.sort_by(|left, right| {
        left.opened_at
            .cmp(&right.opened_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    media
}

fn totals_of<'a>(media: impl IntoIterator<Item = &'a MediaFile>) -> MediaTotals {
    let mut totals = MediaTotals::default();
    for file in media {
        totals.videos += 1;
        totals.bytes += file.size_bytes;
        totals.duration_seconds += file.duration_seconds.unwrap_or(0.0);
    }
    totals
}

/// Session totals over its video media only (all attempts).
pub fn session_totals(store: &RecordingStore, session: &LiveSession) -> MediaTotals {
    totals_of(session_video_media(store, session))
}

/// Attempt totals over its video media only.
pub fn attempt_totals(store: &RecordingStore, attempt: &RecordingAttempt) -> MediaTotals {
    totals_of(attempt_video_media(store, attempt))
}

/// How many attempts belong to the session. History shows an attempts hint
/// when this is greater than one.
pub fn session_attempt_count(store: &RecordingStore, session: &LiveSession) -> usize {
    store
        .attempts
        .iter()
        .filter(|attempt| attempt.session_id == session.id)
        .count()
}

/// Most recently updated session for a room, or `None` when the room has no
/// recording history. Used for Rooms "上次录制"; ties break on id.
pub fn latest_session_for_room(store: &RecordingStore, room_id: u32) -> Option<&LiveSession> {
    store
        .sessions
        .iter()
        .filter(|session| session.room_id == room_id)
        .max_by(|left, right| {
            left.updated_at
                .cmp(&right.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        })
}

/// Sessions that are not `Ended` (both `Live` and `Ending` count as active).
pub fn active_session_count(store: &RecordingStore) -> usize {
    store
        .sessions
        .iter()
        .filter(|session| session.state != LiveSessionState::Ended)
        .count()
}

/// Dashboard recording figures derived exclusively from the domain store.
/// Bytes and duration are video-only. `recordings` is every retained session.
pub fn dashboard_recording_stats(store: &RecordingStore) -> RecordingStats {
    let totals = totals_of(
        store
            .media_files
            .iter()
            .filter(|media| media.kind == MediaFileKind::Video),
    );
    RecordingStats {
        recordings: store.sessions.len(),
        active_recordings: active_session_count(store),
        recorded_bytes: totals.bytes,
        recordings_duration: totals.duration_seconds,
    }
}

/// UI label for a session state. `Ending` is still active but shown as
/// 收尾中 while it waits for late file events.
pub fn session_state_label(state: LiveSessionState) -> &'static str {
    match state {
        LiveSessionState::Live => "进行中",
        LiveSessionState::Ending => "收尾中",
        LiveSessionState::Ended => "已结束",
    }
}

/// UI label for a video/media file state.
pub fn media_state_label(state: MediaFileState) -> &'static str {
    match state {
        MediaFileState::Opening | MediaFileState::Writing => "写入中",
        MediaFileState::Finalizing => "收尾中",
        MediaFileState::Closed => "已关闭",
        MediaFileState::Failed => "写入失败",
        MediaFileState::Missing => "盘上未找到",
    }
}

/// UI label for an attempt state.
pub fn attempt_state_label(state: AttemptState) -> &'static str {
    match state {
        AttemptState::Preparing => "准备中",
        AttemptState::Running => "录制中",
        AttemptState::Stopping | AttemptState::Finalizing => "收尾中",
        AttemptState::Completed => "已完成",
        AttemptState::Failed => "失败",
        AttemptState::Cancelled => "已取消",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recording::model::{
        AttemptTrigger, EngineKind, LiveEndReason, MediaFileKind, MediaFileState, RecordingAttempt,
    };
    use chrono::{DateTime, Utc};

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    /// Add an ended session with the given attempts and media. Each media row
    /// is (id, kind, state, bytes, duration).
    fn add_session(
        store: &mut RecordingStore,
        id: &str,
        room_id: u32,
        state: LiveSessionState,
        started: DateTime<Utc>,
        updated: DateTime<Utc>,
        attempts: &[(&str, AttemptState, &[(&str, MediaFileKind, MediaFileState, u64, Option<f64>)])],
    ) {
        let mut session = LiveSession::start(id, room_id, started);
        session.state = state;
        session.updated_at = updated;
        if state == LiveSessionState::Ended {
            session.ended_at = Some(updated);
            session.end_reason = Some(LiveEndReason::Offline);
        }
        let mut ordinal = 0u32;
        for (attempt_id, attempt_state, media) in attempts {
            ordinal += 1;
            let mut attempt = RecordingAttempt::new(
                *attempt_id,
                id,
                room_id,
                ordinal,
                AttemptTrigger::Auto,
                EngineKind::Ffmpeg,
                started,
            );
            attempt.state = *attempt_state;
            attempt.started_at = Some(started);
            attempt.ended_at = Some(updated);
            for (media_id, kind, media_state, bytes, duration) in media.iter() {
                let mut file = MediaFile::new(
                    *media_id,
                    id,
                    MediaFileOwner::attempt(*attempt_id),
                    *kind,
                    format!("C:/rec/{media_id}"),
                    format!("{room_id}/{media_id}"),
                    started,
                );
                file.state = *media_state;
                file.size_bytes = *bytes;
                file.duration_seconds = *duration;
                if media_state.is_terminal() {
                    file.closed_at = Some(updated);
                }
                attempt.media_files.push((*media_id).to_string());
                session.media_files.push((*media_id).to_string());
                store.media_files.push(file);
            }
            session.attempts.push((*attempt_id).to_string());
            store.attempts.push(attempt);
        }
        store.sessions.push(session);
    }

    #[test]
    fn empty_store_has_no_history_and_zero_stats() {
        let store = RecordingStore::default();
        assert!(history_sessions(&store).is_empty());
        assert_eq!(latest_session_for_room(&store, 5440), None);
        assert_eq!(active_session_count(&store), 0);
        assert_eq!(dashboard_recording_stats(&store), RecordingStats::default());
        assert_eq!(session_attempt_count(&store, &LiveSession::default()), 0);
    }

    #[test]
    fn history_is_newest_first_and_latest_per_room_is_updated_at_max() {
        let mut store = RecordingStore::default();
        add_session(
            &mut store,
            "s-old",
            5440,
            LiveSessionState::Ended,
            at(0),
            at(10),
            &[("a-old", AttemptState::Completed, &[("m-old", MediaFileKind::Video, MediaFileState::Closed, 10, Some(1.0))])],
        );
        add_session(
            &mut store,
            "s-new",
            5440,
            LiveSessionState::Live,
            at(20),
            at(60),
            &[("a-new", AttemptState::Running, &[("m-new", MediaFileKind::Video, MediaFileState::Writing, 5, None)])],
        );
        add_session(
            &mut store,
            "s-other",
            6000,
            LiveSessionState::Ended,
            at(5),
            at(30),
            &[("a-other", AttemptState::Completed, &[("m-other", MediaFileKind::Video, MediaFileState::Closed, 7, Some(2.0))])],
        );
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        let ids: Vec<&str> = history_sessions(&store).iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["s-new", "s-other", "s-old"]);
        assert_eq!(latest_session_for_room(&store, 5440).map(|s| s.id.as_str()), Some("s-new"));
        assert_eq!(latest_session_for_room(&store, 6000).map(|s| s.id.as_str()), Some("s-other"));
        assert_eq!(latest_session_for_room(&store, 1), None);
        // A tie on updated_at breaks deterministically on id.
        let mut tied = RecordingStore::default();
        for id in ["b", "a"] {
            tied.sessions.push(LiveSession {
                id: id.into(),
                room_id: 1,
                state: LiveSessionState::Ended,
                started_at: at(0),
                ended_at: Some(at(5)),
                updated_at: at(5),
                ..LiveSession::default()
            });
        }
        assert_eq!(latest_session_for_room(&tied, 1).map(|s| s.id.as_str()), Some("b"));
        let order: Vec<&str> = history_sessions(&tied).iter().map(|s| s.id.as_str()).collect();
        assert_eq!(order, vec!["a", "b"]);
    }

    #[test]
    fn totals_are_video_only_and_span_every_attempt() {
        let mut store = RecordingStore::default();
        add_session(
            &mut store,
            "s1",
            5440,
            LiveSessionState::Live,
            at(0),
            at(90),
            &[
                (
                    "a1",
                    AttemptState::Failed,
                    &[
                        ("v1", MediaFileKind::Video, MediaFileState::Closed, 100, Some(10.0)),
                        // Attempt-owned Danmaku rows require a DanmakuBinding
                        // now; use another non-video kind to prove totals are
                        // video-only. Session-bound XML rows are covered by the
                        // store/binding validation tests.
                        ("d1", MediaFileKind::Cover, MediaFileState::Closed, 999, Some(99.0)),
                        ("c1", MediaFileKind::Cover, MediaFileState::Closed, 500, Some(50.0)),
                    ],
                ),
                (
                    "a2",
                    AttemptState::Running,
                    &[
                        ("v2", MediaFileKind::Video, MediaFileState::Writing, 40, None),
                        ("v3", MediaFileKind::Video, MediaFileState::Failed, 2, None),
                    ],
                ),
            ],
        );
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        let session = &store.sessions[0];
        let media = session_video_media(&store, session);
        let ids: Vec<&str> = media.iter().map(|media| media.id.as_str()).collect();
        assert_eq!(ids, vec!["v1", "v2", "v3"], "all attempts' videos, no non-video rows");
        let totals = session_totals(&store, session);
        assert_eq!(totals, MediaTotals { videos: 3, bytes: 142, duration_seconds: 10.0 });
        // Per-attempt totals only cover that attempt's video rows.
        let attempt1 = store.attempts.iter().find(|attempt| attempt.id == "a1").unwrap();
        let attempt2 = store.attempts.iter().find(|attempt| attempt.id == "a2").unwrap();
        assert_eq!(attempt_totals(&store, attempt1), MediaTotals { videos: 1, bytes: 100, duration_seconds: 10.0 });
        assert_eq!(attempt_totals(&store, attempt2), MediaTotals { videos: 2, bytes: 42, duration_seconds: 0.0 });
        assert_eq!(attempt_video_media(&store, attempt1).len(), 1);
        assert_eq!(attempt_video_media(&store, attempt2).len(), 2);
        assert_eq!(session_attempt_count(&store, session), 2);
        // Dashboard stats over the whole store are video-only too.
        let stats = dashboard_recording_stats(&store);
        assert_eq!(stats.recordings, 1);
        assert_eq!(stats.recorded_bytes, 142);
        assert_eq!(stats.recordings_duration, 10.0);
    }

    #[test]
    fn active_count_includes_live_and_ending_but_not_ended() {
        let mut store = RecordingStore::default();
        add_session(
            &mut store,
            "live",
            1,
            LiveSessionState::Live,
            at(0),
            at(10),
            &[("a-live", AttemptState::Running, &[("m-live", MediaFileKind::Video, MediaFileState::Writing, 1, None)])],
        );
        add_session(
            &mut store,
            "ending",
            2,
            LiveSessionState::Ending,
            at(0),
            at(10),
            &[("a-ending", AttemptState::Completed, &[("m-ending", MediaFileKind::Video, MediaFileState::Closed, 2, Some(2.0))])],
        );
        add_session(
            &mut store,
            "ended",
            3,
            LiveSessionState::Ended,
            at(0),
            at(10),
            &[("a-ended", AttemptState::Completed, &[("m-ended", MediaFileKind::Video, MediaFileState::Closed, 3, Some(3.0))])],
        );
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        assert_eq!(active_session_count(&store), 2);
        let stats = dashboard_recording_stats(&store);
        assert_eq!(stats.recordings, 3);
        assert_eq!(stats.active_recordings, 2);
        assert_eq!(stats.recorded_bytes, 6);
        assert_eq!(stats.recordings_duration, 5.0);
        assert_eq!(history_sessions(&store).len(), 3, "ended sessions stay in History");
    }

    #[test]
    fn state_labels_distinguish_active_ending_failed_and_cancelled() {
        assert_eq!(session_state_label(LiveSessionState::Live), "进行中");
        assert_eq!(session_state_label(LiveSessionState::Ending), "收尾中");
        assert_eq!(session_state_label(LiveSessionState::Ended), "已结束");
        assert_eq!(media_state_label(MediaFileState::Opening), "写入中");
        assert_eq!(media_state_label(MediaFileState::Writing), "写入中");
        assert_eq!(media_state_label(MediaFileState::Finalizing), "收尾中");
        assert_eq!(media_state_label(MediaFileState::Closed), "已关闭");
        assert_eq!(media_state_label(MediaFileState::Failed), "写入失败");
        assert_eq!(media_state_label(MediaFileState::Missing), "盘上未找到");
        assert_eq!(attempt_state_label(AttemptState::Preparing), "准备中");
        assert_eq!(attempt_state_label(AttemptState::Running), "录制中");
        assert_eq!(attempt_state_label(AttemptState::Stopping), "收尾中");
        assert_eq!(attempt_state_label(AttemptState::Finalizing), "收尾中");
        assert_eq!(attempt_state_label(AttemptState::Completed), "已完成");
        assert_eq!(attempt_state_label(AttemptState::Failed), "失败");
        assert_eq!(attempt_state_label(AttemptState::Cancelled), "已取消");
    }
}
