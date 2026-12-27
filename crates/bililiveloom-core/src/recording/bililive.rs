//! Read-only-event adapter: normalized BililiveRecorder events -> recording
//! domain entities.
//!
//! BililiveRecorder (录播姬 v2) schedules its own recordings and reports what
//! happened through WebHooks. This module turns those read-only observations
//! into the checked domain entities in [`super::model`], so the recorder's
//! history can live next to directly managed FFmpeg attempts.
//!
//! The function is synchronous and pure with respect to everything except the
//! supplied store: it touches no filesystem, network, process or thread. The
//! caller decides when (and whether) to persist.
//!
//! # Contract
//!
//! * **Caller selects the engine.** Only pass events produced by the
//!   BililiveRecorder WebHook (v2 `EventType` payloads or normalized v3
//!   envelopes). Recognized recording events are, by normalized type or raw
//!   type: `SessionStarted`/`recording.started`,
//!   `SessionEnded`/`recording.stopped`,
//!   `FileOpening`/`recording.output.opened` and
//!   `FileClosed`/`recording.output.closed`. Other event types
//!   (`StreamStarted`, `StreamEnded`, `FileError`, `recording.failed`, ...)
//!   are ignored without mutation and should be handled by the caller. In
//!   particular `StreamEnded` (`stream.ended`) only reports that the room
//!   went offline -- it is also sent when nothing was recording -- so it never
//!   finalizes an attempt or session.
//! * **Every attempt created here records `EngineKind::Bililive`.** The first
//!   attempt of a session is `Auto`; further attempts of the same, still-open
//!   session are `Retry` with `retry_of` pointing at the previous attempt.
//! * **Transactional per event.** The event is applied to a clone. On success
//!   the resulting store is checked with [`RecordingStore::validate`] and only
//!   then swapped in; an error leaves the input store untouched. The caller is
//!   responsible for `save`/`prune_finished_sessions` and for serializing
//!   access.
//! * **Paths are untrusted.** The only path used is `event.relative_path`,
//!   normalized by [`normalize_relative_path`] to a portable relative path.
//!   Absolute paths, drive/UNC prefixes, `..`, alternate data streams and
//!   Windows reinterpretation tricks are rejected. `event.absolute_path` and
//!   `event.records_root` are never read. A full `MediaFile::path` is built
//!   only when the caller passes its own trusted `records_dir`; otherwise the
//!   normalized relative path is stored in both `path` and `relative_path`.
//! * **Identity is namespaced by room.** An explicit recorder session id
//!   becomes `bililive:room:<room>:session:<session-id>`; attempts are
//!   `<session-id>:attempt:<n>` and media are `<attempt-id>:media:<n>`. A
//!   session started without a recorder id gets a deterministic per-room,
//!   per-day id (`...:day:<YYYYMMDD>`, with a numeric suffix if needed);
//!   events without an id are correlated through the room's active session.
//!   An explicit id that names no known session never borrows a different,
//!   already identified active session: an id-less inferred (synthetic)
//!   active session may be bound to it, otherwise the event is ignored or
//!   starts its own history when no session is active.
//! * **Timestamps.** Entity transition timestamps use the event's
//!   `occurred_at` when present and the caller-supplied `now` otherwise.
//!
//! # Lifecycle rules
//!
//! * `SessionStarted` creates a session and a running attempt when the room
//!   has none active, otherwise it reuses the active session/attempt. A start
//!   with a *different explicit* recorder session id replaces an unended
//!   session that already has an identity: the old session ends with
//!   `Replaced` and any attempt without closed media is interrupted. If the
//!   open session was only inferred from id-less events, the explicit id is
//!   bound to that session instead, so the recording is not split in two. A
//!   start with an id that already belongs to an ended session is an
//!   idempotent no-op (history is never reopened).
//! * `FileOpening` adds a video media file owned by the active attempt of the
//!   target session. A normalized path already known in that session is a
//!   no-op. An ended session never gains new media; an `Ending` session still
//!   accepts new media while it waits for its open files.
//! * `FileClosed` moves the matching media through `Finalizing` to `Closed`
//!   with the reported non-zero size/duration. A zero or missing size makes
//!   it `Failed` (a `Close`d media must be non-empty), without violating the
//!   transition rules. Already-terminal media is never rewritten, so repeated
//!   closes are idempotent. A close without a matching opening creates the
//!   media row first, even without any prior start event. After a close, an
//!   `Ending` session finalizes as soon as none of its media remain
//!   non-terminal.
//! * A closed video file alone never ends the attempt or the session; one
//!   attempt may own several media files and is completed when at least one
//!   of them is `Closed`.
//! * `SessionEnded` marks a session with non-terminal media as `Ending` and
//!   leaves its attempts alone; late `FileClosed` events finish them. Once no
//!   media of the session is non-terminal (immediately when there were none),
//!   every non-terminal attempt completes when it owns at least one `Closed`
//!   media and otherwise fails with `NoMedia`; the session ends with
//!   `Offline`. A `FileOpening` arriving while `Ending` is still accepted and
//!   delays finalization until the new file closes too. Repeated end events
//!   do not touch terminal history.
//! * [`expire_ending_sessions`] finalizes stale `Ending` sessions after a
//!   caller-supplied grace period, and [`finish_open_sessions_now`] finalizes
//!   every open session immediately for engine stop/shutdown. Both are pure
//!   store helpers (no timer, thread or I/O): they first fail still-open
//!   media, then complete attempts that own a `Closed` media, fail the rest,
//!   and end the session. Restart recovery
//!   (`RecordingStore::recover_after_restart`) remains the last-resort
//!   fallback for callers that never invoke either helper.
//! * Rooms referenced by handled events are upserted into the pool with
//!   minimal metadata (`auto_record = false`, name/title from the event when
//!   present). Existing room configuration and overrides are never
//!   overwritten.

use chrono::{DateTime, Duration, Utc};
use std::path::{Path, PathBuf};

use super::model::{
    AttemptEndCause, AttemptError, AttemptState, AttemptTrigger, EngineKind, LiveEndReason,
    LiveSession, LiveSessionState, MediaFile, MediaFileKind, MediaFileOwner, MediaFileState,
    RecordingAttempt, Room,
};
use super::store::RecordingStore;
use crate::models::WebhookEvent;

const NO_MEDIA_MESSAGE: &str = "录制会话结束时没有产生可用的媒体文件";
const REPLACED_MESSAGE: &str = "录制会话被新的录制会话替换";
const STALE_FINALIZING_MESSAGE: &str = "上一次录制尝试停留在输出校验阶段，已按无媒体结束";
const OPEN_MEDIA_AT_END_MESSAGE: &str = "录制会话结束时媒体文件仍未关闭";

/// What [`apply_live_event`] did with an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BililiveEventDisposition {
    /// The event changed the store.
    Applied,
    /// The event was already reflected in the store (duplicate delivery,
    /// redelivery after the terminal state, or a late event for terminal
    /// history); the store is unchanged.
    Duplicate,
    /// The event is outside this adapter's contract, or there was no matching
    /// session/history for it to act on (for example an unknown explicit
    /// session id while a different session is active). The store is
    /// unchanged, including the room registry.
    Ignored,
}

/// Result of applying one BililiveRecorder event.
///
/// Identifiers are present when the event resolved to (or created) the
/// corresponding entity. `disposition` always reflects what actually happened
/// to the store, not just what the handler attempted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BililiveEventOutcome {
    pub disposition: BililiveEventDisposition,
    pub session_id: Option<String>,
    pub attempt_id: Option<String>,
    pub media_id: Option<String>,
}

impl BililiveEventOutcome {
    /// `true` iff the store was changed and the caller has something to save.
    pub fn changed(&self) -> bool {
        self.disposition == BililiveEventDisposition::Applied
    }

    fn new(
        disposition: BililiveEventDisposition,
        session_id: Option<String>,
        attempt_id: Option<String>,
        media_id: Option<String>,
    ) -> Self {
        Self {
            disposition,
            session_id,
            attempt_id,
            media_id,
        }
    }

    fn applied(
        session_id: Option<String>,
        attempt_id: Option<String>,
        media_id: Option<String>,
    ) -> Self {
        Self::new(
            BililiveEventDisposition::Applied,
            session_id,
            attempt_id,
            media_id,
        )
    }

    fn duplicate(
        session_id: Option<String>,
        attempt_id: Option<String>,
        media_id: Option<String>,
    ) -> Self {
        Self::new(
            BililiveEventDisposition::Duplicate,
            session_id,
            attempt_id,
            media_id,
        )
    }

    fn ignored(
        session_id: Option<String>,
        attempt_id: Option<String>,
        media_id: Option<String>,
    ) -> Self {
        Self::new(
            BililiveEventDisposition::Ignored,
            session_id,
            attempt_id,
            media_id,
        )
    }

    fn ignored_empty() -> Self {
        Self::new(BililiveEventDisposition::Ignored, None, None, None)
    }
}

/// Apply one normalized BililiveRecorder event to `store`.
///
/// The event is applied transactionally: on `Err` the store is exactly as it
/// was before the call. On `Ok` the caller owns persistence and should save
/// only when [`BililiveEventOutcome::changed`] is true. The full media path is
/// kept relative; use [`apply_live_event_with_records_dir`] when the caller
/// has a trusted recording root.
pub fn apply_live_event(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    now: DateTime<Utc>,
) -> Result<BililiveEventOutcome, String> {
    apply_live_event_with_records_dir(store, event, now, None)
}

/// Same as [`apply_live_event`], but optionally builds each new media file's
/// `path` as `records_dir / <normalized relative path>`.
///
/// `records_dir` must come from trusted local configuration (for example
/// `Settings::records_dir`), never from event data. It is used lexically; this
/// function does not canonicalize or probe the filesystem. With `None`, the
/// normalized relative path is stored in both `MediaFile::path` and
/// `MediaFile::relative_path`.
pub fn apply_live_event_with_records_dir(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    now: DateTime<Utc>,
    records_dir: Option<&Path>,
) -> Result<BililiveEventOutcome, String> {
    let before = store.clone();
    let mut candidate = before.clone();
    let mut outcome = apply_event(&mut candidate, event, now, records_dir)?;
    if outcome.disposition == BililiveEventDisposition::Ignored {
        // An ignored event must be a true no-op, including the room registry
        // that was optimistically ensured before dispatching the event.
        restore_event_room(&mut candidate, &before, event.room_id);
    }
    validate_candidate(&candidate).map_err(|err| format!("{err}，事件未应用"))?;

    outcome.disposition = if candidate != before {
        BililiveEventDisposition::Applied
    } else if outcome.disposition == BililiveEventDisposition::Ignored {
        BililiveEventDisposition::Ignored
    } else {
        BililiveEventDisposition::Duplicate
    };
    *store = candidate;
    Ok(outcome)
}

/// Finalize stale `Ending` sessions after their grace period has elapsed.
///
/// A session is put in `Ending` by [`apply_live_event`] when `SessionEnded`
/// arrives while it still owns open media; this helper is how a caller's
/// timer gives up waiting for the missing `FileClosed` events. A session is
/// stale when `now - session.updated_at >= grace` (the timestamp is refreshed
/// when the session was marked `Ending`, and by later file events that still
/// attach to it). For every stale session:
///
/// * still-open media are marked `Failed` (the domain only allows `Closed`
///   with an observed non-zero size);
/// * every non-terminal attempt owning at least one `Closed` media completes,
///   the others fail with `NoMedia`; and
/// * the session ends with `Offline`.
///
/// Live sessions and `Ending` sessions inside their grace window are left
/// untouched. The pass is transactional and validates the whole store; it
/// returns the number of sessions finalized. Persisting the store remains the
/// caller's job (save when the returned count is non-zero).
pub fn expire_ending_sessions(
    store: &mut RecordingStore,
    now: DateTime<Utc>,
    grace: Duration,
) -> Result<usize, String> {
    let before = store.clone();
    let mut candidate = before.clone();
    let grace = if grace < Duration::zero() {
        Duration::zero()
    } else {
        grace
    };
    let stale: Vec<usize> = candidate
        .sessions
        .iter()
        .enumerate()
        .filter(|(_, session)| {
            session.state == LiveSessionState::Ending
                && now.signed_duration_since(session.updated_at) >= grace
        })
        .map(|(index, _)| index)
        .collect();
    let count = stale.len();
    for session_idx in stale {
        finish_session_now(
            &mut candidate,
            session_idx,
            now,
            LiveEndReason::Offline,
            OPEN_MEDIA_AT_END_MESSAGE,
        )?;
    }
    validate_candidate(&candidate).map_err(|err| format!("{err}，宽限期结束处理未应用"))?;
    *store = candidate;
    Ok(count)
}

/// Immediately finish every session that is not `Ended`.
///
/// This is the forced counterpart of [`expire_ending_sessions`] for engine
/// stop/shutdown, when waiting for `FileClosed` is no longer possible. It
/// finalizes both `Live` and `Ending` sessions in one transaction:
///
/// * still-open media are marked `Failed`;
/// * every non-terminal attempt owning at least one `Closed` media completes,
///   the others fail with the cause matching `reason` (`NoMedia` for
///   `Offline`, `UserStopped` for `UserStopped`, and `Interrupted` for
///   `Interrupted`/`Replaced`/`LegacyImport`); and
/// * the session ends with `reason`.
///
/// Returns the number of sessions finished (0 means nothing was open) and
/// leaves the store untouched on `Err`. Persisting remains the caller's job.
pub fn finish_open_sessions_now(
    store: &mut RecordingStore,
    now: DateTime<Utc>,
    reason: LiveEndReason,
) -> Result<usize, String> {
    let before = store.clone();
    let mut candidate = before.clone();
    let open: Vec<usize> = candidate
        .sessions
        .iter()
        .enumerate()
        .filter(|(_, session)| session.state != LiveSessionState::Ended)
        .map(|(index, _)| index)
        .collect();
    let count = open.len();
    for session_idx in open {
        finish_session_now(
            &mut candidate,
            session_idx,
            now,
            reason,
            OPEN_MEDIA_AT_END_MESSAGE,
        )?;
    }
    validate_candidate(&candidate).map_err(|err| format!("{err}，强制结束处理未应用"))?;
    *store = candidate;
    Ok(count)
}

fn validate_candidate(candidate: &RecordingStore) -> Result<(), String> {
    let violations = candidate.validate();
    if violations.is_empty() {
        return Ok(());
    }
    let joined = violations
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("；");
    Err(format!("录制领域存储校验失败：{joined}"))
}

fn restore_event_room(
    candidate: &mut RecordingStore,
    before: &RecordingStore,
    room_id: Option<u32>,
) {
    let Some(room_id) = room_id.filter(|room_id| *room_id != 0) else {
        return;
    };
    match before.rooms.iter().find(|room| room.room_id == room_id) {
        Some(previous) => {
            if let Some(room) = candidate
                .rooms
                .iter_mut()
                .find(|room| room.room_id == room_id)
            {
                *room = previous.clone();
            }
        }
        None => candidate.rooms.retain(|room| room.room_id != room_id),
    }
}

// ---------------------------------------------------------------------------
// Event classification
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EventKind {
    Started,
    Ended,
    FileOpened,
    FileClosed,
    Ignored,
}

fn kind_of(raw: &str) -> EventKind {
    match raw {
        "SessionStarted" | "recording.started" => EventKind::Started,
        // `recording.stopped` (v2: `SessionEnded`) is the recorder's only
        // authoritative end-of-recording signal. `StreamEnded`/`stream.ended`
        // merely reports the room going offline; it can be sent while no
        // recording exists and may precede the final `FileClosed`, so it is
        // intentionally ignored here.
        "SessionEnded" | "recording.stopped" => EventKind::Ended,
        "FileOpening" | "recording.output.opened" => EventKind::FileOpened,
        "FileClosed" | "recording.output.closed" => EventKind::FileClosed,
        _ => EventKind::Ignored,
    }
}

fn classify(event: &WebhookEvent) -> EventKind {
    match kind_of(event.event_type.as_str()) {
        EventKind::Ignored => kind_of(event.raw_type.as_str()),
        other => other,
    }
}

fn event_label(event: &WebhookEvent) -> String {
    if event.id.trim().is_empty() {
        event.event_type.clone()
    } else {
        format!("{} 事件 {}", event.event_type, event.id)
    }
}

fn apply_event(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    now: DateTime<Utc>,
    records_dir: Option<&Path>,
) -> Result<BililiveEventOutcome, String> {
    let kind = classify(event);
    if kind == EventKind::Ignored {
        return Ok(BililiveEventOutcome::ignored_empty());
    }
    let room_id = event
        .room_id
        .filter(|room_id| *room_id != 0)
        .ok_or_else(|| format!("{} 缺少合法的直播间号", event_label(event)))?;
    // Event time is the recorder's observation time; `now` is the fallback
    // (and the only clock for events that do not carry one).
    let at = event.occurred_at.unwrap_or(now);
    ensure_room(store, event, room_id, at);
    match kind {
        EventKind::Started => handle_session_started(store, event, room_id, at),
        EventKind::Ended => handle_session_ended(store, event, room_id, at),
        EventKind::FileOpened => handle_file_opening(store, event, room_id, at, records_dir),
        EventKind::FileClosed => handle_file_closed(store, event, room_id, at, records_dir),
        EventKind::Ignored => Ok(BililiveEventOutcome::ignored_empty()),
    }
}

// ---------------------------------------------------------------------------
// Room registry
// ---------------------------------------------------------------------------

/// Register a room referenced by an event. Existing rooms keep their
/// configuration; only metadata reported by the event refreshes `name`/`title`.
fn ensure_room(store: &mut RecordingStore, event: &WebhookEvent, room_id: u32, at: DateTime<Utc>) {
    let name = event.room_name.trim();
    let title = event.title.trim();
    if let Some(room) = store.rooms.iter_mut().find(|room| room.room_id == room_id) {
        let mut changed = false;
        if !name.is_empty() && room.name != name {
            room.name = name.to_string();
            changed = true;
        }
        if !title.is_empty() && room.title != title {
            room.title = title.to_string();
            changed = true;
        }
        if changed {
            room.updated_at = at;
        }
        return;
    }
    let mut room = Room::new(room_id, false, at);
    room.name = if name.is_empty() {
        format!("直播间 {room_id}")
    } else {
        name.to_string()
    };
    room.title = title.to_string();
    store.rooms.push(room);
}

// ---------------------------------------------------------------------------
// Session helpers
// ---------------------------------------------------------------------------

fn recorder_session_id(event: &WebhookEvent) -> Option<&str> {
    event
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|session_id| !session_id.is_empty())
}

fn explicit_session_key(room_id: u32, recorder_session_id: &str) -> String {
    format!("bililive:room:{room_id}:session:{recorder_session_id}")
}

/// Synthetic ids never contain the `:session:` namespace marker, so binding a
/// synthetic session to an explicit recorder id can never collide with one
/// created from an id.
fn is_synthetic_session_key(room_id: u32, key: &str) -> bool {
    key.starts_with(&format!("bililive:room:{room_id}:day:"))
}

fn fallback_session_key(
    store: &RecordingStore,
    room_id: u32,
    at: DateTime<Utc>,
) -> String {
    let base = format!("bililive:room:{room_id}:day:{}", at.format("%Y%m%d"));
    let taken = |key: &str| store.sessions.iter().any(|session| session.id == key);
    if !taken(&base) {
        return base;
    }
    let mut suffix = 2u32;
    loop {
        let candidate = format!("{base}:{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
        suffix = suffix.saturating_add(1);
    }
}

fn find_session(store: &RecordingStore, key: &str) -> Option<usize> {
    store.sessions.iter().position(|session| session.id == key)
}

/// At most one non-ended session per room is an invariant. If an invalid input
/// store contains several, the most recently added one is chosen.
fn active_session(store: &RecordingStore, room_id: u32) -> Option<usize> {
    store
        .sessions
        .iter()
        .enumerate()
        .rev()
        .find(|(_, session)| {
            session.room_id == room_id && session.state != LiveSessionState::Ended
        })
        .map(|(index, _)| index)
}

fn latest_attempt_id(store: &RecordingStore, session_id: &str) -> Option<String> {
    store
        .attempts
        .iter()
        .rev()
        .find(|attempt| attempt.session_id == session_id)
        .map(|attempt| attempt.id.clone())
}

fn update_session_metadata(session: &mut LiveSession, event: &WebhookEvent, at: DateTime<Utc>) {
    let name = event.room_name.trim();
    let title = event.title.trim();
    let mut changed = false;
    if !name.is_empty() && session.room_name != name {
        session.room_name = name.to_string();
        changed = true;
    }
    if !title.is_empty() && session.title != title {
        session.title = title.to_string();
        changed = true;
    }
    if changed {
        session.updated_at = at;
    }
}

fn resume_if_ending(
    store: &mut RecordingStore,
    session_idx: usize,
    at: DateTime<Utc>,
) -> Result<(), String> {
    let session = &mut store.sessions[session_idx];
    if session.state == LiveSessionState::Ending {
        session
            .resume(at)
            .map_err(|err| format!("录制会话 {} 无法恢复为直播中：{err}", session.id))?;
    }
    Ok(())
}

/// Point a session at a real recorder id. Every reference to the old id is
/// rewritten in the same transaction; entity ids of attempts/media/captures do
/// not change, so ownership and history stay intact.
fn rebind_session(store: &mut RecordingStore, session_idx: usize, new_key: &str) {
    let old_key = store.sessions[session_idx].id.clone();
    store.sessions[session_idx].id = new_key.to_string();
    for attempt in &mut store.attempts {
        if attempt.session_id == old_key {
            attempt.session_id = new_key.to_string();
        }
    }
    for media in &mut store.media_files {
        if media.session_id == old_key {
            media.session_id = new_key.to_string();
        }
    }
    for capture in &mut store.danmaku_captures {
        if capture.session_id == old_key {
            capture.session_id = new_key.to_string();
        }
    }
}

fn create_session(
    store: &mut RecordingStore,
    key: String,
    room_id: u32,
    event: &WebhookEvent,
    at: DateTime<Utc>,
) -> Result<usize, String> {
    if store.sessions.iter().any(|session| session.id == key) {
        return Err(format!("录制会话 id 冲突：{key}"));
    }
    let room = store.rooms.iter().find(|room| room.room_id == room_id);
    let event_name = event.room_name.trim();
    let room_name = if !event_name.is_empty() {
        event_name.to_string()
    } else {
        room.map(|room| room.name.trim().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("直播间 {room_id}"))
    };
    let event_title = event.title.trim();
    let title = if !event_title.is_empty() {
        event_title.to_string()
    } else {
        room.map(|room| room.title.clone()).unwrap_or_default()
    };

    let mut session = LiveSession::start(key, room_id, at);
    session.room_name = room_name;
    session.title = title;
    store.sessions.push(session);
    let session_idx = store.sessions.len() - 1;
    ensure_running_attempt(store, session_idx, at)?;
    Ok(session_idx)
}

/// Find or create the running attempt for an open session.
///
/// * An attempt in `Preparing`/`Running`/`Stopping` is reused (and moved to
///   `Running` if it was still preparing).
/// * An attempt left in `Finalizing` is settled first so a session never ends
///   up with two competing active attempts.
/// * Otherwise a fresh `Auto` (first) or `Retry` attempt is created, linked to
///   the previous attempt.
///
/// A session in `Ending` is allowed to gain/reuse attempts: `SessionEnded`
/// only waits for its open files, and a late `FileOpening` may still arrive.
/// The caller decides whether `Ending` should become `Live` again
/// (`SessionStarted` does; file events keep the session ending).
fn ensure_running_attempt(
    store: &mut RecordingStore,
    session_idx: usize,
    at: DateTime<Utc>,
) -> Result<usize, String> {
    let session_id = store.sessions[session_idx].id.clone();
    let room_id = store.sessions[session_idx].room_id;
    if store.sessions[session_idx].state == LiveSessionState::Ended {
        return Err(format!(
            "录制会话 {session_id} 已结束，不能再创建录制尝试"
        ));
    }

    // 1. Reuse an attempt that is still in progress.
    if let Some(idx) = store.attempts.iter().enumerate().rev().find_map(|(idx, attempt)| {
        (attempt.session_id == session_id
            && matches!(
                attempt.state,
                AttemptState::Preparing | AttemptState::Running | AttemptState::Stopping
            ))
        .then_some(idx)
    }) {
        let attempt_id = store.attempts[idx].id.clone();
        if store.attempts[idx].state == AttemptState::Preparing {
            store.attempts[idx]
                .mark_running(at)
                .map_err(|err| format!("录制尝试 {attempt_id} 无法进入运行状态：{err}"))?;
        }
        let session = &mut store.sessions[session_idx];
        if !session.attempts.iter().any(|id| id == &attempt_id) {
            session.attempts.push(attempt_id);
            session.updated_at = at;
        }
        return Ok(idx);
    }

    // 2. Settle a stale attempt that was left in Finalizing.
    if let Some(idx) = store
        .attempts
        .iter()
        .rposition(|attempt| attempt.session_id == session_id && attempt.state == AttemptState::Finalizing)
    {
        let attempt_id = store.attempts[idx].id.clone();
        let closed = closed_media_count(store, &attempt_id);
        let attempt = &mut store.attempts[idx];
        if closed > 0 {
            attempt
                .complete(closed, at)
                .map_err(|err| format!("录制尝试 {attempt_id} 无法完成：{err}"))?;
        } else {
            attempt
                .fail(
                    AttemptEndCause::NoMedia,
                    AttemptError::new(STALE_FINALIZING_MESSAGE, false),
                    at,
                )
                .map_err(|err| format!("录制尝试 {attempt_id} 无法结束：{err}"))?;
        }
    }

    // 3. Create a new attempt for this session.
    let previous_id = latest_attempt_id(store, &session_id);
    let trigger = if previous_id.is_some() {
        AttemptTrigger::Retry
    } else {
        AttemptTrigger::Auto
    };
    let max_seq = store
        .attempts
        .iter()
        .filter(|attempt| attempt.session_id == session_id)
        .map(|attempt| attempt.seq)
        .max()
        .unwrap_or(0);
    let mut seq = max_seq
        .checked_add(1)
        .ok_or_else(|| format!("录制会话 {session_id} 的尝试序号已耗尽"))?;
    let attempt_id = loop {
        let candidate = format!("{session_id}:attempt:{seq}");
        let taken = store.attempts.iter().any(|attempt| attempt.id == candidate)
            || store.sessions[session_idx]
                .attempts
                .iter()
                .any(|id| id == &candidate);
        if !taken {
            break candidate;
        }
        seq = seq
            .checked_add(1)
            .ok_or_else(|| format!("录制会话 {session_id} 的尝试序号已耗尽"))?;
    };
    let mut attempt = RecordingAttempt::new(
        attempt_id.clone(),
        session_id.clone(),
        room_id,
        seq,
        trigger,
        EngineKind::Bililive,
        at,
    );
    attempt.retry_of = previous_id;
    attempt
        .mark_running(at)
        .map_err(|err| format!("新建录制尝试 {attempt_id} 无法进入运行状态：{err}"))?;
    store.attempts.push(attempt);
    let session = &mut store.sessions[session_idx];
    session.attempts.push(attempt_id);
    session.updated_at = at;
    Ok(store.attempts.len() - 1)
}

fn closed_media_count(store: &RecordingStore, attempt_id: &str) -> usize {
    store
        .media_files
        .iter()
        .filter(|media| {
            media.state == MediaFileState::Closed
                && matches!(&media.owner, MediaFileOwner::Attempt(owner) if owner == attempt_id)
        })
        .count()
}

fn reuse_session_for_start(
    store: &mut RecordingStore,
    session_idx: usize,
    event: &WebhookEvent,
    at: DateTime<Utc>,
) -> Result<BililiveEventOutcome, String> {
    // A start is a genuine resume signal; file events deliberately do not
    // revive a session that is waiting for its open files to close.
    resume_if_ending(store, session_idx, at)?;
    update_session_metadata(&mut store.sessions[session_idx], event, at);
    let attempt_idx = ensure_running_attempt(store, session_idx, at)?;
    Ok(BililiveEventOutcome::applied(
        Some(store.sessions[session_idx].id.clone()),
        Some(store.attempts[attempt_idx].id.clone()),
        None,
    ))
}

fn handle_session_started(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    room_id: u32,
    at: DateTime<Utc>,
) -> Result<BililiveEventOutcome, String> {
    let explicit_key = recorder_session_id(event).map(|id| explicit_session_key(room_id, id));

    // An explicit recorder session id that already exists is either the same
    // live session (resume/reuse it) or terminal history (never reopen it).
    if let Some(key) = explicit_key.as_deref() {
        if let Some(idx) = find_session(store, key) {
            if store.sessions[idx].state == LiveSessionState::Ended {
                return Ok(BililiveEventOutcome::duplicate(
                    Some(key.to_string()),
                    latest_attempt_id(store, key),
                    None,
                ));
            }
            return reuse_session_for_start(store, idx, event, at);
        }
    }

    match (active_session(store, room_id), explicit_key) {
        // A new explicit session starts while another session is still open.
        (Some(idx), Some(key)) => {
            let active_key = store.sessions[idx].id.clone();
            if is_synthetic_session_key(room_id, &active_key) {
                // The open session was inferred from events without an id and
                // is now bound to the recorder's real session id.
                rebind_session(store, idx, &key);
                reuse_session_for_start(store, idx, event, at)
            } else {
                // A genuinely different, already identified session starts:
                // close the stale one as replaced before opening the new one.
                finalize_session(store, idx, SessionEndMode::Replaced, at)?;
                let new_idx = create_session(store, key, room_id, event, at)?;
                reuse_session_for_start(store, new_idx, event, at)
            }
        }
        // No recorder id: this is a repeated/continued start for the open
        // session, which is what the recorder's own session covers.
        (Some(idx), None) => reuse_session_for_start(store, idx, event, at),
        // Nothing open: start a fresh session, using the explicit id when we
        // have one and a deterministic same-day fallback otherwise.
        (None, key) => {
            let key = key.unwrap_or_else(|| fallback_session_key(store, room_id, at));
            let idx = create_session(store, key, room_id, event, at)?;
            reuse_session_for_start(store, idx, event, at)
        }
    }
}

// ---------------------------------------------------------------------------
// Ending
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionEndMode {
    /// Recorder reported the session/stream ending.
    Normal,
    /// A different explicit session started while this one was still open.
    Replaced,
}

fn finalize_attempt_normal(
    store: &mut RecordingStore,
    attempt_idx: usize,
    at: DateTime<Utc>,
) -> Result<(), String> {
    finalize_attempt_with(
        store,
        attempt_idx,
        at,
        AttemptEndCause::StreamEnded,
        AttemptEndCause::NoMedia,
        &AttemptError::new(NO_MEDIA_MESSAGE, false),
    )
}

/// Finish one non-terminal attempt with the supplied causes. A completed
/// attempt must own at least one `Closed` media file; otherwise it fails with
/// `failure_cause`/`failure_error`.
fn finalize_attempt_with(
    store: &mut RecordingStore,
    attempt_idx: usize,
    at: DateTime<Utc>,
    completion_cause: AttemptEndCause,
    failure_cause: AttemptEndCause,
    failure_error: &AttemptError,
) -> Result<(), String> {
    let attempt_id = store.attempts[attempt_idx].id.clone();
    let closed = closed_media_count(store, &attempt_id);
    let state = store.attempts[attempt_idx].state;
    if state.is_terminal() {
        return Ok(());
    }
    let attempt = &mut store.attempts[attempt_idx];
    match state {
        AttemptState::Preparing => {
            if closed > 0 {
                attempt
                    .mark_running(at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法进入运行状态：{err}"))?;
                attempt
                    .begin_finalizing(completion_cause, at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法进入校验阶段：{err}"))?;
                attempt
                    .complete(closed, at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法完成：{err}"))?;
            } else {
                attempt
                    .fail(failure_cause, failure_error.clone(), at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法结束：{err}"))?;
            }
        }
        AttemptState::Running | AttemptState::Stopping => {
            if closed > 0 {
                attempt
                    .begin_finalizing(completion_cause, at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法进入校验阶段：{err}"))?;
                attempt
                    .complete(closed, at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法完成：{err}"))?;
            } else {
                attempt
                    .begin_finalizing(failure_cause, at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法进入校验阶段：{err}"))?;
                attempt
                    .fail(failure_cause, failure_error.clone(), at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法结束：{err}"))?;
            }
        }
        AttemptState::Finalizing => {
            if closed > 0 {
                attempt
                    .complete(closed, at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法完成：{err}"))?;
            } else {
                attempt
                    .fail(failure_cause, failure_error.clone(), at)
                    .map_err(|err| format!("录制尝试 {attempt_id} 无法结束：{err}"))?;
            }
        }
        AttemptState::Completed | AttemptState::Failed | AttemptState::Cancelled => {}
    }
    Ok(())
}

fn finalize_attempt_replaced(
    store: &mut RecordingStore,
    attempt_idx: usize,
    at: DateTime<Utc>,
) -> Result<(), String> {
    let attempt_id = store.attempts[attempt_idx].id.clone();
    let closed = closed_media_count(store, &attempt_id);
    if closed == 0 {
        store.attempts[attempt_idx]
            .interrupt(REPLACED_MESSAGE, at)
            .map_err(|err| format!("录制尝试 {attempt_id} 无法中断：{err}"))?;
        return Ok(());
    }
    let attempt = &mut store.attempts[attempt_idx];
    if attempt.state == AttemptState::Preparing {
        attempt
            .mark_running(at)
            .map_err(|err| format!("录制尝试 {attempt_id} 无法进入运行状态：{err}"))?;
    }
    if matches!(
        attempt.state,
        AttemptState::Running | AttemptState::Stopping | AttemptState::Preparing
    ) {
        attempt
            .begin_finalizing(AttemptEndCause::Interrupted, at)
            .map_err(|err| format!("录制尝试 {attempt_id} 无法进入校验阶段：{err}"))?;
    }
    if attempt.state == AttemptState::Finalizing {
        attempt
            .complete(closed, at)
            .map_err(|err| format!("录制尝试 {attempt_id} 无法完成：{err}"))?;
    }
    Ok(())
}

/// Finalize every non-terminal attempt owned by the session, then end the
/// session. Returns the id of the last attempt that was finalized.
fn finalize_session(
    store: &mut RecordingStore,
    session_idx: usize,
    mode: SessionEndMode,
    at: DateTime<Utc>,
) -> Result<Option<String>, String> {
    let session_id = store.sessions[session_idx].id.clone();
    let attempts: Vec<usize> = store
        .attempts
        .iter()
        .enumerate()
        .filter(|(_, attempt)| attempt.session_id == session_id && !attempt.state.is_terminal())
        .map(|(index, _)| index)
        .collect();
    let mut last = None;
    for attempt_idx in attempts {
        match mode {
            SessionEndMode::Normal => finalize_attempt_normal(store, attempt_idx, at)?,
            SessionEndMode::Replaced => finalize_attempt_replaced(store, attempt_idx, at)?,
        }
        last = Some(store.attempts[attempt_idx].id.clone());
    }

    let session = &mut store.sessions[session_idx];
    let reason = match mode {
        SessionEndMode::Normal => LiveEndReason::Offline,
        SessionEndMode::Replaced => LiveEndReason::Replaced,
    };
    session
        .end(reason, at)
        .map_err(|err| format!("录制会话 {} 无法结束：{err}", session.id))?;

    if store
        .attempts
        .iter()
        .any(|attempt| attempt.session_id == session_id && !attempt.state.is_terminal())
    {
        return Err(format!(
            "录制会话 {session_id} 结束后仍有未结束的录制尝试"
        ));
    }
    Ok(last)
}

fn session_has_open_media(store: &RecordingStore, session_id: &str) -> bool {
    store
        .media_files
        .iter()
        .any(|media| media.session_id == session_id && !media.state.is_terminal())
}

/// Fail every still-open media file of a session. Used only by forced
/// finalization (grace expiry / engine stop): the domain cannot close a file
/// without an observed size.
fn fail_open_media(
    store: &mut RecordingStore,
    session_id: &str,
    at: DateTime<Utc>,
    message: &str,
) -> Result<usize, String> {
    let mut failed = 0;
    for media in &mut store.media_files {
        if media.session_id != session_id || media.state.is_terminal() {
            continue;
        }
        let media_id = media.id.clone();
        media
            .fail(at, message)
            .map_err(|err| format!("媒体文件 {media_id} 无法标记失败：{err}"))?;
        failed += 1;
    }
    Ok(failed)
}

/// A late `FileClosed` exhausted the open media of an `Ending` session:
/// finish its attempts and end it. Live sessions are left alone, and an
/// `Ending` session with any non-terminal media keeps waiting.
fn try_finish_ending_session(
    store: &mut RecordingStore,
    session_idx: usize,
    at: DateTime<Utc>,
) -> Result<Option<String>, String> {
    if store.sessions[session_idx].state != LiveSessionState::Ending {
        return Ok(None);
    }
    let session_id = store.sessions[session_idx].id.clone();
    if session_has_open_media(store, &session_id) {
        return Ok(None);
    }
    finalize_session(store, session_idx, SessionEndMode::Normal, at)
}

/// Attempt causes used by [`finish_open_sessions_now`] for each session end
/// reason: (completion cause, failure cause, failure error).
fn attempt_finalization_for(
    reason: LiveEndReason,
) -> (AttemptEndCause, AttemptEndCause, AttemptError) {
    match reason {
        LiveEndReason::Offline => (
            AttemptEndCause::StreamEnded,
            AttemptEndCause::NoMedia,
            AttemptError::new(NO_MEDIA_MESSAGE, false),
        ),
        LiveEndReason::UserStopped => (
            AttemptEndCause::UserStopped,
            AttemptEndCause::UserStopped,
            AttemptError::new("用户停止录制时没有产生可用的媒体文件", false),
        ),
        LiveEndReason::Interrupted => (
            AttemptEndCause::Interrupted,
            AttemptEndCause::Interrupted,
            AttemptError::interrupted("录制被中断时没有产生可用的媒体文件"),
        ),
        LiveEndReason::Replaced => (
            AttemptEndCause::Interrupted,
            AttemptEndCause::Interrupted,
            AttemptError::interrupted(REPLACED_MESSAGE),
        ),
        LiveEndReason::LegacyImport => (
            AttemptEndCause::Interrupted,
            AttemptEndCause::Interrupted,
            AttemptError::interrupted("录制在历史导入被结束时被中断"),
        ),
    }
}

/// Forced finalization of one open session: fail open media, settle every
/// non-terminal attempt, and end the session with `reason`.
fn finish_session_now(
    store: &mut RecordingStore,
    session_idx: usize,
    at: DateTime<Utc>,
    reason: LiveEndReason,
    open_media_message: &str,
) -> Result<(), String> {
    let session_id = store.sessions[session_idx].id.clone();
    fail_open_media(store, &session_id, at, open_media_message)?;
    let (completion_cause, failure_cause, failure_error) = attempt_finalization_for(reason);
    let attempts: Vec<usize> = store
        .attempts
        .iter()
        .enumerate()
        .filter(|(_, attempt)| attempt.session_id == session_id && !attempt.state.is_terminal())
        .map(|(index, _)| index)
        .collect();
    for attempt_idx in attempts {
        finalize_attempt_with(
            store,
            attempt_idx,
            at,
            completion_cause,
            failure_cause,
            &failure_error,
        )?;
    }
    let session = &mut store.sessions[session_idx];
    session
        .end(reason, at)
        .map_err(|err| format!("录制会话 {} 无法结束：{err}", session.id))?;
    if store
        .attempts
        .iter()
        .any(|attempt| attempt.session_id == session_id && !attempt.state.is_terminal())
    {
        return Err(format!(
            "录制会话 {session_id} 结束后仍有未结束的录制尝试"
        ));
    }
    Ok(())
}

fn handle_session_ended(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    room_id: u32,
    at: DateTime<Utc>,
) -> Result<BililiveEventOutcome, String> {
    let explicit_key = recorder_session_id(event).map(|id| explicit_session_key(room_id, id));
    let mut target = None;

    match explicit_key.as_deref() {
        Some(key) => {
            if let Some(idx) = find_session(store, key) {
                if store.sessions[idx].state == LiveSessionState::Ended {
                    // Duplicate end for finished history. A newer, still-open
                    // session for the same room is deliberately left alone.
                    return Ok(BililiveEventOutcome::duplicate(
                        Some(key.to_string()),
                        latest_attempt_id(store, key),
                        None,
                    ));
                }
                target = Some(idx);
            } else if let Some(idx) = active_session(store, room_id) {
                let active_key = store.sessions[idx].id.clone();
                if is_synthetic_session_key(room_id, &active_key) {
                    // The open session was inferred from events without an id;
                    // bind it to this explicit id (the same policy as
                    // `SessionStarted`/file events) and end it.
                    rebind_session(store, idx, key);
                    target = Some(idx);
                }
                // Otherwise this id names unknown history while a different,
                // identified session is open. Never end that other session.
            }
        }
        // No recorder id: the room's active session is the only candidate.
        None => target = active_session(store, room_id),
    }

    let Some(session_idx) = target else {
        if explicit_key.is_some() {
            // Unknown explicit id: there is no history for it to end, and a
            // different active session must not be touched.
            return Ok(BililiveEventOutcome::ignored(None, None, None));
        }
        // No id and no active session: a repeated end for finished room
        // history is a duplicate; a room with no history is outside the
        // adapter's contract.
        let has_history = store.sessions.iter().any(|session| session.room_id == room_id);
        return Ok(BililiveEventOutcome::new(
            if has_history {
                BililiveEventDisposition::Duplicate
            } else {
                BililiveEventDisposition::Ignored
            },
            None,
            None,
            None,
        ));
    };

    let session_id = store.sessions[session_idx].id.clone();
    let attempt_id = if session_has_open_media(store, &session_id) {
        // The recorder may deliver `SessionEnded` before the final
        // `FileClosed` (or while another file of the same session is still
        // arriving). Wait until every media file is terminal; the next
        // FileClosed, `expire_ending_sessions` or `finish_open_sessions_now`
        // finishes the attempt/session.
        let session = &mut store.sessions[session_idx];
        if session.state == LiveSessionState::Live {
            session
                .mark_ending(at)
                .map_err(|err| format!("录制会话 {} 无法进入结束等待状态：{err}", session.id))?;
        }
        latest_attempt_id(store, &session_id)
    } else {
        // Zero media, or all media already terminal: finalize immediately.
        let finalized = finalize_session(store, session_idx, SessionEndMode::Normal, at)?;
        finalized.or_else(|| latest_attempt_id(store, &session_id))
    };
    Ok(BililiveEventOutcome::applied(
        Some(session_id),
        attempt_id,
        None,
    ))
}

// ---------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------

/// Normalize a recorder-reported file path into a portable path relative to
/// the recording root.
///
/// Both `/` and `\` are accepted as separators; `.` components and duplicate
/// separators are dropped, and the result always uses `/`. Rejected inputs
/// include empty paths, root/UNC/drive-prefixed paths, `..` components, NUL or
/// other control characters, `:` inside a component (drive prefixes and
/// alternate data streams), and components that Win32 would reinterpret
/// (trailing dot/space, reserved device names such as `CON` or `NUL`). The
/// check is purely lexical and never touches the filesystem.
pub fn normalize_relative_path(raw: &str) -> Result<String, String> {
    let value = raw.trim();
    if value.is_empty() {
        return Err("路径为空".to_string());
    }
    if value.starts_with('/') || value.starts_with('\\') {
        return Err(format!("路径必须是录制根目录下的相对路径：{raw}"));
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return Err(format!("路径不允许带盘符：{raw}"));
    }

    let mut parts = Vec::new();
    for part in value.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(format!("路径不允许包含 .. 片段：{raw}"));
        }
        if part.chars().any(|ch| ch == ':' || ch == '\0' || ch.is_control()) {
            return Err(format!("路径包含不允许的字符：{raw}"));
        }
        validate_portable_component(part).map_err(|reason| format!("{reason}：{raw}"))?;
        parts.push(part);
    }
    if parts.is_empty() {
        return Err(format!("路径为空：{raw}"));
    }
    Ok(parts.join("/"))
}

fn validate_portable_component(component: &str) -> Result<(), &'static str> {
    if component.ends_with('.') || component.ends_with(' ') {
        return Err("路径片段不能以点或空格结尾");
    }
    let trimmed = component.trim_start().trim_end_matches([' ', '.']);
    let stem = trimmed.split('.').next().unwrap_or(trimmed);
    if is_reserved_device_name(stem) {
        return Err("路径片段是 Windows 保留设备名");
    }
    Ok(())
}

fn is_reserved_device_name(stem: &str) -> bool {
    let upper = stem
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    let bytes = upper.as_bytes();
    bytes.len() == 4
        && bytes[3].is_ascii_digit()
        && bytes[3] != b'0'
        && (upper.starts_with("COM") || upper.starts_with("LPT"))
}

fn build_media_path(records_dir: Option<&Path>, relative: &str) -> String {
    let Some(root) = records_dir else {
        return relative.to_string();
    };
    let mut path = PathBuf::from(root);
    for component in relative.split('/') {
        path.push(component);
    }
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Media helpers
// ---------------------------------------------------------------------------

fn media_matches_relative(media: &MediaFile, normalized: &str) -> bool {
    let stored = if media.relative_path.trim().is_empty() {
        media.path.as_str()
    } else {
        media.relative_path.as_str()
    };
    normalize_relative_path(stored)
        .map(|path| path == normalized)
        .unwrap_or(false)
}

fn find_media_in_session(
    store: &RecordingStore,
    session_id: &str,
    normalized: &str,
) -> Option<usize> {
    store.media_files.iter().position(|media| {
        media.session_id == session_id && media_matches_relative(media, normalized)
    })
}

/// Look for a media row with this path anywhere in the room's history. Only
/// used when the room has no active session: it makes redelivered
/// `FileOpening`/`FileClosed` events idempotent after the session ended.
fn find_media_in_room_history(
    store: &RecordingStore,
    room_id: u32,
    normalized: &str,
) -> Option<(usize, usize)> {
    for (session_idx, session) in store.sessions.iter().enumerate().rev() {
        if session.room_id != room_id {
            continue;
        }
        if let Some(media_idx) = find_media_in_session(store, &session.id, normalized) {
            return Some((media_idx, session_idx));
        }
    }
    None
}

enum FileTarget {
    Existing(usize),
    New(String),
    /// An explicit id names unknown history while a different, already
    /// identified session is active. Attaching to it (or creating a second
    /// active session) would corrupt that live session, so the event is
    /// ignored.
    Unrelated,
}

/// Pick the session a file event belongs to:
/// 1. the session named by an explicit recorder id, if it exists (active or
///    ended history);
/// 2. for an unknown explicit id, an active synthetic (id-less) session,
///    which is bound to that id; if a different identified session is active
///    the event is unrelated and ignored; with no active session the event
///    starts its own history for the explicit id;
/// 3. without an explicit id, the room's active session (continued files), or
///    an existing media row with the same path in room history (late or
///    redelivered events after the session ended);
/// 4. otherwise a newly synthesized session with a deterministic fallback id.
fn select_file_target(
    store: &mut RecordingStore,
    room_id: u32,
    explicit_key: Option<String>,
    normalized: &str,
    at: DateTime<Utc>,
) -> FileTarget {
    if let Some(key) = explicit_key.as_deref() {
        if let Some(idx) = find_session(store, key) {
            return FileTarget::Existing(idx);
        }
        if let Some(idx) = active_session(store, room_id) {
            let active_key = store.sessions[idx].id.clone();
            if is_synthetic_session_key(room_id, &active_key) {
                rebind_session(store, idx, key);
                return FileTarget::Existing(idx);
            }
            // A different, already identified session is active. Never
            // attach this id's files to it, and never open a second active
            // session behind its back.
            return FileTarget::Unrelated;
        }
        // No open session: the explicit id may create/bind its own history.
        return FileTarget::New(key.to_string());
    }
    if let Some(idx) = active_session(store, room_id) {
        return FileTarget::Existing(idx);
    }
    if let Some((_, session_idx)) = find_media_in_room_history(store, room_id, normalized) {
        return FileTarget::Existing(session_idx);
    }
    FileTarget::New(fallback_session_key(store, room_id, at))
}

fn create_media(
    store: &mut RecordingStore,
    session_idx: usize,
    attempt_idx: usize,
    relative: &str,
    at: DateTime<Utc>,
    records_dir: Option<&Path>,
) -> Result<String, String> {
    let session_id = store.sessions[session_idx].id.clone();
    let attempt_id = store.attempts[attempt_idx].id.clone();
    if store.attempts[attempt_idx].session_id != session_id {
        return Err(format!(
            "录制尝试 {attempt_id} 不属于录制会话 {session_id}"
        ));
    }
    let mut number = u32::try_from(store.attempts[attempt_idx].media_files.len())
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    let media_id = loop {
        let candidate = format!("{attempt_id}:media:{number}");
        let taken = store.media_files.iter().any(|media| media.id == candidate)
            || store.attempts[attempt_idx]
                .media_files
                .iter()
                .any(|id| id == &candidate);
        if !taken {
            break candidate;
        }
        number = number
            .checked_add(1)
            .ok_or_else(|| format!("录制尝试 {attempt_id} 的媒体序号已耗尽"))?;
    };
    let path = build_media_path(records_dir, relative);
    let media = MediaFile::new(
        media_id.clone(),
        session_id,
        MediaFileOwner::attempt(attempt_id.clone()),
        MediaFileKind::Video,
        path,
        relative.to_string(),
        at,
    );
    store.media_files.push(media);
    store.attempts[attempt_idx].media_files.push(media_id.clone());
    let session = &mut store.sessions[session_idx];
    session.media_files.push(media_id.clone());
    session.updated_at = at;
    Ok(media_id)
}

fn require_video_media(store: &RecordingStore, media_idx: usize, relative: &str) -> Result<(), String> {
    let media = &store.media_files[media_idx];
    if media.kind != MediaFileKind::Video || !matches!(&media.owner, MediaFileOwner::Attempt(_)) {
        return Err(format!(
            "录制会话 {} 中的路径 {relative} 已被非视频媒体占用",
            media.session_id
        ));
    }
    Ok(())
}

/// Move an existing, non-terminal media row to its final state based on the
/// observed close. A non-zero size closes it; zero or missing size fails it so
/// the non-empty rule of [`MediaFile::close`] is never bypassed.
fn apply_file_closed(
    store: &mut RecordingStore,
    media_idx: usize,
    event: &WebhookEvent,
    at: DateTime<Utc>,
) -> Result<(), String> {
    let media_id = store.media_files[media_idx].id.clone();
    let media = &mut store.media_files[media_idx];
    if media.state.is_terminal() {
        return Ok(());
    }
    if matches!(
        media.state,
        MediaFileState::Opening | MediaFileState::Writing
    ) {
        media
            .begin_finalizing()
            .map_err(|err| format!("媒体文件 {media_id} 无法进入校验阶段：{err}"))?;
    }
    if media.state != MediaFileState::Finalizing {
        return Err(format!(
            "媒体文件 {media_id} 处于意外状态 {}，无法关闭",
            media.state.as_str()
        ));
    }
    let duration = event
        .duration_seconds
        .filter(|value| value.is_finite() && *value >= 0.0);
    match event.file_size {
        Some(size) if size > 0 => {
            media
                .close(at, size, duration)
                .map_err(|err| format!("媒体文件 {media_id} 无法关闭：{err}"))?;
        }
        size => {
            let message = if size == Some(0) {
                "媒体文件为空（0 字节）"
            } else {
                "文件关闭事件未报告媒体文件大小"
            };
            media.size_bytes = size.unwrap_or(0);
            if duration.is_some() {
                media.duration_seconds = duration;
            }
            media
                .fail(at, message)
                .map_err(|err| format!("媒体文件 {media_id} 无法标记失败：{err}"))?;
        }
    }
    Ok(())
}

fn handle_file_opening(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    room_id: u32,
    at: DateTime<Utc>,
    records_dir: Option<&Path>,
) -> Result<BililiveEventOutcome, String> {
    let raw = event.relative_path.as_deref().ok_or_else(|| {
        format!(
            "{} 缺少相对路径 RelativePath",
            event_label(event)
        )
    })?;
    let relative = normalize_relative_path(raw)
        .map_err(|err| format!("{} 的路径无效：{err}", event_label(event)))?;

    let explicit_key = recorder_session_id(event).map(|id| explicit_session_key(room_id, id));
    let target = select_file_target(store, room_id, explicit_key, &relative, at);
    let session_idx = match target {
        FileTarget::Existing(idx) => idx,
        FileTarget::New(key) => create_session(store, key, room_id, event, at)?,
        FileTarget::Unrelated => {
            return Ok(BililiveEventOutcome::ignored(None, None, None));
        }
    };
    let session_id = store.sessions[session_idx].id.clone();

    // A normalized path is unique per session: never add a second media row.
    if let Some(media_idx) = find_media_in_session(store, &session_id, &relative) {
        require_video_media(store, media_idx, &relative)?;
        let media = &store.media_files[media_idx];
        let attempt_id = match &media.owner {
            MediaFileOwner::Attempt(id) => Some(id.clone()),
            MediaFileOwner::DanmakuCapture(_) => None,
        };
        return Ok(BililiveEventOutcome::duplicate(
            Some(session_id),
            attempt_id,
            Some(media.id.clone()),
        ));
    }

    // Ended history never gains new media.
    if store.sessions[session_idx].state == LiveSessionState::Ended {
        return Ok(BililiveEventOutcome::ignored(
            Some(session_id),
            None,
            None,
        ));
    }

    update_session_metadata(&mut store.sessions[session_idx], event, at);
    let attempt_idx = ensure_running_attempt(store, session_idx, at)?;
    let media_id = create_media(store, session_idx, attempt_idx, &relative, at, records_dir)?;
    Ok(BililiveEventOutcome::applied(
        Some(session_id),
        Some(store.attempts[attempt_idx].id.clone()),
        Some(media_id),
    ))
}

fn handle_file_closed(
    store: &mut RecordingStore,
    event: &WebhookEvent,
    room_id: u32,
    at: DateTime<Utc>,
    records_dir: Option<&Path>,
) -> Result<BililiveEventOutcome, String> {
    let raw = event.relative_path.as_deref().ok_or_else(|| {
        format!(
            "{} 缺少相对路径 RelativePath",
            event_label(event)
        )
    })?;
    let relative = normalize_relative_path(raw)
        .map_err(|err| format!("{} 的路径无效：{err}", event_label(event)))?;

    let explicit_key = recorder_session_id(event).map(|id| explicit_session_key(room_id, id));
    let target = select_file_target(store, room_id, explicit_key, &relative, at);
    let session_idx = match target {
        FileTarget::Existing(idx) => idx,
        FileTarget::New(key) => create_session(store, key, room_id, event, at)?,
        FileTarget::Unrelated => {
            return Ok(BililiveEventOutcome::ignored(None, None, None));
        }
    };
    let session_id = store.sessions[session_idx].id.clone();

    if let Some(media_idx) = find_media_in_session(store, &session_id, &relative) {
        require_video_media(store, media_idx, &relative)?;
        let media = &store.media_files[media_idx];
        let attempt_id = match &media.owner {
            MediaFileOwner::Attempt(id) => Some(id.clone()),
            MediaFileOwner::DanmakuCapture(_) => None,
        };
        let media_id = media.id.clone();
        if store.media_files[media_idx].state.is_terminal() {
            // Duplicate or late close of finalized media: first observation
            // wins, terminal history is never rewritten. A repeated close may
            // still be what allows an `Ending` session with no other open
            // media to finish.
            try_finish_ending_session(store, session_idx, at)?;
            return Ok(BililiveEventOutcome::duplicate(
                Some(session_id),
                attempt_id,
                Some(media_id),
            ));
        }
        if store.sessions[session_idx].state != LiveSessionState::Ended {
            update_session_metadata(&mut store.sessions[session_idx], event, at);
        }
        apply_file_closed(store, media_idx, event, at)?;
        try_finish_ending_session(store, session_idx, at)?;
        return Ok(BililiveEventOutcome::applied(
            Some(session_id),
            attempt_id,
            Some(media_id),
        ));
    }

    // No media row yet. An ended session is never given invented media, but
    // an open session can recover a missed FileOpening.
    if store.sessions[session_idx].state == LiveSessionState::Ended {
        return Ok(BililiveEventOutcome::ignored(
            Some(session_id),
            None,
            None,
        ));
    }
    update_session_metadata(&mut store.sessions[session_idx], event, at);
    let attempt_idx = ensure_running_attempt(store, session_idx, at)?;
    let media_id = create_media(store, session_idx, attempt_idx, &relative, at, records_dir)?;
    let media_idx = store
        .media_files
        .iter()
        .position(|media| media.id == media_id)
        .ok_or_else(|| format!("刚创建的媒体文件 {media_id} 丢失"))?;
    apply_file_closed(store, media_idx, event, at)?;
    try_finish_ending_session(store, session_idx, at)?;
    Ok(BililiveEventOutcome::applied(
        Some(session_id),
        Some(store.attempts[attempt_idx].id.clone()),
        Some(media_id),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    /// Minimal normalized event. `occurred_at` stays `None` in most tests so
    /// the caller-supplied `now` is the only clock.
    fn event(
        event_type: &str,
        session_id: Option<&str>,
        relative_path: Option<&str>,
    ) -> WebhookEvent {
        let raw_type = match event_type {
            "SessionStarted" => "recording.started",
            "SessionEnded" => "recording.stopped",
            "FileOpening" => "recording.output.opened",
            "FileClosed" => "recording.output.closed",
            other => other,
        };
        WebhookEvent {
            id: format!("evt-{event_type}"),
            event_type: event_type.to_string(),
            raw_type: raw_type.to_string(),
            occurred_at: None,
            received_at: at(0),
            room_id: Some(5440),
            room_name: "测试主播".into(),
            title: "夜聊".into(),
            session_id: session_id.map(str::to_string),
            relative_path: relative_path.map(str::to_string),
            records_root: None,
            absolute_path: None,
            file_size: None,
            duration_seconds: None,
            raw: Value::Null,
        }
    }

    /// Move an event to another room (for multi-room tests).
    fn in_room(mut event: WebhookEvent, room_id: u32) -> WebhookEvent {
        event.room_id = Some(room_id);
        event
    }

    /// Apply an event and assert the store still satisfies its invariants.
    fn send(
        store: &mut RecordingStore,
        event: &WebhookEvent,
        now: DateTime<Utc>,
    ) -> BililiveEventOutcome {
        let outcome = apply_live_event(store, event, now)
            .unwrap_or_else(|err| panic!("{} should apply: {err}", event.event_type));
        let violations = store.validate();
        assert!(
            violations.is_empty(),
            "store invalid after {}: {violations:?}",
            event.event_type
        );
        outcome
    }

    /// An event that must fail must also leave the store byte-for-byte equal.
    fn expect_error(
        store: &mut RecordingStore,
        event: &WebhookEvent,
        now: DateTime<Utc>,
    ) -> String {
        let before = store.clone();
        let error = apply_live_event(store, event, now)
            .expect_err("event was expected to be rejected");
        assert_eq!(*store, before, "a rejected event must not mutate the store");
        assert!(!error.is_empty());
        error
    }

    #[test]
    fn lifecycle_start_open_close_end_completes_attempt_without_duplicating_media() {
        let mut store = RecordingStore::default();
        let start = event("SessionStarted", Some("s1"), None);
        let started = send(&mut store, &start, at(0));
        assert_eq!(started.disposition, BililiveEventDisposition::Applied);
        let session_id = started.session_id.clone().unwrap();
        let attempt_id = started.attempt_id.clone().unwrap();
        assert_eq!(session_id, "bililive:room:5440:session:s1");
        assert_eq!(attempt_id, "bililive:room:5440:session:s1:attempt:1");

        // Missing room is upserted; the session and running attempt are linked.
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].room_id, 5440);
        assert_eq!(store.sessions.len(), 1);
        let session = &store.sessions[0];
        assert_eq!(session.id, session_id);
        assert_eq!(session.room_id, 5440);
        assert_eq!(session.room_name, "测试主播");
        assert_eq!(session.title, "夜聊");
        assert_eq!(session.state, LiveSessionState::Live);
        assert_eq!(session.started_at, at(0));
        assert_eq!(session.ended_at, None);
        assert_eq!(session.attempts, vec![attempt_id.clone()]);
        assert!(session.media_files.is_empty());
        assert_eq!(store.attempts.len(), 1);
        let attempt = &store.attempts[0];
        assert_eq!(attempt.id, attempt_id);
        assert_eq!(attempt.session_id, session_id);
        assert_eq!(attempt.room_id, 5440);
        assert_eq!(attempt.seq, 1);
        assert_eq!(attempt.engine, EngineKind::Bililive);
        assert_eq!(attempt.trigger, AttemptTrigger::Auto);
        assert_eq!(attempt.retry_of, None);
        assert_eq!(attempt.state, AttemptState::Running);
        assert_eq!(attempt.started_at, Some(at(0)));
        assert_eq!(attempt.media_files.len(), 0);

        // A repeated start while the attempt runs is a duplicate no-op.
        let before = store.clone();
        let again = send(&mut store, &start, at(1));
        assert_eq!(again.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);

        // FileOpening: one video media owned by the active attempt.
        let mut open = event("FileOpening", Some("s1"), Some("5440/part-1.flv"));
        open.occurred_at = None;
        let opened = send(&mut store, &open, at(2));
        assert_eq!(opened.disposition, BililiveEventDisposition::Applied);
        let media_id = opened.media_id.clone().unwrap();
        assert_eq!(store.media_files.len(), 1);
        let media = &store.media_files[0];
        assert_eq!(media.id, media_id);
        assert_eq!(media.session_id, session_id);
        assert_eq!(media.owner, MediaFileOwner::attempt(attempt_id.clone()));
        assert_eq!(media.kind, MediaFileKind::Video);
        assert_eq!(media.state, MediaFileState::Opening);
        assert_eq!(media.path, "5440/part-1.flv");
        assert_eq!(media.relative_path, "5440/part-1.flv");
        assert_eq!(media.opened_at, at(2));
        assert_eq!(store.attempts[0].media_files, vec![media_id.clone()]);
        assert_eq!(store.sessions[0].media_files, vec![media_id.clone()]);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);

        // The same normalized path (raw backslashes are an alias) never
        // creates a second media row.
        let before = store.clone();
        let again = send(&mut store, &open, at(3));
        assert_eq!(again.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
        let mut alias = open.clone();
        alias.relative_path = Some("5440\\part-1.flv".into());
        let before = store.clone();
        let again = send(&mut store, &alias, at(3));
        assert_eq!(again.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);

        // FileClosed: finalize then close with observed non-zero size/duration.
        let mut close = event("FileClosed", Some("s1"), Some("5440/part-1.flv"));
        close.occurred_at = None;
        close.file_size = Some(4_096);
        close.duration_seconds = Some(12.5);
        let closed = send(&mut store, &close, at(4));
        assert_eq!(closed.disposition, BililiveEventDisposition::Applied);
        let media = &store.media_files[0];
        assert_eq!(media.state, MediaFileState::Closed);
        assert_eq!(media.size_bytes, 4_096);
        assert_eq!(media.duration_seconds, Some(12.5));
        assert_eq!(media.closed_at, Some(at(4)));
        assert_eq!(media.error, None);
        // A close alone never ends the attempt or the session.
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);
        assert_eq!(store.sessions[0].ended_at, None);

        // Duplicate closes (same or changed observations) and a replayed open
        // do not touch terminal media.
        let before = store.clone();
        let duplicate = send(&mut store, &close, at(5));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
        let mut changed_close = close.clone();
        changed_close.file_size = Some(9_999);
        let duplicate = send(&mut store, &changed_close, at(6));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
        let mut reopened = event("FileOpening", Some("s1"), Some("5440/part-1.flv"));
        reopened.occurred_at = None;
        let before = store.clone();
        let duplicate = send(&mut store, &reopened, at(7));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);

        // SessionEnded: completed attempt, ended session, intact history.
        let end = event("SessionEnded", Some("s1"), None);
        let ended = send(&mut store, &end, at(8));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.attempts.len(), 1);
        let attempt = &store.attempts[0];
        assert_eq!(attempt.state, AttemptState::Completed);
        assert_eq!(attempt.end_cause, Some(AttemptEndCause::StreamEnded));
        assert_eq!(attempt.ended_at, Some(at(8)));
        assert_eq!(attempt.error, None);
        let session = &store.sessions[0];
        assert_eq!(session.state, LiveSessionState::Ended);
        assert_eq!(session.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(session.ended_at, Some(at(8)));
        assert_eq!(session.attempts, vec![attempt_id.clone()]);
        assert_eq!(session.media_files, vec![media_id.clone()]);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(store.rooms.len(), 1);

        // Repeated end and a late duplicate start do not reopen anything.
        let before = store.clone();
        let duplicate = send(&mut store, &end, at(9));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
        let before = store.clone();
        let duplicate = send(&mut store, &start, at(10));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 1);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn zero_or_missing_size_close_fails_media_and_attempt_without_closing_empty_file() {
        for size in [Some(0u64), None] {
            let mut store = RecordingStore::default();
            send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
            send(
                &mut store,
                &event("FileOpening", Some("s1"), Some("5440/empty.flv")),
                at(1),
            );
            let mut close = event("FileClosed", Some("s1"), Some("5440/empty.flv"));
            close.file_size = size;
            close.duration_seconds = Some(0.25);
            close.occurred_at = None;
            let outcome = send(&mut store, &close, at(2));
            assert_eq!(outcome.disposition, BililiveEventDisposition::Applied);

            let media = &store.media_files[0];
            assert_eq!(media.state, MediaFileState::Failed, "size {size:?}");
            assert_eq!(media.size_bytes, 0);
            assert_eq!(media.closed_at, Some(at(2)));
            assert!(media.error.is_some());
            assert_eq!(media.duration_seconds, Some(0.25));
            assert_eq!(store.attempts[0].state, AttemptState::Running);
            assert_eq!(store.sessions[0].state, LiveSessionState::Live);

            // A repeated failed close is unchanged, and a later non-zero close
            // cannot resurrect terminal media.
            let before = store.clone();
            let duplicate = send(&mut store, &close, at(3));
            assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
            assert_eq!(store, before);
            let mut good = close.clone();
            good.file_size = Some(8);
            let before = store.clone();
            let duplicate = send(&mut store, &good, at(4));
            assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
            assert_eq!(store, before);

            // The normal end fails the no-media attempt (no empty Closed row exists).
            let ended = send(&mut store, &event("SessionEnded", Some("s1"), None), at(5));
            assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
            let attempt = &store.attempts[0];
            assert_eq!(attempt.state, AttemptState::Failed);
            assert_eq!(attempt.end_cause, Some(AttemptEndCause::NoMedia));
            assert!(attempt.error.is_some());
            assert_eq!(attempt.ended_at, Some(at(5)));
            let session = &store.sessions[0];
            assert_eq!(session.state, LiveSessionState::Ended);
            assert_eq!(session.end_reason, Some(LiveEndReason::Offline));
            assert_eq!(session.ended_at, Some(at(5)));
            assert!(store.attempts.iter().all(|attempt| attempt.state.is_terminal()));
            assert!(store.sessions.iter().all(|session| session.state == LiveSessionState::Ended));
            assert!(store.validate().is_empty());
        }
    }

    #[test]
    fn split_files_share_one_attempt_and_finalize_when_session_ends_after_closing() {
        let mut store = RecordingStore::default();
        let started = send(&mut store, &event("SessionStarted", Some("s-split"), None), at(0));
        let attempt_id = started.attempt_id.clone().unwrap();
        let first = send(
            &mut store,
            &event("FileOpening", Some("s-split"), Some("5440/a.flv")),
            at(1),
        );
        let second = send(
            &mut store,
            &event("FileOpening", Some("s-split"), Some("5440/b.flv")),
            at(2),
        );
        let first_id = first.media_id.clone().unwrap();
        let second_id = second.media_id.clone().unwrap();
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 2);
        for media in &store.media_files {
            assert_eq!(media.owner, MediaFileOwner::attempt(attempt_id.clone()));
            assert_eq!(media.session_id, store.sessions[0].id);
            assert_eq!(media.kind, MediaFileKind::Video);
            assert_eq!(media.state, MediaFileState::Opening);
        }
        assert_eq!(store.attempts[0].media_files, vec![first_id.clone(), second_id.clone()]);
        assert_eq!(store.sessions[0].media_files, vec![first_id.clone(), second_id.clone()]);

        let mut close_first = event("FileClosed", Some("s-split"), Some("5440/a.flv"));
        close_first.file_size = Some(100);
        close_first.occurred_at = None;
        let closed = send(&mut store, &close_first, at(3));
        assert_eq!(closed.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(store.media_files[1].state, MediaFileState::Opening);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);

        // SessionEnded with an open sibling defers: the session becomes
        // Ending, the attempt stays Running and the closed file stays closed.
        let ended = send(&mut store, &event("SessionEnded", Some("s-split"), None), at(4));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ending);
        assert_eq!(store.sessions[0].end_reason, None);
        assert_eq!(store.sessions[0].ended_at, None);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(store.media_files[1].state, MediaFileState::Opening);

        // Repeating the close of the already closed file does not finalize
        // the session while the sibling is still open.
        let before = store.clone();
        let duplicate = send(&mut store, &close_first, at(5));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);

        // The late FileClosed of the last open file finishes the attempt and
        // session. One Closed file (a.flv) is enough to complete the attempt.
        let mut close_second = event("FileClosed", Some("s-split"), Some("5440/b.flv"));
        close_second.file_size = Some(200);
        close_second.duration_seconds = Some(7.5);
        close_second.occurred_at = None;
        let closed_second = send(&mut store, &close_second, at(6));
        assert_eq!(closed_second.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.media_files.len(), 2);
        assert_eq!(store.media_files[1].state, MediaFileState::Closed);
        assert_eq!(store.media_files[1].size_bytes, 200);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.attempts[0].end_cause, Some(AttemptEndCause::StreamEnded));
        assert_eq!(store.attempts[0].ended_at, Some(at(6)));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert_eq!(store.sessions[0].ended_at, Some(at(6)));
        assert!(store.sessions.iter().all(|session| session.state == LiveSessionState::Ended));
        assert!(store.attempts.iter().all(|attempt| attempt.state.is_terminal()));
        assert!(store.validate().is_empty());

        // A repeated end now merely confirms terminal history.
        let before = store.clone();
        let duplicate = send(&mut store, &event("SessionEnded", Some("s-split"), None), at(7));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
    }

    #[test]
    fn split_files_that_are_all_closed_close_under_one_completed_attempt() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s-all"), None), at(0));
        send(
            &mut store,
            &event("FileOpening", Some("s-all"), Some("5440/a.flv")),
            at(1),
        );
        send(
            &mut store,
            &event("FileOpening", Some("s-all"), Some("5440/b.flv")),
            at(2),
        );
        let mut close_a = event("FileClosed", Some("s-all"), Some("5440/a.flv"));
        close_a.file_size = Some(10);
        close_a.duration_seconds = Some(2.0);
        close_a.occurred_at = None;
        send(&mut store, &close_a, at(3));
        let mut close_b = event("FileClosed", Some("s-all"), Some("5440/b.flv"));
        close_b.file_size = Some(20);
        close_b.duration_seconds = Some(3.0);
        close_b.occurred_at = None;
        send(&mut store, &close_b, at(4));
        send(&mut store, &event("SessionEnded", Some("s-all"), None), at(5));

        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.media_files.len(), 2);
        assert!(store.media_files.iter().all(|media| media.state == MediaFileState::Closed));
        assert_eq!(store.media_files[0].size_bytes, 10);
        assert_eq!(store.media_files[1].size_bytes, 20);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn file_events_without_start_synthesize_namespaced_session_and_running_attempt() {
        let mut store = RecordingStore::default();
        let mut open = event("FileOpening", Some("late-1"), Some("5440/late.flv"));
        open.room_name = "迟到的主播".into();
        open.occurred_at = None;
        let opened = send(&mut store, &open, at(0));
        assert_eq!(opened.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        let session = &store.sessions[0];
        assert_eq!(session.id, "bililive:room:5440:session:late-1");
        assert_eq!(session.state, LiveSessionState::Live);
        assert_eq!(session.room_name, "迟到的主播");
        assert_eq!(session.attempts.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        let attempt = &store.attempts[0];
        assert_eq!(attempt.id, "bililive:room:5440:session:late-1:attempt:1");
        assert_eq!(attempt.engine, EngineKind::Bililive);
        assert_eq!(attempt.trigger, AttemptTrigger::Auto);
        assert_eq!(attempt.state, AttemptState::Running);
        assert_eq!(attempt.session_id, session.id);
        assert_eq!(attempt.room_id, 5440);
        assert_eq!(store.media_files.len(), 1);
        assert_eq!(
            store.media_files[0].owner,
            MediaFileOwner::attempt(attempt.id.clone())
        );
        assert_eq!(store.rooms.len(), 1);
        assert_eq!(store.rooms[0].room_id, 5440);
        assert_eq!(store.rooms[0].name, "迟到的主播");

        // Later file events reuse the same synthesized session/attempt.
        let mut close = event("FileClosed", Some("late-1"), Some("5440/late.flv"));
        close.file_size = Some(777);
        close.occurred_at = None;
        send(&mut store, &close, at(1));
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 1);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(store.attempts[0].state, AttemptState::Running);

        // SessionEnded finalizes a session that never reported a start.
        let ended = send(&mut store, &event("SessionEnded", Some("late-1"), None), at(2));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.attempts[0].end_cause, Some(AttemptEndCause::StreamEnded));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert_eq!(store.sessions[0].ended_at, Some(at(2)));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn close_without_prior_open_or_start_synthesizes_media_and_completes_on_end() {
        let mut store = RecordingStore::default();
        let mut close = event("FileClosed", None, Some("5440/only-close.flv"));
        close.file_size = Some(3_000);
        close.duration_seconds = Some(5.0);
        close.occurred_at = None;
        let closed = send(&mut store, &close, at(0));
        assert_eq!(closed.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 1);
        assert!(store.sessions[0].id.starts_with("bililive:room:5440:day:"));
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.attempts[0].trigger, AttemptTrigger::Auto);
        let media = &store.media_files[0];
        assert_eq!(media.state, MediaFileState::Closed);
        assert_eq!(media.size_bytes, 3_000);
        assert_eq!(media.duration_seconds, Some(5.0));
        // With no observed opening, the media row starts at the close time.
        assert_eq!(media.opened_at, at(0));
        assert_eq!(media.closed_at, Some(at(0)));
        // A close alone does not end the recording.
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);

        let ended = send(&mut store, &event("SessionEnded", None, None), at(1));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 1);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn repeated_sessions_create_separate_history_without_duplicate_active_sessions() {
        let mut store = RecordingStore::default();
        // Session 1, explicit recorder id, complete lifecycle.
        send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        let mut open1 = event("FileOpening", Some("s1"), Some("5440/rec.flv"));
        open1.occurred_at = None;
        send(&mut store, &open1, at(1));
        let mut close1 = event("FileClosed", Some("s1"), Some("5440/rec.flv"));
        close1.file_size = Some(500);
        close1.occurred_at = None;
        send(&mut store, &close1, at(2));
        send(&mut store, &event("SessionEnded", Some("s1"), None), at(3));

        // Session 2 may reuse the same relative path: uniqueness is per session.
        send(&mut store, &event("SessionStarted", Some("s2"), None), at(4));
        let mut open2 = event("FileOpening", Some("s2"), Some("5440/rec.flv"));
        open2.occurred_at = None;
        send(&mut store, &open2, at(5));
        let mut close2 = event("FileClosed", Some("s2"), Some("5440/rec.flv"));
        close2.file_size = Some(700);
        close2.occurred_at = None;
        send(&mut store, &close2, at(6));
        send(&mut store, &event("SessionEnded", Some("s2"), None), at(7));

        assert_eq!(store.sessions.len(), 2);
        assert_eq!(store.attempts.len(), 2);
        assert_eq!(store.media_files.len(), 2);
        assert!(store.sessions.iter().all(|session| session.state == LiveSessionState::Ended));
        assert!(store.attempts.iter().all(|attempt| attempt.state == AttemptState::Completed));
        assert!(store.media_files.iter().all(|media| media.state == MediaFileState::Closed));
        let first = &store.sessions[0];
        let second = &store.sessions[1];
        assert_eq!(first.id, "bililive:room:5440:session:s1");
        assert_eq!(second.id, "bililive:room:5440:session:s2");
        assert_eq!(first.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(second.end_reason, Some(LiveEndReason::Offline));
        assert_ne!(first.attempts, second.attempts);
        assert_eq!(store.media_files[0].session_id, first.id);
        assert_eq!(store.media_files[1].session_id, second.id);
        assert_eq!(store.rooms.len(), 1);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn explicit_new_session_replaces_unended_session_as_interrupted() {
        let mut store = RecordingStore::default();
        let first = send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        let first_attempt = first.attempt_id.clone().unwrap();
        let replaced = send(&mut store, &event("SessionStarted", Some("s2"), None), at(1));
        assert_eq!(replaced.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 2);
        assert_eq!(store.attempts.len(), 2);

        let old = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s1")
            .unwrap();
        assert_eq!(old.state, LiveSessionState::Ended);
        assert_eq!(old.end_reason, Some(LiveEndReason::Replaced));
        assert_eq!(old.ended_at, Some(at(1)));
        let old_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.id == first_attempt)
            .unwrap();
        assert_eq!(old_attempt.state, AttemptState::Failed);
        assert_eq!(old_attempt.end_cause, Some(AttemptEndCause::Interrupted));
        assert!(old_attempt.error.is_some());

        let new = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s2")
            .unwrap();
        assert_eq!(new.state, LiveSessionState::Live);
        assert_eq!(new.end_reason, None);
        let new_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == new.id)
            .unwrap();
        assert_eq!(new_attempt.state, AttemptState::Running);
        assert_eq!(new_attempt.trigger, AttemptTrigger::Auto);
        assert_eq!(
            store
                .sessions
                .iter()
                .filter(|session| session.state != LiveSessionState::Ended)
                .count(),
            1
        );
        assert_eq!(
            store
                .attempts
                .iter()
                .filter(|attempt| !attempt.state.is_terminal())
                .count(),
            1
        );
        assert!(store.validate().is_empty());

        // Ending the new session never rewrites the replaced one.
        send(&mut store, &event("SessionEnded", Some("s2"), None), at(2));
        assert_eq!(
            store.attempts.iter().find(|attempt| attempt.id == first_attempt).unwrap().state,
            AttemptState::Failed
        );
        assert!(store.sessions.iter().all(|session| session.state == LiveSessionState::Ended));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn a_second_attempt_in_a_still_open_session_is_a_retry() {
        let mut store = RecordingStore::default();
        let start = event("SessionStarted", Some("s1"), None);
        let first = send(&mut store, &start, at(0));
        let first_attempt = first.attempt_id.clone().unwrap();

        // Simulate an engine failure observed outside the adapter: the attempt
        // is terminal but the session is still open (webhook has not ended it).
        store.attempts[0].interrupt("模拟引擎退出", at(1)).unwrap();
        assert_eq!(store.attempts[0].state, AttemptState::Failed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);

        let restarted = send(&mut store, &start, at(2));
        assert_eq!(restarted.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.attempts.len(), 2);
        let second = &store.attempts[1];
        assert_eq!(second.state, AttemptState::Running);
        assert_eq!(second.trigger, AttemptTrigger::Retry);
        assert_eq!(second.retry_of.as_deref(), Some(first_attempt.as_str()));
        assert_eq!(second.seq, 2);
        assert_eq!(second.engine, EngineKind::Bililive);
        assert_eq!(
            store.sessions[0].attempts,
            vec![first_attempt.clone(), second.id.clone()]
        );
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);
        assert_eq!(store.sessions.len(), 1);
        assert!(store.validate().is_empty());

        // End without media: the retry fails as NoMedia; the original failure
        // stays intact.
        send(&mut store, &event("SessionEnded", Some("s1"), None), at(3));
        assert_eq!(store.attempts[0].state, AttemptState::Failed);
        assert_eq!(store.attempts[0].end_cause, Some(AttemptEndCause::Interrupted));
        assert_eq!(store.attempts[1].state, AttemptState::Failed);
        assert_eq!(store.attempts[1].end_cause, Some(AttemptEndCause::NoMedia));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn sessions_without_recorder_session_id_are_correlated_by_active_session_and_day() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", None, None), at(0));
        let first_id = store.sessions[0].id.clone();
        assert!(first_id.starts_with("bililive:room:5440:day:"), "{first_id}");
        let mut open = event("FileOpening", None, Some("5440/a.flv"));
        open.occurred_at = None;
        send(&mut store, &open, at(1));
        let mut close = event("FileClosed", None, Some("5440/a.flv"));
        close.file_size = Some(10);
        close.occurred_at = None;
        send(&mut store, &close, at(2));
        let first_end = event("SessionEnded", None, None);
        send(&mut store, &first_end, at(3));
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);

        // A repeated end without an id is idempotent even though no active
        // session remains to be discovered.
        let before = store.clone();
        let duplicate = send(&mut store, &first_end, at(4));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);

        // Another no-id start on the same day gets its own session instead of
        // colliding with ended history.
        send(&mut store, &event("SessionStarted", None, None), at(5));
        assert_eq!(store.sessions.len(), 2);
        assert_ne!(store.sessions[0].id, store.sessions[1].id);
        assert_eq!(store.sessions[1].state, LiveSessionState::Live);
        send(&mut store, &event("SessionEnded", None, None), at(6));
        assert_eq!(store.sessions.len(), 2);
        assert!(store.sessions.iter().all(|session| session.state == LiveSessionState::Ended));
        assert_eq!(store.attempts.len(), 2);
        assert_eq!(store.attempts[1].state, AttemptState::Failed);
        assert_eq!(store.attempts[1].end_cause, Some(AttemptEndCause::NoMedia));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn missing_room_is_upserted_and_existing_room_configuration_is_preserved() {
        // Missing room: a minimal pool entry is created from event metadata.
        let mut store = RecordingStore::default();
        let mut start = event("SessionStarted", Some("s1"), None);
        start.room_name = "新主播".into();
        start.title = "新标题".into();
        start.occurred_at = None;
        send(&mut store, &start, at(0));
        assert_eq!(store.rooms.len(), 1);
        let room = &store.rooms[0];
        assert_eq!(room.room_id, 5440);
        assert_eq!(room.name, "新主播");
        assert_eq!(room.title, "新标题");
        assert!(!room.auto_record, "the minimal upsert must not opt into auto recording");
        assert_eq!(room.created_at, at(0));
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].room_name, "新主播");
        assert!(store.validate().is_empty());

        // Existing room: configuration survives events that carry no metadata.
        let mut store = RecordingStore::default();
        let mut existing = Room::new(5440, true, at(0));
        existing.name = "已有主播".into();
        existing.title = "已有标题".into();
        existing.overrides.quality = Some(25_000);
        store.rooms.push(existing.clone());
        let mut start = event("SessionStarted", Some("s1"), None);
        start.room_name.clear();
        start.title.clear();
        start.occurred_at = None;
        send(&mut store, &start, at(1));
        assert_eq!(store.rooms.len(), 1);
        let room = &store.rooms[0];
        assert_eq!(room.name, existing.name);
        assert_eq!(room.title, existing.title);
        assert!(room.auto_record);
        assert_eq!(room.overrides.quality, Some(25_000));
        assert_eq!(room.updated_at, existing.updated_at);
        assert_eq!(store.sessions[0].room_name, "已有主播");
        assert_eq!(store.sessions[0].title, "已有标题");
        assert!(store.validate().is_empty());
    }

    #[test]
    fn path_traversal_and_absolute_paths_are_rejected_without_mutating_the_store() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        send(
            &mut store,
            &event("FileOpening", Some("s1"), Some("5440/ok.flv")),
            at(1),
        );
        let before = store.clone();
        let bad_paths = [
            "",
            "   ",
            "../evil.flv",
            "..\\evil.flv",
            "5440/../../evil.flv",
            "5440/..\\..\\evil.flv",
            "5440/evil.flv/..",
            "/etc/passwd",
            "\\evil.flv",
            "//server/share/evil.flv",
            "C:/evil.flv",
            "c:\\evil.flv",
            "C:evil.flv",
            "\\\\server\\share\\evil.flv",
            "5440/.. /evil.flv",
            "5440/./../evil.flv",
            "5440/CON.flv",
            "5440/nul",
            "5440/com1.flv",
            "5440/evil.:stream.flv",
            "5440/evil\u{0000}.flv",
            "5440/sub/C:/evil.flv",
        ];
        for path in bad_paths {
            for kind in ["FileOpening", "FileClosed"] {
                let mut ev = event(kind, Some("s1"), Some(path));
                ev.file_size = Some(100);
                ev.occurred_at = None;
                let error = expect_error(&mut store, &ev, at(2));
                assert!(!error.is_empty(), "path {path:?} ({kind}) must be rejected");
            }
        }
        // Rejecting a path must not synthesize rooms, sessions or media.
        let mut empty = RecordingStore::default();
        let mut ev = event("FileOpening", Some("x"), Some("../escape.flv"));
        ev.occurred_at = None;
        let error = apply_live_event(&mut empty, &ev, at(0)).expect_err("traversal must fail");
        assert!(error.contains(".."), "{error}");
        assert!(empty.rooms.is_empty());
        assert!(empty.sessions.is_empty());
        assert!(empty.attempts.is_empty());
        assert!(empty.media_files.is_empty());

        // Valid normalization cases.
        assert_eq!(
            normalize_relative_path("5440//sub/./a.flv").unwrap(),
            "5440/sub/a.flv"
        );
        assert_eq!(
            normalize_relative_path("5440\\sub\\a.flv").unwrap(),
            "5440/sub/a.flv"
        );
        assert_eq!(
            normalize_relative_path(" 5440/测试 标题.flv ").unwrap(),
            "5440/测试 标题.flv"
        );
        assert_eq!(
            normalize_relative_path("sub/evil.flv/.").unwrap(),
            "sub/evil.flv"
        );
        assert_eq!(store, before);
    }

    #[test]
    fn records_dir_builds_full_paths_and_untrusted_event_roots_are_ignored() {
        let root = std::env::temp_dir().join("blt-bililive-domain-root");
        let mut store = RecordingStore::default();
        let mut open = event("FileOpening", Some("s1"), Some("5440/part.flv"));
        open.records_root = Some("C:/outside-root".into());
        open.absolute_path = Some("C:/outside-root/evil.flv".into());
        open.occurred_at = None;
        let outcome =
            apply_live_event_with_records_dir(&mut store, &open, at(0), Some(&root)).unwrap();
        assert_eq!(outcome.disposition, BililiveEventDisposition::Applied);
        let media = &store.media_files[0];
        assert_eq!(media.relative_path, "5440/part.flv");
        assert_eq!(Path::new(&media.path), root.join("5440").join("part.flv"));
        assert!(!Path::new(&media.path).starts_with("C:/outside-root"));
        assert_eq!(store.media_files.len(), 1);
        assert!(store.validate().is_empty());

        // Without a caller-supplied root only the normalized relative path is
        // stored (in both path and relative_path).
        let mut store = RecordingStore::default();
        let open = event("FileOpening", Some("s1"), Some("5440/part.flv"));
        apply_live_event(&mut store, &open, at(0)).unwrap();
        assert_eq!(store.media_files[0].path, "5440/part.flv");
        assert_eq!(store.media_files[0].relative_path, "5440/part.flv");
    }

    #[test]
    fn explicit_start_binds_an_active_synthetic_session_instead_of_splitting_history() {
        let mut store = RecordingStore::default();
        let mut open = event("FileOpening", None, Some("5440/early.flv"));
        open.occurred_at = None;
        send(&mut store, &open, at(0));
        let attempt_id = store.attempts[0].id.clone();
        assert!(store.sessions[0].id.starts_with("bililive:room:5440:day:"));

        let start = event("SessionStarted", Some("real-session"), None);
        let started = send(&mut store, &start, at(1));
        assert_eq!(started.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].id, "bililive:room:5440:session:real-session");
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.attempts[0].id, attempt_id);
        assert_eq!(store.attempts[0].session_id, store.sessions[0].id);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.media_files[0].session_id, store.sessions[0].id);
        assert_eq!(store.sessions[0].attempts, vec![attempt_id.clone()]);
        assert!(store.validate().is_empty());

        // Later events with the real id find the rebound session.
        let mut close = event("FileClosed", Some("real-session"), Some("5440/early.flv"));
        close.file_size = Some(123);
        close.occurred_at = None;
        send(&mut store, &close, at(2));
        assert_eq!(store.media_files.len(), 1);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        send(
            &mut store,
            &event("SessionEnded", Some("real-session"), None),
            at(3),
        );
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn session_ended_defers_until_late_close_and_stream_ended_is_ignored() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s-late"), None), at(0));
        send(
            &mut store,
            &event("FileOpening", Some("s-late"), Some("5440/late.flv")),
            at(1),
        );

        // StreamEnded only reports the room going offline (v3 carries no
        // session id and sends it even when nothing is recording), so it must
        // not finalize or even mutate the store.
        let stream_ended = event("StreamEnded", None, None);
        let before = store.clone();
        let ignored = send(&mut store, &stream_ended, at(2));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.media_files[0].state, MediaFileState::Opening);

        // SessionEnded with an open file is deferred, not failed: the session
        // waits in Ending for the final FileClosed and the attempt stays live.
        let end = event("SessionEnded", Some("s-late"), None);
        let ended = send(&mut store, &end, at(3));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ending);
        assert_eq!(store.sessions[0].end_reason, None);
        assert_eq!(store.sessions[0].ended_at, None);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.media_files[0].state, MediaFileState::Opening);

        // A repeated SessionEnded while the file is still open is a duplicate.
        let before = store.clone();
        let duplicate = send(&mut store, &end, at(4));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);

        // The late close settles the media row, the attempt and the session.
        let mut close = event("FileClosed", Some("s-late"), Some("5440/late.flv"));
        close.file_size = Some(2_048);
        close.occurred_at = None;
        let closed = send(&mut store, &close, at(5));
        assert_eq!(closed.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 1);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(store.media_files[0].size_bytes, 2_048);
        assert_eq!(store.media_files[0].closed_at, Some(at(5)));
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.attempts[0].end_cause, Some(AttemptEndCause::StreamEnded));
        assert_eq!(store.attempts[0].ended_at, Some(at(5)));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert_eq!(store.sessions[0].ended_at, Some(at(5)));
        assert!(store.validate().is_empty());

        // Both end shapes are now no-ops.
        let before = store.clone();
        let duplicate = send(&mut store, &end, at(6));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        let ignored = send(&mut store, &stream_ended, at(7));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);
    }

    #[test]
    fn event_timestamps_prefer_occurred_at_over_now() {
        let mut store = RecordingStore::default();
        let mut start = event("SessionStarted", Some("s-time"), None);
        start.occurred_at = Some(at(10));
        send(&mut store, &start, at(20));
        let mut open = event("FileOpening", Some("s-time"), Some("5440/t.flv"));
        open.occurred_at = Some(at(11));
        send(&mut store, &open, at(21));
        let mut close = event("FileClosed", Some("s-time"), Some("5440/t.flv"));
        close.file_size = Some(5);
        close.occurred_at = Some(at(12));
        send(&mut store, &close, at(22));
        let mut end = event("SessionEnded", Some("s-time"), None);
        end.occurred_at = Some(at(13));
        send(&mut store, &end, at(23));

        assert_eq!(store.sessions[0].started_at, at(10));
        assert_eq!(store.sessions[0].ended_at, Some(at(13)));
        assert_eq!(store.media_files[0].opened_at, at(11));
        assert_eq!(store.media_files[0].closed_at, Some(at(12)));
        assert_eq!(store.attempts[0].started_at, Some(at(10)));
        assert_eq!(store.attempts[0].ended_at, Some(at(13)));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn unsupported_events_are_ignored_without_touching_the_store() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        let before = store.clone();
        for event_type in [
            "StreamStarted",
            "stream.started",
            "StreamEnded",
            "stream.ended",
            "FileError",
            "recording.failed",
            "recording.stalled",
            "unknown.event",
        ] {
            let mut ev = event(event_type, Some("s1"), Some("5440/a.flv"));
            ev.occurred_at = None;
            let outcome = send(&mut store, &ev, at(1));
            assert_eq!(
                outcome.disposition,
                BililiveEventDisposition::Ignored,
                "{event_type}"
            );
            assert_eq!(store, before, "{event_type} must not mutate");
        }
        // Unsupported events do not even require a room id.
        let mut anonymous = event("StreamStarted", None, None);
        anonymous.room_id = None;
        anonymous.occurred_at = None;
        let outcome = send(&mut store, &anonymous, at(2));
        assert_eq!(outcome.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);
    }

    #[test]
    fn raw_recorder_type_aliases_are_understood_when_event_type_is_not_normalized() {
        let mut store = RecordingStore::default();
        // v3 raw types kept verbatim in event_type.
        let mut start = event("recording.started", Some("s-raw"), None);
        start.raw_type = "recording.started".into();
        start.occurred_at = None;
        send(&mut store, &start, at(0));
        let mut open = event("recording.output.opened", Some("s-raw"), Some("5440/raw.flv"));
        open.raw_type = "recording.output.opened".into();
        open.occurred_at = None;
        send(&mut store, &open, at(1));
        let mut close = event("recording.output.closed", Some("s-raw"), Some("5440/raw.flv"));
        close.raw_type = "recording.output.closed".into();
        close.file_size = Some(42);
        close.occurred_at = None;
        send(&mut store, &close, at(2));
        // A v2 event whose normalized type was not applied still falls back to
        // the raw EventType.
        let mut end = event("some.other.type", Some("s-raw"), None);
        end.raw_type = "SessionEnded".into();
        end.occurred_at = None;
        let ended = send(&mut store, &end, at(3));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn missing_room_id_or_relative_path_is_an_error_without_mutation() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        let before = store.clone();

        let mut no_room = event("FileOpening", Some("s1"), Some("5440/a.flv"));
        no_room.room_id = None;
        no_room.occurred_at = None;
        expect_error(&mut store, &no_room, at(1));

        let mut zero_room = event("SessionEnded", Some("s1"), None);
        zero_room.room_id = Some(0);
        zero_room.occurred_at = None;
        expect_error(&mut store, &zero_room, at(1));

        let mut no_path_open = event("FileOpening", Some("s1"), None);
        no_path_open.occurred_at = None;
        expect_error(&mut store, &no_path_open, at(1));

        let mut no_path_close = event("FileClosed", Some("s1"), None);
        no_path_close.file_size = Some(1);
        no_path_close.occurred_at = None;
        expect_error(&mut store, &no_path_close, at(1));

        assert_eq!(store, before);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn file_opening_after_session_ended_is_allowed_while_the_session_is_ending() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s-ending"), None), at(0));
        send(
            &mut store,
            &event("FileOpening", Some("s-ending"), Some("5440/a.flv")),
            at(1),
        );
        send(&mut store, &event("SessionEnded", Some("s-ending"), None), at(2));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ending);
        assert_eq!(store.attempts[0].state, AttemptState::Running);

        // The daemon may report another output file after SessionEnded.
        let opened = send(
            &mut store,
            &event("FileOpening", Some("s-ending"), Some("5440/b.flv")),
            at(3),
        );
        assert_eq!(opened.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.media_files.len(), 2);
        assert_eq!(
            store.sessions[0].state,
            LiveSessionState::Ending,
            "a file event must not revive a session that is waiting to finish"
        );
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.media_files[1].state, MediaFileState::Opening);
        assert_eq!(
            store.media_files[1].owner,
            MediaFileOwner::attempt(store.attempts[0].id.clone())
        );
        assert_eq!(store.media_files[1].session_id, store.sessions[0].id);
        assert!(store.validate().is_empty());

        // StreamEnded remains a no-op after SessionEnded.
        let before = store.clone();
        let ignored = send(
            &mut store,
            &event("StreamEnded", Some("s-ending"), None),
            at(4),
        );
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);

        // Closing the first file leaves b.flv open, so the session keeps waiting.
        let mut close_a = event("FileClosed", Some("s-ending"), Some("5440/a.flv"));
        close_a.file_size = Some(100);
        close_a.occurred_at = None;
        send(&mut store, &close_a, at(5));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ending);
        assert_eq!(store.attempts[0].state, AttemptState::Running);
        assert_eq!(store.media_files[0].state, MediaFileState::Closed);
        assert_eq!(store.media_files[1].state, MediaFileState::Opening);

        // Closing the last open file completes the attempt and ends the session.
        let mut close_b = event("FileClosed", Some("s-ending"), Some("5440/b.flv"));
        close_b.file_size = Some(250);
        close_b.occurred_at = None;
        send(&mut store, &close_b, at(6));
        assert!(
            store
                .media_files
                .iter()
                .all(|media| media.state == MediaFileState::Closed)
        );
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(
            store.attempts[0].end_cause,
            Some(AttemptEndCause::StreamEnded)
        );
        assert_eq!(store.attempts[0].ended_at, Some(at(6)));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert_eq!(store.sessions[0].ended_at, Some(at(6)));
        assert!(store.validate().is_empty());
    }

    #[test]
    fn expire_ending_sessions_finalizes_only_stale_ending_sessions() {
        let mut store = RecordingStore::default();

        // Room 5440: Ending with one closed and one open file. On expiry the
        // open file fails and the attempt completes (it owns a Closed file).
        send(
            &mut store,
            &event("SessionStarted", Some("s-expire-closed"), None),
            at(0),
        );
        send(
            &mut store,
            &event("FileOpening", Some("s-expire-closed"), Some("5440/a.flv")),
            at(1),
        );
        send(
            &mut store,
            &event("FileOpening", Some("s-expire-closed"), Some("5440/b.flv")),
            at(1),
        );
        let mut close_a = event("FileClosed", Some("s-expire-closed"), Some("5440/a.flv"));
        close_a.file_size = Some(100);
        close_a.occurred_at = None;
        send(&mut store, &close_a, at(2));
        send(
            &mut store,
            &event("SessionEnded", Some("s-expire-closed"), None),
            at(3),
        );

        // Room 5441: Ending with only an open file. On expiry the attempt fails.
        send(
            &mut store,
            &in_room(event("SessionStarted", Some("s-expire-open"), None), 5441),
            at(0),
        );
        send(
            &mut store,
            &in_room(
                event("FileOpening", Some("s-expire-open"), Some("5441/a.flv")),
                5441,
            ),
            at(1),
        );
        send(
            &mut store,
            &in_room(event("SessionEnded", Some("s-expire-open"), None), 5441),
            at(2),
        );

        // Room 5442: still Live, so grace expiry must not touch it.
        send(
            &mut store,
            &in_room(event("SessionStarted", Some("s-expire-live"), None), 5442),
            at(0),
        );
        send(
            &mut store,
            &in_room(
                event("FileOpening", Some("s-expire-live"), Some("5442/a.flv")),
                5442,
            ),
            at(1),
        );
        assert_eq!(
            store
                .sessions
                .iter()
                .filter(|session| session.state == LiveSessionState::Ending)
                .count(),
            2
        );

        // Inside the grace window nothing happens.
        let before = store.clone();
        let expired = expire_ending_sessions(&mut store, at(10), Duration::seconds(30)).unwrap();
        assert_eq!(expired, 0);
        assert_eq!(store, before);

        // At/after grace both Ending sessions finalize; the Live session stays.
        let expired = expire_ending_sessions(&mut store, at(40), Duration::seconds(30)).unwrap();
        assert_eq!(expired, 2);
        assert!(store.validate().is_empty());

        let closed_session = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s-expire-closed")
            .unwrap();
        assert_eq!(closed_session.state, LiveSessionState::Ended);
        assert_eq!(closed_session.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(closed_session.ended_at, Some(at(40)));
        let closed_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == closed_session.id)
            .unwrap();
        assert_eq!(closed_attempt.state, AttemptState::Completed);
        assert_eq!(
            closed_attempt.end_cause,
            Some(AttemptEndCause::StreamEnded)
        );
        assert_eq!(closed_attempt.ended_at, Some(at(40)));
        let closed_media: Vec<_> = store
            .media_files
            .iter()
            .filter(|media| media.session_id == closed_session.id)
            .collect();
        assert_eq!(closed_media.len(), 2);
        let a = closed_media
            .iter()
            .find(|media| media.relative_path == "5440/a.flv")
            .unwrap();
        let b = closed_media
            .iter()
            .find(|media| media.relative_path == "5440/b.flv")
            .unwrap();
        assert_eq!(a.state, MediaFileState::Closed);
        assert_eq!(a.size_bytes, 100);
        assert_eq!(b.state, MediaFileState::Failed);
        assert!(b.error.is_some());
        assert_eq!(b.closed_at, Some(at(40)));

        let open_session = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5441:session:s-expire-open")
            .unwrap();
        assert_eq!(open_session.state, LiveSessionState::Ended);
        assert_eq!(open_session.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(open_session.ended_at, Some(at(40)));
        let open_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == open_session.id)
            .unwrap();
        assert_eq!(open_attempt.state, AttemptState::Failed);
        assert_eq!(open_attempt.end_cause, Some(AttemptEndCause::NoMedia));
        let open_media = store
            .media_files
            .iter()
            .find(|media| media.session_id == open_session.id)
            .unwrap();
        assert_eq!(open_media.state, MediaFileState::Failed);
        assert!(open_media.error.is_some());

        let live_session = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5442:session:s-expire-live")
            .unwrap();
        assert_eq!(live_session.state, LiveSessionState::Live);
        let live_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == live_session.id)
            .unwrap();
        assert_eq!(live_attempt.state, AttemptState::Running);
        let live_media = store
            .media_files
            .iter()
            .find(|media| media.session_id == live_session.id)
            .unwrap();
        assert_eq!(live_media.state, MediaFileState::Opening);

        // Idempotent once every Ending session is gone.
        let before = store.clone();
        let expired = expire_ending_sessions(&mut store, at(100), Duration::seconds(30)).unwrap();
        assert_eq!(expired, 0);
        assert_eq!(store, before);
    }

    #[test]
    fn finish_open_sessions_now_finalizes_live_and_ending_sessions_with_the_given_reason() {
        let mut store = RecordingStore::default();

        // Room 5440: Live session with one closed and one open file.
        send(
            &mut store,
            &event("SessionStarted", Some("s-force-live"), None),
            at(0),
        );
        send(
            &mut store,
            &event("FileOpening", Some("s-force-live"), Some("5440/a.flv")),
            at(1),
        );
        let mut close_a = event("FileClosed", Some("s-force-live"), Some("5440/a.flv"));
        close_a.file_size = Some(100);
        close_a.occurred_at = None;
        send(&mut store, &close_a, at(2));
        send(
            &mut store,
            &event("FileOpening", Some("s-force-live"), Some("5440/b.flv")),
            at(3),
        );

        // Room 5441: Ending session with one open file.
        send(
            &mut store,
            &in_room(event("SessionStarted", Some("s-force-ending"), None), 5441),
            at(0),
        );
        send(
            &mut store,
            &in_room(
                event("FileOpening", Some("s-force-ending"), Some("5441/a.flv")),
                5441,
            ),
            at(1),
        );
        let mut ending = in_room(event("SessionEnded", Some("s-force-ending"), None), 5441);
        ending.occurred_at = None;
        send(&mut store, &ending, at(2));

        // Room 5443: already-finished session; forced finish must leave it alone.
        send(
            &mut store,
            &in_room(event("SessionStarted", Some("s-force-done"), None), 5443),
            at(0),
        );
        send(
            &mut store,
            &in_room(
                event("FileOpening", Some("s-force-done"), Some("5443/a.flv")),
                5443,
            ),
            at(1),
        );
        let mut done_close = in_room(
            event("FileClosed", Some("s-force-done"), Some("5443/a.flv")),
            5443,
        );
        done_close.file_size = Some(50);
        done_close.occurred_at = None;
        send(&mut store, &done_close, at(2));
        let mut done_end = in_room(event("SessionEnded", Some("s-force-done"), None), 5443);
        done_end.occurred_at = None;
        send(&mut store, &done_end, at(3));

        let done_session_id = "bililive:room:5443:session:s-force-done";
        let done_session_before = store
            .sessions
            .iter()
            .find(|session| session.id == done_session_id)
            .unwrap()
            .clone();
        let done_attempt_before = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == done_session_id)
            .unwrap()
            .clone();
        let done_media_before = store
            .media_files
            .iter()
            .find(|media| media.session_id == done_session_id)
            .unwrap()
            .clone();

        let finished =
            finish_open_sessions_now(&mut store, at(10), LiveEndReason::Interrupted).unwrap();
        assert_eq!(finished, 2);
        assert!(store.validate().is_empty());

        // Live room: open media fails, the attempt completes via its Closed
        // file, and both session/attempt carry the Interrupted cause.
        let live = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s-force-live")
            .unwrap();
        assert_eq!(live.state, LiveSessionState::Ended);
        assert_eq!(live.end_reason, Some(LiveEndReason::Interrupted));
        assert_eq!(live.ended_at, Some(at(10)));
        let live_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == live.id)
            .unwrap();
        assert_eq!(live_attempt.state, AttemptState::Completed);
        assert_eq!(
            live_attempt.end_cause,
            Some(AttemptEndCause::Interrupted)
        );
        assert_eq!(live_attempt.ended_at, Some(at(10)));
        let live_media: Vec<_> = store
            .media_files
            .iter()
            .filter(|media| media.session_id == live.id)
            .collect();
        assert_eq!(live_media.len(), 2);
        let live_a = live_media
            .iter()
            .find(|media| media.relative_path == "5440/a.flv")
            .unwrap();
        let live_b = live_media
            .iter()
            .find(|media| media.relative_path == "5440/b.flv")
            .unwrap();
        assert_eq!(live_a.state, MediaFileState::Closed);
        assert_eq!(live_a.size_bytes, 100);
        assert_eq!(live_b.state, MediaFileState::Failed);
        assert!(live_b.error.is_some());
        assert_eq!(live_b.closed_at, Some(at(10)));

        // Ending room: the still-open file fails and the no-media attempt
        // fails as Interrupted.
        let ending = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5441:session:s-force-ending")
            .unwrap();
        assert_eq!(ending.state, LiveSessionState::Ended);
        assert_eq!(ending.end_reason, Some(LiveEndReason::Interrupted));
        assert_eq!(ending.ended_at, Some(at(10)));
        let ending_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == ending.id)
            .unwrap();
        assert_eq!(ending_attempt.state, AttemptState::Failed);
        assert_eq!(
            ending_attempt.end_cause,
            Some(AttemptEndCause::Interrupted)
        );
        assert_eq!(
            ending_attempt
                .error
                .as_ref()
                .and_then(|error| error.kind.as_deref()),
            Some("interrupted")
        );
        let ending_media = store
            .media_files
            .iter()
            .find(|media| media.session_id == ending.id)
            .unwrap();
        assert_eq!(ending_media.state, MediaFileState::Failed);
        assert!(ending_media.error.is_some());

        // The already-finished session is untouched.
        assert_eq!(
            store
                .sessions
                .iter()
                .find(|session| session.id == done_session_id)
                .unwrap(),
            &done_session_before
        );
        assert_eq!(
            store
                .attempts
                .iter()
                .find(|attempt| attempt.session_id == done_session_id)
                .unwrap(),
            &done_attempt_before
        );
        assert_eq!(
            store
                .media_files
                .iter()
                .find(|media| media.session_id == done_session_id)
                .unwrap(),
            &done_media_before
        );

        // Nothing left open: a second call is a no-op.
        let before = store.clone();
        let finished =
            finish_open_sessions_now(&mut store, at(11), LiveEndReason::Interrupted).unwrap();
        assert_eq!(finished, 0);
        assert_eq!(store, before);

        // UserStopped maps to a non-retryable UserStopped failure for a
        // session without any closed media.
        let mut store = RecordingStore::default();
        send(
            &mut store,
            &event("SessionStarted", Some("s-stop"), None),
            at(0),
        );
        send(
            &mut store,
            &event("FileOpening", Some("s-stop"), Some("5440/stop.flv")),
            at(1),
        );
        let finished =
            finish_open_sessions_now(&mut store, at(5), LiveEndReason::UserStopped).unwrap();
        assert_eq!(finished, 1);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::UserStopped));
        assert_eq!(store.sessions[0].ended_at, Some(at(5)));
        assert_eq!(store.attempts[0].state, AttemptState::Failed);
        assert_eq!(
            store.attempts[0].end_cause,
            Some(AttemptEndCause::UserStopped)
        );
        assert!(
            !store.attempts[0]
                .error
                .as_ref()
                .map(|error| error.retryable)
                .unwrap_or(true)
        );
        assert_eq!(store.media_files[0].state, MediaFileState::Failed);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn unknown_explicit_end_and_file_events_do_not_touch_a_different_active_session() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        let opened = send(
            &mut store,
            &event("FileOpening", Some("s1"), Some("5440/s1.flv")),
            at(1),
        );
        let s1_media = opened.media_id.clone().unwrap();
        let before = store.clone();

        // An end/FileOpening/FileClosed carrying a different explicit id while
        // s1 is the identified active session must not attach to or end s1.
        let mut end_s2 = event("SessionEnded", Some("s2"), None);
        end_s2.occurred_at = None;
        let ignored = send(&mut store, &end_s2, at(2));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);

        let mut open_s2 = event("FileOpening", Some("s2"), Some("5440/s2-open.flv"));
        open_s2.occurred_at = None;
        let ignored = send(&mut store, &open_s2, at(3));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);

        let mut close_s2 = event("FileClosed", Some("s2"), Some("5440/s2-close.flv"));
        close_s2.file_size = Some(999);
        close_s2.occurred_at = None;
        let ignored = send(&mut store, &close_s2, at(4));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.media_files.len(), 1);
        assert_eq!(store.media_files[0].id, s1_media);
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);
        assert_eq!(store.attempts[0].state, AttemptState::Running);

        // s1 itself ends later (via its own explicit id): SessionEnded defers
        // while s1.flv is open, then the late close completes it.
        send(&mut store, &event("SessionEnded", Some("s1"), None), at(5));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ending);
        let mut close_s1 = event("FileClosed", Some("s1"), Some("5440/s1.flv"));
        close_s1.file_size = Some(500);
        close_s1.occurred_at = None;
        send(&mut store, &close_s1, at(6));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);

        // Now s2 can have its own complete, separate history.
        send(&mut store, &event("SessionStarted", Some("s2"), None), at(7));
        send(
            &mut store,
            &event("FileOpening", Some("s2"), Some("5440/s2.flv")),
            at(8),
        );
        let mut close_s2b = event("FileClosed", Some("s2"), Some("5440/s2.flv"));
        close_s2b.file_size = Some(700);
        close_s2b.occurred_at = None;
        send(&mut store, &close_s2b, at(9));
        send(&mut store, &event("SessionEnded", Some("s2"), None), at(10));

        assert_eq!(store.sessions.len(), 2);
        assert_eq!(store.attempts.len(), 2);
        assert_eq!(store.media_files.len(), 2);
        let session1 = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s1")
            .unwrap();
        let session2 = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s2")
            .unwrap();
        assert_eq!(session1.state, LiveSessionState::Ended);
        assert_eq!(session1.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(session2.state, LiveSessionState::Ended);
        assert_eq!(session2.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(session1.media_files, vec![s1_media]);
        assert_eq!(session2.media_files.len(), 1);
        assert_eq!(
            store
                .media_files
                .iter()
                .find(|media| media.session_id == session1.id)
                .unwrap()
                .relative_path,
            "5440/s1.flv"
        );
        assert_eq!(
            store
                .media_files
                .iter()
                .find(|media| media.session_id == session2.id)
                .unwrap()
                .relative_path,
            "5440/s2.flv"
        );
        assert!(
            store
                .media_files
                .iter()
                .all(|media| media.state == MediaFileState::Closed)
        );
        assert!(
            store
                .attempts
                .iter()
                .all(|attempt| attempt.state == AttemptState::Completed)
        );
        assert!(store.validate().is_empty());

        // With no active session at all, an unknown explicit end is ignored
        // as long as the room itself already exists.
        let mut store = RecordingStore::default();
        store.rooms.push(Room::new(5440, false, at(0)));
        let before = store.clone();
        let mut ghost = event("SessionEnded", Some("ghost"), None);
        ghost.occurred_at = None;
        ghost.room_name.clear();
        ghost.title.clear();
        let ignored = send(&mut store, &ghost, at(1));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(store, before);

        // An ignored event is also a true no-op when its room is not known.
        let mut empty = RecordingStore::default();
        let before = empty.clone();
        let mut ghost = event("SessionEnded", Some("ghost"), None);
        ghost.occurred_at = None;
        let ignored = send(&mut empty, &ghost, at(0));
        assert_eq!(ignored.disposition, BililiveEventDisposition::Ignored);
        assert_eq!(empty, before);
        assert!(empty.rooms.is_empty());
    }

    #[test]
    fn explicit_ids_bind_an_active_synthetic_session_for_file_and_end_events() {
        // File event with an explicit id binds the active id-less session.
        let mut store = RecordingStore::default();
        send(&mut store, &event("FileOpening", None, Some("5440/first.flv")), at(0));
        assert!(store.sessions[0].id.starts_with("bililive:room:5440:day:"));
        let opened = send(
            &mut store,
            &event("FileOpening", Some("s-real"), Some("5440/second.flv")),
            at(1),
        );
        assert_eq!(opened.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].id, "bililive:room:5440:session:s-real");
        assert_eq!(store.attempts.len(), 1);
        assert_eq!(store.attempts[0].session_id, store.sessions[0].id);
        assert_eq!(store.media_files.len(), 2);
        assert!(
            store
                .media_files
                .iter()
                .all(|media| media.session_id == store.sessions[0].id)
        );
        assert_eq!(store.sessions[0].media_files.len(), 2);
        assert!(store.validate().is_empty());

        for (path, size) in [("5440/first.flv", 111u64), ("5440/second.flv", 222u64)] {
            let mut close = event("FileClosed", Some("s-real"), Some(path));
            close.file_size = Some(size);
            close.occurred_at = None;
            send(&mut store, &close, at(2));
        }
        send(&mut store, &event("SessionEnded", Some("s-real"), None), at(3));
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.sessions[0].end_reason, Some(LiveEndReason::Offline));
        assert_eq!(
            store
                .media_files
                .iter()
                .filter(|media| media.state == MediaFileState::Closed)
                .count(),
            2
        );
        assert!(store.validate().is_empty());

        // An end event with an explicit id binds an active id-less session too.
        let mut store = RecordingStore::default();
        send(&mut store, &event("FileOpening", None, Some("5440/bind-end.flv")), at(0));
        let mut close = event("FileClosed", None, Some("5440/bind-end.flv"));
        close.file_size = Some(5);
        close.occurred_at = None;
        send(&mut store, &close, at(1));
        assert_eq!(store.sessions[0].state, LiveSessionState::Live);
        let ended = send(&mut store, &event("SessionEnded", Some("end-real"), None), at(2));
        assert_eq!(ended.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].id, "bililive:room:5440:session:end-real");
        assert_eq!(store.sessions[0].state, LiveSessionState::Ended);
        assert_eq!(store.attempts[0].session_id, "bililive:room:5440:session:end-real");
        assert_eq!(store.media_files[0].session_id, "bililive:room:5440:session:end-real");
        assert_eq!(store.attempts[0].state, AttemptState::Completed);
        assert!(store.validate().is_empty());
    }

    #[test]
    fn late_close_for_a_replaced_session_does_not_attach_to_the_new_session() {
        let mut store = RecordingStore::default();
        send(&mut store, &event("SessionStarted", Some("s1"), None), at(0));
        send(
            &mut store,
            &event("FileOpening", Some("s1"), Some("5440/s1.flv")),
            at(1),
        );
        // SessionEnded before the final close: s1 waits in Ending.
        send(&mut store, &event("SessionEnded", Some("s1"), None), at(2));
        assert_eq!(store.sessions[0].state, LiveSessionState::Ending);

        // A new explicit session starts while s1 still has an open file: s1
        // is closed as Replaced and its unfinished attempt interrupted, but
        // the open media remains closable for the late FileClosed.
        send(&mut store, &event("SessionStarted", Some("s2"), None), at(3));
        let s1 = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s1")
            .unwrap();
        assert_eq!(s1.state, LiveSessionState::Ended);
        assert_eq!(s1.end_reason, Some(LiveEndReason::Replaced));
        assert_eq!(s1.ended_at, Some(at(3)));
        let s1_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == s1.id)
            .unwrap();
        assert_eq!(s1_attempt.state, AttemptState::Failed);
        assert_eq!(s1_attempt.end_cause, Some(AttemptEndCause::Interrupted));
        assert_eq!(s1_attempt.ended_at, Some(at(3)));
        let s1_media = store
            .media_files
            .iter()
            .find(|media| media.session_id == s1.id)
            .unwrap();
        assert_eq!(s1_media.state, MediaFileState::Opening);

        // The new session records and closes its own file while still Live.
        send(
            &mut store,
            &event("FileOpening", Some("s2"), Some("5440/s2.flv")),
            at(4),
        );
        let mut close_s2 = event("FileClosed", Some("s2"), Some("5440/s2.flv"));
        close_s2.file_size = Some(700);
        close_s2.occurred_at = None;
        send(&mut store, &close_s2, at(5));
        let s2_id = "bililive:room:5440:session:s2";
        assert_eq!(
            store
                .sessions
                .iter()
                .filter(|session| session.state != LiveSessionState::Ended)
                .count(),
            1
        );
        assert_eq!(
            store
                .sessions
                .iter()
                .find(|session| session.id == s2_id)
                .unwrap()
                .state,
            LiveSessionState::Live
        );
        assert_eq!(
            store
                .attempts
                .iter()
                .find(|attempt| attempt.session_id == s2_id)
                .unwrap()
                .state,
            AttemptState::Running
        );

        // The late close for s1 must land on s1's own media, not on s2.
        let mut late_close_s1 = event("FileClosed", Some("s1"), Some("5440/s1.flv"));
        late_close_s1.file_size = Some(500);
        late_close_s1.occurred_at = None;
        let late = send(&mut store, &late_close_s1, at(6));
        assert_eq!(late.disposition, BililiveEventDisposition::Applied);
        assert_eq!(store.sessions.len(), 2);
        assert_eq!(store.attempts.len(), 2);
        assert_eq!(store.media_files.len(), 2);
        let s1 = store
            .sessions
            .iter()
            .find(|session| session.id == "bililive:room:5440:session:s1")
            .unwrap();
        let s2 = store
            .sessions
            .iter()
            .find(|session| session.id == s2_id)
            .unwrap();
        assert_eq!(s1.state, LiveSessionState::Ended);
        assert_eq!(s1.end_reason, Some(LiveEndReason::Replaced));
        assert_eq!(s1.ended_at, Some(at(3)), "late close must not rewrite s1 history");
        let s1_attempt = store
            .attempts
            .iter()
            .find(|attempt| attempt.session_id == s1.id)
            .unwrap();
        assert_eq!(s1_attempt.state, AttemptState::Failed);
        assert_eq!(s1_attempt.end_cause, Some(AttemptEndCause::Interrupted));
        let s1_media = store
            .media_files
            .iter()
            .find(|media| media.session_id == s1.id)
            .unwrap();
        assert_eq!(s1_media.state, MediaFileState::Closed);
        assert_eq!(s1_media.size_bytes, 500);
        assert_eq!(s2.state, LiveSessionState::Live);
        assert_eq!(s2.media_files.len(), 1);
        let s2_media = store
            .media_files
            .iter()
            .find(|media| media.session_id == s2.id)
            .unwrap();
        assert_eq!(s2_media.relative_path, "5440/s2.flv");
        assert_eq!(s2_media.state, MediaFileState::Closed);
        assert_eq!(
            store
                .attempts
                .iter()
                .find(|attempt| attempt.session_id == s2.id)
                .unwrap()
                .state,
            AttemptState::Running
        );
        assert!(store.validate().is_empty());

        // A late/duplicate end for the replaced s1 must not end the live s2.
        let before = store.clone();
        let duplicate = send(&mut store, &event("SessionEnded", Some("s1"), None), at(6));
        assert_eq!(duplicate.disposition, BililiveEventDisposition::Duplicate);
        assert_eq!(store, before);
        assert_eq!(
            store
                .sessions
                .iter()
                .find(|session| session.id == s2_id)
                .unwrap()
                .state,
            LiveSessionState::Live
        );

        // Finally the new session ends normally.
        send(&mut store, &event("SessionEnded", Some("s2"), None), at(7));
        let s2 = store
            .sessions
            .iter()
            .find(|session| session.id == s2_id)
            .unwrap();
        assert_eq!(s2.state, LiveSessionState::Ended);
        assert_eq!(s2.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(
            store
                .attempts
                .iter()
                .find(|attempt| attempt.session_id == s2_id)
                .unwrap()
                .state,
            AttemptState::Completed
        );
        assert!(store.validate().is_empty());
    }
}
