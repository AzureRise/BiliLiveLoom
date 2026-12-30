//! Session-bound danmaku capture runtime (core wiring).
//!
//! One [`DanmakuLiveSession`] transport and one ordered
//! [`DanmakuSegmentActor`] exist per recording `LiveSession` while the
//! effective `danmaku_enabled` flag is on. The transport owns the WebSocket
//! (anonymous by default; an explicitly selected account's in-memory
//! credentials may be leased once at session start via
//! [`crate::recording_credentials`]) and never reconnects because a video
//! segment, attempt or engine fallback changed (R1).
//!
//! # One ordered dispatcher
//!
//! Every actor mutation is issued by exactly one dispatcher thread per
//! runtime. It owns the [`DanmakuSegmentActor`] and serializes:
//!
//! * **supervisor control commands** (`open`/`accept`/`session_end`), which
//!   are prioritized and delivered in send order;
//! * **transport rows**, which arrive through a bounded drop-oldest ring
//!   (`Ingress`: 8,192 events by default). When the ring is full the oldest
//!   row is dropped, the newest is kept, and the drop is counted in
//!   `DanmakuSessionCounters::dropped_transport_overflow_events` — memory is
//!   bounded even if the ordered actor is busy with disk I/O;
//! * periodic `tick(host_tick_ms())` so quiet rooms flush/`sync_data`, plus
//!   terminal-record drain and status/counter checkpointing.
//!
//! Control priority means a supervisor `open`/`accept` that is queued while
//! rows are waiting in the ring is applied before those not-yet-forwarded
//! rows; the rows then land in the new target/buffer with offsets clamped to
//! zero. Assignment is always by actor processing order and no row is ever
//! written twice or moved after it was written.
//!
//! # Supervisor contract
//!
//! The supervisor calls [`open_binding_for_video`] after the video `MediaFile`
//! row exists durably and [`close_binding_for_video`] when that video row is
//! closed (accepted) or failed (rejected/empty). Terminal XML records are
//! drained from the actor exactly once and applied to the store as
//! `DanmakuBinding`/XML `MediaFile` state plus the internal
//! [`LoomEvent::Danmaku`] event — distinct from the video-only
//! `recording.output.closed` WebHook event. [`stop_session`] stops the
//! transport, flushes already-accepted rows, closes remaining bindings, ends
//! the actor session, drains/persists terminal records and only then lets the
//! runtime be dropped.

use crate::backend::Inner;
use crate::events::{DanmakuFileClosed, LoomEvent};
use crate::recording::{
    self, DANMAKU_AUTH_DEGRADED_AUTH_FAILED, DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE,
    DanmakuAnchorQuality, DanmakuAuthMode, DanmakuAuthSnapshot, DanmakuBinding,
    DanmakuBindingState, DanmakuCaptureOptions, DanmakuKindCounts, DanmakuSessionCounters,
    DanmakuSessionState, DanmakuSessionStopReason, MediaFile, MediaFileKind, MediaFileOwner,
    MediaFileState,
};
use crate::recording_credentials::DanmakuCredentialLease;
use bililiveloom_danmaku::{
    CoordinatorError, DanmakuCaptureOptions as CrateCaptureOptions, DanmakuCredentials,
    DanmakuEvent, DanmakuLiveSession, DanmakuSegmentActor, KindCounts, LiveAuthDegradeReason,
    LiveAuthMode, LiveCredentialRefresher, LiveDisconnectReason, LiveSessionConfig,
    SegmentMediaProbe, SegmentOpen, SegmentOpened, SegmentXmlFailure, SegmentXmlRecord,
    SegmentXmlState, SessionCaptureOptions, SessionStats, SessionSummary, host_tick_ms,
    temp_xml_path_for, xml_path_for_video,
};
use chrono::{DateTime, TimeZone, Utc};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::thread;
use std::time::{Duration, Instant};

/// Dispatcher tick interval: actor timers (flush 1 s / 64 rows, sync ~10 s)
/// and transport/status checkpointing are driven from the dispatcher loop.
const TICK_INTERVAL: Duration = Duration::from_millis(250);
/// Checkpoint interval for stats-only store updates (state/connection changes
/// are persisted immediately).
const STATS_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(5);
/// Maximum transport rows forwarded to the actor before a barrier; keeps the
/// actor's own queue bounded by this batch even if disk I/O is slow.
const EVENT_BATCH: usize = 256;
/// Default bound of the transport→dispatcher handoff ring (rows). Matches the
/// crate's default pre-open buffer bound (R5).
const DEFAULT_INGRESS_MAX_EVENTS: usize = 8_192;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Supervisor control commands handled by the dispatcher (prioritized over
/// transport rows).
enum DispatchCommand {
    Open(SegmentOpen, SyncSender<Result<SegmentOpened, CoordinatorError>>),
    Accept {
        seq: u64,
        closed_tick_ms: u64,
        media: SegmentMediaProbe,
        reply: SyncSender<Result<(), CoordinatorError>>,
    },
    SessionEnd {
        end_tick_ms: u64,
        reply: SyncSender<Result<SessionSummary, CoordinatorError>>,
    },
    /// Flush transport rows enqueued before this barrier (sequence numbers
    /// below `target_seq`) into the actor, wait for the actor to apply them,
    /// then reply. Rows arriving later are not waited for, so a continuous
    /// producer can never make a barrier loop forever. Used by the stop
    /// sequence and tests.
    Barrier {
        target_seq: u64,
        reply: SyncSender<()>,
    },
    Stop(SyncSender<()>),
}

/// Bounded transport→dispatcher handoff ring (drop-oldest, counted).
struct Ingress {
    state: Mutex<IngressState>,
    wake: Condvar,
    dropped: AtomicU64,
    max_events: usize,
}

struct IngressState {
    /// `(enqueue sequence, event)`; sequence is strictly increasing for every
    /// accepted push so a barrier can target the rows present when it was sent.
    queue: VecDeque<(u64, DanmakuEvent)>,
    next_seq: u64,
    accepting: bool,
}

impl Ingress {
    fn new(max_events: usize) -> Self {
        Self {
            state: Mutex::new(IngressState {
                queue: VecDeque::new(),
                next_seq: 0,
                accepting: true,
            }),
            wake: Condvar::new(),
            dropped: AtomicU64::new(0),
            max_events: max_events.max(1),
        }
    }

    /// Non-blocking producer entry (transport sink). Never blocks on disk I/O;
    /// drops the oldest queued row when full and counts the drop.
    fn push(&self, event: DanmakuEvent) -> bool {
        let mut state = lock(&self.state);
        if !state.accepting {
            return false;
        }
        if state.queue.len() >= self.max_events {
            state.queue.pop_front();
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
        let seq = state.next_seq;
        state.next_seq = state.next_seq.saturating_add(1);
        state.queue.push_back((seq, event));
        drop(state);
        self.wake.notify_all();
        true
    }

    fn pop_batch(&self, max: usize) -> Vec<DanmakuEvent> {
        let mut state = lock(&self.state);
        let count = state.queue.len().min(max);
        state.queue.drain(..count).map(|(_, event)| event).collect()
    }

    /// Pop at most `max` rows whose enqueue sequence is below `target_seq`
    /// (rows accepted before the barrier was created). Rows after it stay in
    /// the ring, so the barrier always terminates under continuous traffic.
    fn pop_batch_until(&self, target_seq: u64, max: usize) -> Vec<DanmakuEvent> {
        let mut state = lock(&self.state);
        let mut out = Vec::new();
        while out.len() < max {
            match state.queue.front() {
                Some((seq, _)) if *seq < target_seq => {
                    if let Some((_, event)) = state.queue.pop_front() {
                        out.push(event);
                    }
                }
                _ => break,
            }
        }
        out
    }

    /// Sequence number the next accepted row will get; also the total number of
    /// rows accepted so far. A barrier snapshots this as its exclusive target.
    fn enqueued_total(&self) -> u64 {
        lock(&self.state).next_seq
    }

    fn pending(&self) -> usize {
        lock(&self.state).queue.len()
    }

    fn stop_accepting(&self) {
        lock(&self.state).accepting = false;
    }

    /// Wait until work (a control command wakes this condvar too) or timeout.
    fn wait_for_work(&self, timeout: Duration) {
        let state = lock(&self.state);
        if !state.queue.is_empty() {
            return;
        }
        let _ = self
            .wake
            .wait_timeout(state, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

/// Runtime state shared by the dispatcher thread and the supervisor.
pub(crate) struct DanmakuRuntime {
    pub live_session_id: String,
    pub danmaku_session_id: String,
    pub room_id: u32,
    /// Frozen for the whole LiveSession (R11).
    pub options: SessionCaptureOptions,
    control_tx: Mutex<Sender<DispatchCommand>>,
    ingress: Arc<Ingress>,
    transport: Mutex<Option<DanmakuLiveSession>>,
    dispatch: Mutex<Option<thread::JoinHandle<()>>>,
    next_ordinal: AtomicU32,
    /// Serializes binding allocation + open between supervisor paths.
    open_lock: Mutex<()>,
    stop_flag: AtomicBool,
    actor_failure: Mutex<Option<String>>,
    last_persist: Mutex<LastPersist>,
    /// Terminal XML records already drained from the actor whose store update
    /// failed (for example a transient save/validation error). They now live in
    /// the backend-level queue (`Inner::pending_terminal_records`) so they
    /// survive this runtime's removal by `stop_session`; retried by dispatcher
    /// passes, finish/stop paths and the supervisor tick. Never silently lost
    /// or turned into a generic failure while the queue has capacity.
    ///
    /// Binding ids that have a durable binding row + XML media row but whose
    /// actor `SegmentOpen` is still deferred (the Off/single-file file did not
    /// exist yet when the attempt was recorded, so no honest anchor was
    /// available). The anchor is fixed and the actor opened at file creation /
    /// first non-empty bytes, or by close/finish before accepting.
    unopened: Mutex<HashSet<String>>,
}

#[derive(Default)]
struct LastPersist {
    state: DanmakuSessionState,
    stop_reason: Option<DanmakuSessionStopReason>,
    last_error: Option<String>,
    connections: u32,
    reconnect_count: u32,
    stats: Option<DanmakuSessionCounters>,
    /// Last auth mode mirrored from the crate status (or requested by a
    /// core-side transition such as a start failure). `None` before the first.
    auth_mode: Option<DanmakuAuthMode>,
    at: Option<Instant>,
}

/// Frozen content switches for a new LiveSession: the resolved
/// `EffectiveConfig` danmaku fields (room overrides inherit the global
/// `Settings.recorder_danmaku_*` values), gated by the room's effective
/// `danmaku_enabled` flag. Returns `None` when capture is disabled.
pub(crate) fn capture_options_for_room(
    inner: &Arc<Inner>,
    room_id: u32,
) -> Option<DanmakuCaptureOptions> {
    let settings = lock(&inner.settings).clone();
    let overrides = inner.recording_room_overrides(room_id);
    let effective = recording::EffectiveConfig::resolve(&settings, &overrides).ok()?;
    if !effective.danmaku_enabled.value {
        return None;
    }
    Some(DanmakuCaptureOptions {
        gift: effective.danmaku_gift.value,
        super_chat: effective.danmaku_superchat.value,
        guard: effective.danmaku_guard.value,
        room_changes: effective.danmaku_room_change.value,
        server_timestamp: effective.danmaku_server_timestamp.value,
        raw: effective.danmaku_raw.value,
    })
}

fn crate_options(options: &DanmakuCaptureOptions) -> CrateCaptureOptions {
    CrateCaptureOptions {
        gift: options.gift,
        super_chat: options.super_chat,
        guard: options.guard,
        room_changes: options.room_changes,
        server_timestamp: options.server_timestamp,
        raw: options.raw,
    }
}

fn map_kind_counts(counts: &KindCounts) -> DanmakuKindCounts {
    DanmakuKindCounts {
        chat: counts.chat,
        gift: counts.gift,
        super_chat: counts.super_chat,
        guard: counts.guard,
        room_change: counts.room_change,
    }
}

fn map_stats(stats: &SessionStats) -> DanmakuSessionCounters {
    DanmakuSessionCounters {
        last_received_unix_ms: stats.last_received_unix_ms,
        events_received: stats.events_received,
        accepted: stats.accepted,
        duplicates_suppressed: stats.duplicates_suppressed,
        filtered_disabled_kind: stats.filtered_disabled_kind,
        ignored_non_recordable: stats.ignored_non_recordable,
        by_kind: map_kind_counts(&stats.by_kind),
        written_total: stats.written_total,
        bytes_written: stats.bytes_written,
        sealed_segments: stats.sealed_segments,
        failed_segments: stats.failed_segments,
        buffered_rows: stats.buffered_rows,
        pending_rows: stats.pending_rows,
        dropped_buffer_overflow_rows: stats.dropped_buffer_overflow_rows,
        dropped_unassigned_at_end_rows: stats.dropped_unassigned_at_end_rows,
        dropped_rejected_segment_rows: stats.dropped_rejected_segment_rows,
        dropped_empty_segment_rows: stats.dropped_empty_segment_rows,
        dropped_writer_failed_rows: stats.dropped_writer_failed_rows,
        dropped_session_end_rows: stats.dropped_session_end_rows,
        dropped_transport_overflow_events: 0,
    }
}

fn record_failure_text(failure: Option<&SegmentXmlFailure>) -> String {
    match failure {
        Some(SegmentXmlFailure::Rejected { reason }) => {
            format!("分段被拒绝，未生成弹幕 XML：{reason}")
        }
        Some(SegmentXmlFailure::EmptyMedia) => {
            "视频分段为空或无媒体，未生成弹幕 XML".to_string()
        }
        Some(SegmentXmlFailure::FinalXmlExists) => {
            "最终弹幕 XML 已存在，未覆盖".to_string()
        }
        Some(SegmentXmlFailure::Writer { message }) => {
            format!("写入弹幕 XML 失败：{message}")
        }
        Some(SegmentXmlFailure::Seal { message }) => {
            format!("封存弹幕 XML 失败：{message}")
        }
        Some(SegmentXmlFailure::SessionEnded) => {
            "弹幕会话结束时该分段仍未关闭，未生成弹幕 XML".to_string()
        }
        None => "弹幕 XML 未生成（未知失败）".to_string(),
    }
}

/// Fixed, non-secret category persisted in `DanmakuSession.last_error` for a
/// transport error.
///
/// A `LiveDisconnectReason` may carry a server-controlled message (for example
/// the `message` field of a `getDanmuInfo` error body). A malicious or
/// compromised API could reflect the `Cookie` header in that text, so the
/// persisted row never stores it verbatim: only a fixed category, plus the
/// numeric auth code (which is not free-form text), is kept. Full diagnostics
/// stay in-memory/console error state, never in the recording store.
fn persisted_transport_error(error: &LiveDisconnectReason) -> String {
    match error {
        LiveDisconnectReason::Connection(_) => "connection_error".to_string(),
        LiveDisconnectReason::Token(_) => "token_error".to_string(),
        LiveDisconnectReason::AuthRejected { code } => format!("auth_rejected:{code}"),
        LiveDisconnectReason::Protocol(_) => "protocol_error".to_string(),
        LiveDisconnectReason::UpstreamClosed => "upstream_closed".to_string(),
        LiveDisconnectReason::IdleTimeout => "idle_timeout".to_string(),
        LiveDisconnectReason::Internal(_) => "internal_error".to_string(),
    }
}

/// Map the crate's fixed degrade reason onto the fixed code persisted in
/// `DanmakuSession.auth_degraded_reason`. A re-lease/refresh failure is
/// `credential_unavailable`; a token-fetch failure or server auth rejection is
/// `auth_failed`. A missing crate reason keeps the historical `auth_failed`
/// fallback. Only these fixed constants are ever persisted.
fn persisted_auth_degrade_reason(reason: Option<LiveAuthDegradeReason>) -> &'static str {
    match reason {
        Some(LiveAuthDegradeReason::CredentialUnavailable) => {
            DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE
        }
        Some(LiveAuthDegradeReason::TokenFetchFailed)
        | Some(LiveAuthDegradeReason::AuthRejected)
        | None => DANMAKU_AUTH_DEGRADED_AUTH_FAILED,
    }
}

fn unix_ms_to_datetime(ms: i64) -> Option<DateTime<Utc>> {
    Utc.timestamp_millis_opt(ms).single()
}

fn file_created_unix_ms(path: &Path) -> Option<i64> {
    std::fs::metadata(path)
        .ok()
        .and_then(|meta| meta.created().ok())
        .map(|created| DateTime::<Utc>::from(created).timestamp_millis())
        .filter(|ms| *ms > 0)
}

impl DanmakuRuntime {
    fn send_control(&self, command: DispatchCommand) -> Result<(), CoordinatorError> {
        let sender = lock(&self.control_tx);
        sender
            .send(command)
            .map_err(|_| CoordinatorError::ActorStopped)?;
        // Wake the dispatcher when it is waiting on the ingress condvar.
        self.ingress.wake.notify_all();
        Ok(())
    }

    fn request_open(&self, open: SegmentOpen) -> Result<SegmentOpened, CoordinatorError> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send_control(DispatchCommand::Open(open, reply))?;
        response.recv().map_err(|_| CoordinatorError::ActorStopped)?
    }

    fn request_accept(
        &self,
        seq: u64,
        closed_tick_ms: u64,
        media: SegmentMediaProbe,
    ) -> Result<(), CoordinatorError> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send_control(DispatchCommand::Accept {
            seq,
            closed_tick_ms,
            media,
            reply,
        })?;
        response.recv().map_err(|_| CoordinatorError::ActorStopped)?
    }

    fn request_session_end(&self, end_tick_ms: u64) -> Result<SessionSummary, CoordinatorError> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send_control(DispatchCommand::SessionEnd {
            end_tick_ms,
            reply,
        })?;
        response
            .recv()
            .map_err(|_| CoordinatorError::ActorStopped)?
    }

    fn request_barrier(&self) -> Result<(), CoordinatorError> {
        let (reply, response) = mpsc::sync_channel(1);
        // Snapshot the sequence target before sending: exactly the rows
        // accepted before this barrier must be flushed before it replies.
        let target_seq = self.ingress.enqueued_total();
        self.send_control(DispatchCommand::Barrier { target_seq, reply })?;
        response.recv().map_err(|_| CoordinatorError::ActorStopped)
    }

    /// Record an actor/transport failure once (visible through `state_error`
    /// and the session `last_error`).
    fn note_actor_failure(&self, inner: &Arc<Inner>, message: String) {
        let mut slot = lock(&self.actor_failure);
        if slot.is_some() {
            return;
        }
        *slot = Some(message.clone());
        drop(slot);
        inner.note_error(format!("直播间 {}：{message}", self.room_id));
    }

    fn stats_from(&self, stats: &SessionStats) -> DanmakuSessionCounters {
        let mut mapped = map_stats(stats);
        mapped.dropped_transport_overflow_events =
            self.ingress.dropped.load(Ordering::SeqCst);
        mapped
    }

    /// Refresh the persisted `DanmakuSession` health/counters from the
    /// transport status and the actor's checkpointed counters.
    fn refresh_transport(self: &Arc<Self>, inner: &Arc<Inner>, force: bool) {
        let status = {
            let guard = lock(&self.transport);
            guard.as_ref().map(|transport| transport.status())
        };
        let Some(status) = status else {
            return;
        };
        let state = match status.state {
            bililiveloom_danmaku::LiveSessionState::Connecting => DanmakuSessionState::Connecting,
            bililiveloom_danmaku::LiveSessionState::Connected => DanmakuSessionState::Receiving,
            bililiveloom_danmaku::LiveSessionState::Reconnecting => DanmakuSessionState::Reconnecting,
            bililiveloom_danmaku::LiveSessionState::Stopped => DanmakuSessionState::Stopped,
        };
        // Only the fixed category is persisted; see `persisted_transport_error`.
        let last_error = status
            .last_error
            .as_ref()
            .map(persisted_transport_error);
        let degrade_reason = persisted_auth_degrade_reason(status.auth_degrade_reason);
        let reported_auth = match status.auth_mode {
            LiveAuthMode::Anonymous => DanmakuAuthMode::Anonymous,
            LiveAuthMode::Authenticated => DanmakuAuthMode::Authenticated,
            LiveAuthMode::Degraded => DanmakuAuthMode::Degraded,
        };
        // A transport that ended by itself stopped because retries were
        // exhausted (or the worker panicked); the explicit stop path sets its
        // own reason directly.
        let stop_reason = if state == DanmakuSessionState::Stopped {
            Some(if last_error.is_some() {
                DanmakuSessionStopReason::TransportExhausted
            } else {
                DanmakuSessionStopReason::SessionEnded
            })
        } else {
            None
        };
        self.persist_session(
            inner,
            state,
            stop_reason,
            last_error,
            status.stats.successful_connections,
            status.stats.reconnects,
            None,
            Some(reported_auth),
            Some(degrade_reason),
            force,
        );
    }

    /// Merge a crate-reported auth mode into the persisted row.
    ///
    /// `Degraded` is sticky for the whole `DanmakuSession`: a core-side load
    /// failure starts the row as degraded while the crate (correctly) reports
    /// the anonymous transport it actually runs, and that must never hide the
    /// degrade. A crate-side degrade likewise never returns to authenticated.
    fn merge_auth_mode(persisted: DanmakuAuthMode, reported: DanmakuAuthMode) -> DanmakuAuthMode {
        match (persisted, reported) {
            (DanmakuAuthMode::Degraded, _) | (_, DanmakuAuthMode::Degraded) => {
                DanmakuAuthMode::Degraded
            }
            (_, reported) => reported,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_session(
        &self,
        inner: &Arc<Inner>,
        state: DanmakuSessionState,
        stop_reason: Option<DanmakuSessionStopReason>,
        last_error: Option<String>,
        connections: u32,
        reconnect_count: u32,
        stats: Option<DanmakuSessionCounters>,
        auth_mode: Option<DanmakuAuthMode>,
        auth_degraded_reason: Option<&'static str>,
        force: bool,
    ) {
        let mut last = lock(&self.last_persist);
        let persisted_error = last_error.clone();
        let auth_changed = auth_mode.is_some_and(|mode| last.auth_mode != Some(mode));
        let critical = state != last.state
            || stop_reason != last.stop_reason
            || last_error != last.last_error
            || connections != last.connections
            || reconnect_count != last.reconnect_count
            || auth_changed;
        let stats_changed = stats.is_some() && stats != last.stats;
        let due = last
            .at
            .map(|at| at.elapsed() >= STATS_CHECKPOINT_INTERVAL)
            .unwrap_or(true);
        if !force && !critical && !(stats_changed && due) {
            return;
        }
        let stamp = Utc::now();
        let mut guard = lock(&inner.recording_store);
        let Some(store) = guard.as_mut() else {
            return;
        };
        let mut next = store.clone();
        let Some(session) = next
            .danmaku_sessions
            .iter_mut()
            .find(|session| session.id == self.danmaku_session_id)
        else {
            return;
        };
        if state != session.state {
            session.state = state;
        }
        if let Some(reason) = stop_reason {
            if session.stop_reason.is_none() {
                session.stop_reason = Some(reason);
            }
            session.ended_at.get_or_insert(stamp);
        }
        if let Some(error) = last_error {
            session.last_error = Some(error);
        }
        if let Some(reported) = auth_mode {
            apply_reported_auth(session, reported, auth_degraded_reason);
        }
        session.connections = session.connections.max(connections);
        session.reconnect_count = session.reconnect_count.max(reconnect_count);
        if let Some(stats) = &stats {
            session.stats = stats.clone();
        }
        let changed = store
            .danmaku_sessions
            .iter()
            .find(|session| session.id == self.danmaku_session_id)
            .is_none_or(|original| original != session);
        if !changed {
            last.at = Some(Instant::now());
            last.auth_mode = auth_mode.or(last.auth_mode);
            return;
        }
        if let Err(err) = next.save(&inner.data_dir) {
            drop(guard);
            drop(last);
            inner.note_error(format!("保存弹幕会话状态失败：{err}"));
            return;
        }
        *store = next;
        drop(guard);
        *last = LastPersist {
            state,
            stop_reason,
            last_error: persisted_error,
            connections,
            reconnect_count,
            stats,
            auth_mode: auth_mode.or(last.auth_mode),
            at: Some(Instant::now()),
        };
        drop(last);
        inner.bump();
    }
}

/// Apply one crate-reported auth mode to a persisted `DanmakuSession` row.
///
/// `Degraded` is sticky and never overwritten by `Anonymous`/`Authenticated`.
/// When the row first becomes `Degraded`, the fixed reason is recorded and
/// never cleared: a core-side start-time failure already stored
/// `credential_unavailable`, a crate-side re-lease failure maps to
/// `credential_unavailable`, and a token-fetch/auth failure (or a missing
/// reason) maps to `auth_failed`. Used by both the periodic status refresh and
/// `stop_session`'s final merge.
fn apply_reported_auth(
    session: &mut crate::recording::DanmakuSession,
    reported: DanmakuAuthMode,
    degrade_reason: Option<&'static str>,
) {
    let merged = DanmakuRuntime::merge_auth_mode(session.auth, reported);
    if merged != session.auth {
        session.auth = merged;
    }
    if merged == DanmakuAuthMode::Degraded && session.auth_degraded_reason.is_none() {
        session.auth_degraded_reason = Some(
            degrade_reason
                .unwrap_or(DANMAKU_AUTH_DEGRADED_AUTH_FAILED)
                .to_string(),
        );
    }
}

/// Look up the live runtime for a LiveSession.
fn runtime_for_session(inner: &Arc<Inner>, live_session_id: &str) -> Option<Arc<DanmakuRuntime>> {
    lock(&inner.danmaku_runtimes)
        .get(live_session_id)
        .cloned()
}

/// Start the session-bound danmaku runtime after the LiveSession and its
/// `DanmakuSession` row were committed. A transport start failure is visible
/// (state `Stopped`, error recorded) but the dispatcher/actor stay alive so
/// later accepted segments still receive empty (flag-carrying) XML files.
pub(crate) fn start_session(
    inner: &Arc<Inner>,
    live_session_id: &str,
    danmaku_session_id: &str,
    room_id: u32,
    content: DanmakuCaptureOptions,
    lease: DanmakuCredentialLease,
) {
    let options = SessionCaptureOptions::new(room_id as u64, live_session_id, crate_options(&content));
    #[cfg(test)]
    let forced_spawn_failure = inner.fail_danmaku_actor_spawn.load(Ordering::SeqCst);
    #[cfg(not(test))]
    let forced_spawn_failure = false;
    let actor_result = if forced_spawn_failure {
        Err("测试注入：无法启动弹幕分段线程".to_string())
    } else {
        DanmakuSegmentActor::spawn(options.clone()).map_err(|err| err.to_string())
    };
    let actor = match actor_result {
        Ok(actor) => Arc::new(actor),
        Err(err) => {
            let message = format!("无法启动弹幕分段线程：{err}");
            // M4: without an actor there is no runtime and no segment can ever
            // get a binding. Leaving the LiveSession linked to a stopped
            // DanmakuSession would make every later Completed attempt fail the
            // H4 validation (a video without a binding). Convert the session to
            // a non-danmaku one instead: unlink it and drop the empty
            // DanmakuSession row, so the recording behaves like danmaku-off and
            // can complete without XML.
            convert_session_to_non_danmaku(
                inner,
                live_session_id,
                danmaku_session_id,
                &message,
            );
            inner.note_error(format!("直播间 {room_id}：{message}"));
            return;
        }
    };
    let (control_tx, control_rx) = mpsc::channel();
    let runtime = Arc::new(DanmakuRuntime {
        live_session_id: live_session_id.to_string(),
        danmaku_session_id: danmaku_session_id.to_string(),
        room_id,
        options,
        control_tx: Mutex::new(control_tx),
        ingress: Arc::new(Ingress::new(DEFAULT_INGRESS_MAX_EVENTS)),
        transport: Mutex::new(None),
        dispatch: Mutex::new(None),
        next_ordinal: AtomicU32::new(0),
        open_lock: Mutex::new(()),
        stop_flag: AtomicBool::new(false),
        actor_failure: Mutex::new(None),
        last_persist: Mutex::new(LastPersist::default()),
        unopened: Mutex::new(HashSet::new()),
    });
    // The dispatcher is the only thread that mutates the actor.
    let weak_inner = Arc::downgrade(inner);
    let dispatcher_runtime = Arc::clone(&runtime);
    let handle = thread::Builder::new()
        .name(format!("blt-danmaku-dispatch-{room_id}"))
        .spawn(move || dispatch_loop(dispatcher_runtime, weak_inner, control_rx, actor))
        .ok();
    *lock(&runtime.dispatch) = handle;
    lock(&inner.danmaku_runtimes).insert(live_session_id.to_string(), Arc::clone(&runtime));
    // The credentials (if any) move into the transport configuration here.
    // Nothing else keeps a copy: no cache, no store, no snapshot.
    let (credentials, auth) = lease.into_parts();
    // A per-attempt re-lease hook exists only for an Authenticated lease. It
    // captures the frozen app account id and the initial uid (non-secret) plus
    // a Weak<Inner>; the cookie stays in the transport.
    let refresher = credential_refresher_for(inner, credentials.as_ref(), &auth);
    if let Err(err) = start_transport(&runtime, credentials, refresher) {
        let message = format!("弹幕连接未能启动：{err}");
        runtime.persist_session(
            inner,
            DanmakuSessionState::Stopped,
            Some(DanmakuSessionStopReason::StartFailed),
            Some(message.clone()),
            0,
            0,
            None,
            None,
            None,
            true,
        );
        inner.note_error(format!("直播间 {room_id}：{message}"));
    }
    inner.bump();
}

/// Build the per-attempt credential refresher for an Authenticated lease.
///
/// The closure captures only the frozen application-side account id and the
/// initial lease's uid (both non-secret) plus a `Weak<Inner>` (no reference
/// cycle). At each connection attempt (on the transport worker, at most once
/// per attempt) it re-resolves the same account against the current account
/// metadata and biliup's credential file (`$BILIUP_CONFIG_DIR`/OS config) and
/// returns fresh credentials only when the lease is still `Authenticated` for
/// the same uid. A deleted, expired or ineligible account, a provider failure
/// or a UID change yields `None` (the crate fail-closes and degrades). No
/// settings/store persistence and no network I/O happen in the closure: the
/// metadata is copied transiently and at most one bounded local file is read.
/// Anonymous or degraded-at-start leases get no refresher.
fn credential_refresher_source(
    credentials: Option<&DanmakuCredentials>,
    auth: &DanmakuAuthSnapshot,
) -> Option<(String, u64)> {
    let initial_uid = credentials?.uid();
    if auth.mode != DanmakuAuthMode::Authenticated {
        return None;
    }
    let account_id = auth.account_id.clone()?;
    if account_id.trim().is_empty() {
        return None;
    }
    Some((account_id, initial_uid))
}

/// Build the refresher closure from the non-secret source selected by
/// [`credential_refresher_source`]. Holds only a `Weak<Inner>` (no cycle); a
/// dropped backend makes the next refresh return `None` (unavailable).
fn credential_refresher_for(
    inner: &Arc<Inner>,
    credentials: Option<&DanmakuCredentials>,
    auth: &DanmakuAuthSnapshot,
) -> Option<LiveCredentialRefresher> {
    let (account_id, initial_uid) = credential_refresher_source(credentials, auth)?;
    let weak_inner = Arc::downgrade(inner);
    Some(LiveCredentialRefresher::new(move || {
        let inner = weak_inner.upgrade()?;
        let accounts = lock(&inner.accounts).accounts.clone();
        let provider = crate::recording_credentials::BiliupAccountFileProvider::from_env().ok();
        let provider: Option<&dyn crate::recording_credentials::RecordingCredentialProvider> =
            provider.as_ref().map(|provider| {
                provider as &dyn crate::recording_credentials::RecordingCredentialProvider
            });
        crate::recording_credentials::refresh_danmaku_credentials(
            &account_id,
            initial_uid,
            &accounts,
            provider,
        )
    }))
}

/// Build the transport configuration for one LiveSession.
///
/// Credentials are attached only when the explicitly selected account produced
/// a usable in-memory lease at session start. The one-time anonymous fallback
/// is always enabled and not configurable; caller-supplied identities are
/// never used on this path. A refresher is attached only for an Authenticated
/// lease with a non-empty account id.
fn transport_config(
    options: &SessionCaptureOptions,
    credentials: Option<DanmakuCredentials>,
    credential_refresher: Option<LiveCredentialRefresher>,
) -> LiveSessionConfig {
    let mut config = LiveSessionConfig::new(options.clone()).with_anonymous_fallback(true);
    if let Some(refresher) = credential_refresher {
        config = config.with_credential_refresher(refresher);
    }
    match credentials {
        Some(credentials) => config.with_credentials(credentials),
        None => config,
    }
}

/// Start the real WebSocket transport. In unit tests of this crate the
/// transport is deliberately not started, so supervisor tests stay offline and
/// deterministic; the crate's own mock-transport tests cover the real
/// transport-to-actor bridge. The sink only pushes into the bounded ingress
/// ring (never blocks on disk I/O).
fn start_transport(
    runtime: &Arc<DanmakuRuntime>,
    credentials: Option<DanmakuCredentials>,
    credential_refresher: Option<LiveCredentialRefresher>,
) -> Result<(), String> {
    #[cfg(test)]
    {
        let _ = (runtime, credentials, credential_refresher);
        Ok(())
    }
    #[cfg(not(test))]
    {
        let ingress = Arc::clone(&runtime.ingress);
        let config = transport_config(&runtime.options, credentials, credential_refresher);
        let transport = DanmakuLiveSession::start(config, move |event| {
            let _ = ingress.push(event);
        })
        .map_err(|err| err.to_string())?;
        *lock(&runtime.transport) = Some(transport);
        Ok(())
    }
}

/// The single ordered dispatcher loop. It is the only caller of actor
/// mutations: prioritized control commands first, then a bounded batch of
/// transport rows (one barrier per batch), then tick/drain/status, then wait
/// for new work or the next tick.
fn dispatch_loop(
    runtime: Arc<DanmakuRuntime>,
    inner_weak: Weak<Inner>,
    control_rx: Receiver<DispatchCommand>,
    actor: Arc<DanmakuSegmentActor>,
) {
    'outer: loop {
        let Some(inner) = inner_weak.upgrade() else {
            return;
        };
        // 1. Supervisor control commands have priority and are applied in
        //    send order before any not-yet-forwarded transport row.
        loop {
            match control_rx.try_recv() {
                Ok(command) => match handle_control(&runtime, &inner, &actor, command) {
                    ControlOutcome::Continue => {}
                    ControlOutcome::Stop => break 'outer,
                },
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        // 2. Forward at most one bounded batch of transport rows, then wait
        //    for the actor to apply them. The ring bounds memory while the
        //    actor is busy; overflow rows are counted.
        let batch = runtime.ingress.pop_batch(EVENT_BATCH);
        if !batch.is_empty() {
            let batch_len = batch.len();
            let mut delivered = 0usize;
            let mut failure = None;
            for event in batch {
                match actor.enqueue_event(event) {
                    Ok(()) => delivered += 1,
                    Err(err) => {
                        failure = Some(format!("弹幕队列已停止：{err}"));
                        break;
                    }
                }
            }
            if let Some(message) = failure {
                // The event whose enqueue failed and every event after it were
                // never delivered: count them together with the ring remainder.
                count_dropped_rows(&runtime, batch_len - delivered);
                count_dropped_rows(
                    &runtime,
                    runtime.ingress.pop_batch(usize::MAX).len(),
                );
                runtime.note_actor_failure(&inner, message);
            } else if let Err(err) = actor.barrier() {
                // The batch was enqueued but never acknowledged; once the actor
                // is gone those rows cannot be applied. Count them too.
                count_dropped_rows(&runtime, batch_len);
                count_dropped_rows(
                    &runtime,
                    runtime.ingress.pop_batch(usize::MAX).len(),
                );
                runtime.note_actor_failure(&inner, format!("弹幕线程已停止：{err}"));
            }
            runtime.drain_actor_records(&inner, &actor);
        }
        // 3. Timers (flush/sync) and checkpointing/status.
        if let Err(err) = actor.tick(host_tick_ms()) {
            runtime.note_actor_failure(&inner, format!("弹幕线程已停止：{err}"));
        }
        runtime.drain_actor_records(&inner, &actor);
        runtime.refresh_transport(&inner, false);
        // 4. Sleep until a control command/row arrives or the next tick.
        runtime.ingress.wait_for_work(TICK_INTERVAL);
    }
    // Actor is dropped only after the dispatcher exits, which happens after
    // `SessionEnd`/all terminal-record drains in the stop sequence.
    drop(actor);
}

enum ControlOutcome {
    Continue,
    Stop,
}

fn count_dropped_rows(runtime: &DanmakuRuntime, rows: usize) {
    if rows > 0 {
        runtime
            .ingress
            .dropped
            .fetch_add(rows as u64, Ordering::SeqCst);
    }
}

fn handle_control(
    runtime: &Arc<DanmakuRuntime>,
    inner: &Arc<Inner>,
    actor: &DanmakuSegmentActor,
    command: DispatchCommand,
) -> ControlOutcome {
    match command {
        DispatchCommand::Open(open, reply) => {
            let result = actor.open_segment(open);
            if result.is_err() && matches!(result, Err(CoordinatorError::ActorStopped)) {
                runtime.note_actor_failure(inner, "弹幕线程已停止".to_string());
            }
            runtime.drain_actor_records(inner, actor);
            let _ = reply.send(result);
            ControlOutcome::Continue
        }
        DispatchCommand::Accept {
            seq,
            closed_tick_ms,
            media,
            reply,
        } => {
            let result = actor.accept_segment(seq, closed_tick_ms, media);
            if matches!(result, Err(CoordinatorError::ActorStopped)) {
                runtime.note_actor_failure(inner, "弹幕线程已停止".to_string());
            }
            // Apply the terminal record before acknowledging so the caller
            // (completion barrier) observes the persisted Sealed/Failed state.
            runtime.drain_actor_records(inner, actor);
            let _ = reply.send(result);
            ControlOutcome::Continue
        }
        DispatchCommand::SessionEnd {
            end_tick_ms,
            reply,
        } => {
            let summary = actor.session_end(end_tick_ms);
            runtime.drain_actor_records(inner, actor);
            let _ = reply.send(summary);
            ControlOutcome::Continue
        }
        DispatchCommand::Barrier { target_seq, reply } => {
            // Flush only the rows accepted before this barrier (sequence below
            // `target_seq`). Rows arriving while we wait stay queued, so the
            // loop always terminates even under continuous transport traffic.
            let mut actor_dead = false;
            while !actor_dead {
                let batch = runtime.ingress.pop_batch_until(target_seq, EVENT_BATCH);
                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                let mut delivered = 0usize;
                let mut failure = None;
                for event in batch {
                    match actor.enqueue_event(event) {
                        Ok(()) => delivered += 1,
                        Err(err) => {
                            failure = Some(format!("弹幕队列已停止：{err}"));
                            break;
                        }
                    }
                }
                if let Some(message) = failure {
                    count_dropped_rows(runtime, batch_len - delivered);
                    count_dropped_rows(runtime, runtime.ingress.pop_batch(usize::MAX).len());
                    runtime.note_actor_failure(inner, message);
                    actor_dead = true;
                    break;
                }
                if let Err(err) = actor.barrier() {
                    count_dropped_rows(runtime, batch_len);
                    count_dropped_rows(runtime, runtime.ingress.pop_batch(usize::MAX).len());
                    runtime.note_actor_failure(inner, format!("弹幕线程已停止：{err}"));
                    actor_dead = true;
                    break;
                }
            }
            if !actor_dead {
                if let Err(err) = actor.barrier() {
                    runtime.note_actor_failure(inner, format!("弹幕线程已停止：{err}"));
                }
            }
            runtime.drain_actor_records(inner, actor);
            let _ = reply.send(());
            ControlOutcome::Continue
        }
        DispatchCommand::Stop(reply) => {
            runtime.drain_actor_records(inner, actor);
            let _ = reply.send(());
            ControlOutcome::Stop
        }
    }
}

impl DanmakuRuntime {
    /// Add one drained terminal record to the backend-level retry queue. The
    /// newest record for a binding replaces an older one; the queue is bounded
    /// and an overflow drops the oldest record with a visible error rather than
    /// growing without bound.
    fn push_pending_record(inner: &Arc<Inner>, pending: &mut Vec<SegmentXmlRecord>, record: SegmentXmlRecord) {
        if let Some(slot) = pending
            .iter_mut()
            .find(|existing| existing.binding_id == record.binding_id)
        {
            *slot = record;
            return;
        }
        if pending.len() >= MAX_PENDING_TERMINAL_RECORDS {
            let dropped = pending.remove(0);
            inner.note_error(format!(
                "弹幕终结记录待保存队列已满（{MAX_PENDING_TERMINAL_RECORDS}），丢弃最早的绑定 {} 的记录；请检查录制存储写入失败",
                dropped.binding_id
            ));
        }
        pending.push(record);
    }

    /// Drain terminal records (writer failures from events/ticks or
    /// seal/accept outcomes) and checkpoint the actor counters. Only called
    /// from the dispatcher thread.
    fn drain_actor_records(&self, inner: &Arc<Inner>, actor: &DanmakuSegmentActor) {
        let drained = match actor.drain_records() {
            Ok(records) => records,
            Err(err) => {
                self.note_actor_failure(inner, format!("弹幕线程已停止：{err}"));
                return;
            }
        };
        let stats = actor.stats().ok().map(|stats| self.stats_from(&stats));
        // The queue lives on the backend so records survive this runtime's
        // removal by `stop_session` and can be retried by the supervisor.
        let mut pending = lock(&inner.pending_terminal_records);
        for record in drained {
            Self::push_pending_record(inner, &mut pending, record);
        }
        if pending.is_empty() && stats.is_none() {
            return;
        }
        let records = pending.clone();
        // Keep the drained records until the store write succeeds; a later
        // dispatcher pass retries them (a known seal outcome is never lost to a
        // transient save failure).
        if apply_records(inner, &self.danmaku_session_id, &records, stats) {
            pending.clear();
        }
    }
}

/// Upper bound on drained terminal XML records waiting for a store write.
const MAX_PENDING_TERMINAL_RECORDS: usize = 512;

/// Retry every drained terminal XML record that is still waiting for a
/// successful store write. One bounded pass per call; records stay queued when
/// the store still rejects them. Called by the dispatcher, the finish/stop
/// paths and the supervisor tick. Returns true when nothing remains pending
/// (also true when there was nothing to do).
pub(crate) fn flush_pending_records(inner: &Arc<Inner>) -> bool {
    let mut pending = lock(&inner.pending_terminal_records);
    if pending.is_empty() {
        return true;
    }
    let records = pending.clone();
    if apply_records(inner, "", &records, None) {
        pending.clear();
        true
    } else {
        false
    }
}

/// Test seam: make the next `times` terminal-record store writes fail as if
/// the filesystem/validation rejected them. Used to exercise retry paths.
#[cfg(test)]
pub(crate) fn fail_next_record_applies(inner: &Arc<Inner>, times: usize) {
    inner.test_fail_record_applies.store(times, Ordering::SeqCst);
}

/// Test seam: make the next `times` binding-persistence writes fail as if the
/// store rejected them (exercises the pending-finish retry without a binding).
#[cfg(test)]
pub(crate) fn fail_next_binding_persists(inner: &Arc<Inner>, times: usize) {
    inner.test_fail_binding_persists.store(times, Ordering::SeqCst);
}

/// True when a drained terminal record for `binding_id` is waiting for a
/// successful store write. Callers must not overwrite such a binding with a
/// generic failure.
fn has_pending_terminal_record(inner: &Arc<Inner>, binding_id: &str) -> bool {
    lock(&inner.pending_terminal_records)
        .iter()
        .any(|record| record.binding_id == binding_id)
}

/// Mark one `DanmakuSession` row stopped when no live runtime exists for it
/// (actor/transport start failed or the runtime was already dropped).
fn mark_session_stopped(
    inner: &Arc<Inner>,
    live_session_id: &str,
    danmaku_session_id: &str,
    reason: DanmakuSessionStopReason,
    error: Option<String>,
) {
    let stamp = Utc::now();
    let mut guard = lock(&inner.recording_store);
    let Some(store) = guard.as_mut() else {
        return;
    };
    let mut next = store.clone();
    let Some(session) = next
        .danmaku_sessions
        .iter_mut()
        .find(|session| session.id == danmaku_session_id && session.session_id == live_session_id)
    else {
        return;
    };
    let mut changed = false;
    if !session.state.is_terminal() {
        session.state = DanmakuSessionState::Stopped;
        session.ended_at = Some(stamp);
        changed = true;
    }
    if session.stop_reason.is_none() {
        session.stop_reason = Some(reason);
        changed = true;
    }
    if let Some(error) = error {
        if session.last_error.as_deref() != Some(error.as_str()) {
            session.last_error = Some(error);
            changed = true;
        }
    }
    if !changed {
        return;
    }
    if let Err(err) = next.save(&inner.data_dir) {
        drop(guard);
        inner.note_error(format!("保存弹幕会话停止状态失败：{err}"));
        return;
    }
    *store = next;
    drop(guard);
    inner.bump();
}

/// Convert a LiveSession whose danmaku runtime could not be created into a
/// normal non-danmaku session (M4): unlink the `DanmakuSession` from the
/// LiveSession and remove its empty row in one store transaction. Any binding
/// would mean the actor did run, so that (unexpected) case only marks the row
/// stopped instead of destroying evidence.
pub(crate) fn convert_session_to_non_danmaku(
    inner: &Arc<Inner>,
    live_session_id: &str,
    danmaku_session_id: &str,
    message: &str,
) {
    let has_bindings = lock(&inner.recording_store).as_ref().is_some_and(|store| {
        store
            .danmaku_bindings
            .iter()
            .any(|binding| binding.danmaku_session_id == danmaku_session_id)
    });
    if has_bindings {
        mark_session_stopped(
            inner,
            live_session_id,
            danmaku_session_id,
            DanmakuSessionStopReason::WriterFailed,
            Some(message.to_string()),
        );
        return;
    }
    let mut guard = lock(&inner.recording_store);
    let Some(store) = guard.as_mut() else {
        return;
    };
    let mut next = store.clone();
    next.danmaku_sessions
        .retain(|session| session.id != danmaku_session_id);
    if let Some(session) = next
        .sessions
        .iter_mut()
        .find(|session| session.id == live_session_id)
    {
        if session.danmaku_session.as_deref() == Some(danmaku_session_id) {
            session.danmaku_session = None;
        }
    }
    match next.save(&inner.data_dir) {
        Ok(()) => {
            *store = next;
            drop(guard);
            inner.bump();
        }
        Err(err) => {
            drop(guard);
            inner.note_error(format!(
                "无法将弹幕会话降级为无弹幕会话：{err}"
            ));
        }
    }
}

/// Resolve the current values needed to open a binding for a video media row.
struct VideoBindingContext {
    session_id: String,
    attempt_id: String,
    danmaku_session_id: String,
    engine: recording::EngineKind,
    video_path: PathBuf,
    relative_path: String,
    segment_index: Option<u32>,
    /// Existing binding for this video media row, if any.
    existing_binding: Option<(String, DanmakuBindingState)>,
    /// New opens are refused once the LiveSession/attempt is terminal.
    session_terminal: bool,
    attempt_terminal: bool,
}

fn video_binding_context(
    inner: &Arc<Inner>,
    video_media_id: &str,
) -> Option<VideoBindingContext> {
    let guard = lock(&inner.recording_store);
    let store = guard.as_ref()?;
    let media = store.media_files.iter().find(|media| media.id == video_media_id)?;
    if media.kind != MediaFileKind::Video {
        return None;
    }
    let MediaFileOwner::Attempt(attempt_id) = &media.owner else {
        return None;
    };
    let attempt = store.attempts.iter().find(|attempt| attempt.id == *attempt_id)?;
    let session = store.sessions.iter().find(|session| session.id == media.session_id)?;
    let danmaku_session_id = session.danmaku_session.clone()?;
    Some(VideoBindingContext {
        session_id: media.session_id.clone(),
        attempt_id: attempt.id.clone(),
        danmaku_session_id,
        engine: recording::EngineKind::from(attempt.engine),
        video_path: PathBuf::from(&media.path),
        relative_path: media.relative_path.clone(),
        segment_index: media.segment_index,
        existing_binding: store
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video_media_id)
            .map(|binding| (binding.id.clone(), binding.state)),
        session_terminal: session.state.is_terminal(),
        attempt_terminal: attempt.state.is_terminal(),
    })
}

/// Resolve the best available anchor for a video segment.
///
/// An explicit callback/splitter timestamp always wins. Otherwise the
/// validated file-creation time is used (`FileCreation`), and only when the
/// filesystem cannot provide one does the first observation (`now`) become the
/// anchor (`Observed`). The attempt start / media row's `opened_at` is never
/// used as an anchor for an eagerly-created Off single-file row: the file is
/// created later, so that would shift `recording_start_time_ms`/row `p[0]` by
/// the file-open delay (R7/R14).
fn resolve_anchor(
    video_path: &Path,
    opened_unix_ms: Option<i64>,
    anchor_quality: DanmakuAnchorQuality,
) -> (i64, DanmakuAnchorQuality) {
    match opened_unix_ms {
        Some(ms) => (ms, anchor_quality),
        None => match file_created_unix_ms(video_path) {
            Some(ms) => (ms, DanmakuAnchorQuality::FileCreation),
            None => (Utc::now().timestamp_millis(), DanmakuAnchorQuality::Observed),
        },
    }
}

/// H1: derive the anchor tick from the anchor wall time so `recv_tick -
/// anchor_tick` describes the same instant as the XML root's
/// `recording_start_time_ms`.
fn anchor_tick_for(anchor_unix_ms: i64, observation_unix_ms: i64, observation_tick: u64) -> u64 {
    let anchor_age_ms = observation_unix_ms
        .saturating_sub(anchor_unix_ms)
        .max(0) as u64;
    observation_tick.saturating_sub(anchor_age_ms)
}

/// Open the XML binding for a video segment after its video `MediaFile` row is
/// durable. The binding + XML `MediaFile` (state `Opening`) are persisted
/// before the dispatcher forwards the actor `open` command (which creates the
/// temp file). Idempotent: a video media row is bound at most once.
///
/// Eager Off/single-file rows are created at attempt start before the video
/// file exists. Their binding row is still persisted immediately (H4), but the
/// actor `SegmentOpen` and the anchor are **deferred** until the file is
/// created / first non-empty bytes are observed (or close/finish activates it
/// with the best available anchor before accepting), because attempt start is
/// not the file's open time. Already terminal sessions/attempts are refused.
pub(crate) fn open_binding_for_video(
    inner: &Arc<Inner>,
    video_media_id: &str,
    opened_unix_ms: Option<i64>,
    anchor_quality: DanmakuAnchorQuality,
) {
    if video_media_id.is_empty() {
        return;
    }
    let Some(context) = video_binding_context(inner, video_media_id) else {
        return;
    };
    if context.session_terminal || context.attempt_terminal {
        return;
    }
    let Some(runtime) = runtime_for_session(inner, &context.session_id) else {
        return;
    };
    let _open = lock(&runtime.open_lock);
    let Some(context) = video_binding_context(inner, video_media_id) else {
        return;
    };
    if context.session_terminal || context.attempt_terminal {
        return;
    }
    if let Some((binding_id, state)) = &context.existing_binding {
        if state.is_terminal() {
            return;
        }
        // Only a binding whose actor open was deferred is (re)opened here; an
        // already actor-opened binding is left untouched (idempotent).
        let deferred = lock(&runtime.unopened).contains(binding_id.as_str());
        if !deferred {
            return;
        }
        let (anchor_ms, quality) =
            resolve_anchor(&context.video_path, opened_unix_ms, anchor_quality);
        open_deferred_binding(
            inner,
            runtime.as_ref(),
            &context,
            binding_id,
            anchor_ms,
            quality,
        );
        return;
    }
    let xml_path = xml_path_for_video(&context.video_path);
    let binding_id = uuid::Uuid::new_v4().to_string();
    let xml_media_id = uuid::Uuid::new_v4().to_string();
    let ordinal = runtime.next_ordinal.fetch_add(1, Ordering::SeqCst);
    let observation_unix_ms = Utc::now().timestamp_millis();
    let observation_tick = host_tick_ms();
    // A binding needs an honest anchor before the actor can open it. Without an
    // explicit anchor and with no file yet there is none: persist the row with
    // a provisional anchor and defer the actor open.
    let (opened_unix_ms, anchor_quality, has_anchor) = match opened_unix_ms {
        Some(ms) => (ms, anchor_quality, true),
        None => match file_created_unix_ms(&context.video_path) {
            Some(ms) => (ms, DanmakuAnchorQuality::FileCreation, true),
            None => (observation_unix_ms, DanmakuAnchorQuality::Observed, false),
        },
    };
    // H1: rows are positioned as `recv_tick - anchor_tick`, while the XML root
    // carries `anchor_unix_ms`. The anchor tick must therefore describe the
    // anchor wall time, not the (possibly much later) instant this binding is
    // opened. Derive it by subtracting the anchor's wall-clock age from the
    // host monotonic tick observed now (clamped at zero).
    let opened_tick = anchor_tick_for(opened_unix_ms, observation_unix_ms, observation_tick);
    let opened_at = unix_ms_to_datetime(opened_unix_ms).unwrap_or_else(Utc::now);
    let temp_path = temp_xml_path_for(&context.video_path, &binding_id)
        .map(|path| path.to_string_lossy().into_owned())
        .ok();
    let relative = {
        let relative = Path::new(&context.relative_path).with_extension("xml");
        relative.to_string_lossy().replace('\\', "/")
    };
    // 1. Durable binding + XML media row in one store transaction.
    {
        let mut guard = lock(&inner.recording_store);
        let Some(store) = guard.as_mut() else {
            return;
        };
        let mut next = store.clone();
        if next
            .danmaku_bindings
            .iter()
            .any(|binding| binding.video_media_id == video_media_id)
        {
            return;
        }
        let mut xml = MediaFile::new(
            xml_media_id.clone(),
            context.session_id.clone(),
            MediaFileOwner::attempt(context.attempt_id.clone()),
            MediaFileKind::Danmaku,
            xml_path.to_string_lossy().into_owned(),
            relative,
            opened_at,
        );
        xml.segment_index = context.segment_index;
        next.media_files.push(xml);
        if let Some(attempt) = next
            .attempts
            .iter_mut()
            .find(|attempt| attempt.id == context.attempt_id)
        {
            if !attempt.media_files.contains(&xml_media_id) {
                attempt.media_files.push(xml_media_id.clone());
            }
        }
        if let Some(session) = next
            .sessions
            .iter_mut()
            .find(|session| session.id == context.session_id)
        {
            if !session.media_files.contains(&xml_media_id) {
                session.media_files.push(xml_media_id.clone());
                session.updated_at = opened_at;
            }
        }
        let binding = DanmakuBinding {
            id: binding_id.clone(),
            session_id: context.session_id.clone(),
            danmaku_session_id: context.danmaku_session_id.clone(),
            attempt_id: context.attempt_id.clone(),
            engine: context.engine,
            ordinal,
            video_media_id: video_media_id.to_string(),
            xml_media_id: xml_media_id.clone(),
            state: DanmakuBindingState::Open,
            anchor_quality,
            anchor_tick_ms: opened_tick,
            anchor_unix_ms: opened_unix_ms,
            opened_at,
            temp_path: temp_path.clone(),
            ..Default::default()
        };
        next.danmaku_bindings.push(binding);
        if let Some(danmaku) = next
            .danmaku_sessions
            .iter_mut()
            .find(|session| session.id == runtime.danmaku_session_id)
        {
            if !danmaku.bindings.contains(&binding_id) {
                danmaku.bindings.push(binding_id.clone());
            }
        }
        #[cfg(test)]
        {
            let fail = inner
                .test_fail_binding_persists
                .load(Ordering::SeqCst);
            if fail > 0 {
                inner
                    .test_fail_binding_persists
                    .store(fail - 1, Ordering::SeqCst);
                drop(guard);
                inner.note_error(format!(
                    "保存弹幕绑定失败（视频 {}）：模拟存储写入失败",
                    context.video_path.display()
                ));
                return;
            }
        }
        if let Err(err) = next.save(&inner.data_dir) {
            drop(guard);
            inner.note_error(format!(
                "保存弹幕绑定失败（视频 {}）：{err}",
                context.video_path.display()
            ));
            return;
        }
        *store = next;
    }
    inner.bump();
    if !has_anchor {
        // No file yet: keep the durable binding row, but do not send the actor
        // open with a false attempt-start anchor. `recording_mark_ffmpeg_writing`
        // (first non-empty bytes), `close_binding_for_video` (finish) or a
        // later reconcile will re-anchor and open it.
        lock(&runtime.unopened).insert(binding_id);
        return;
    }
    // 2. Only after the rows are durable: ask the dispatcher/actor to create
    //    the temp XML.
    let open = SegmentOpen::new(
        binding_id.clone(),
        u64::from(ordinal),
        ordinal,
        context.video_path.clone(),
        opened_tick,
        opened_unix_ms,
    );
    match runtime.request_open(open) {
        Ok(_) => {
            mark_xml_writing(inner, &binding_id);
        }
        Err(err) => {
            let message = format!("无法打开弹幕 XML 分段：{err}");
            fail_binding(inner, &binding_id, &message);
        }
    }
}

/// Open the actor segment of a binding whose actor open was deferred, after
/// persisting the now-known anchor. Holds no `open_lock` itself; callers do.
fn open_deferred_binding(
    inner: &Arc<Inner>,
    runtime: &DanmakuRuntime,
    context: &VideoBindingContext,
    binding_id: &str,
    anchor_unix_ms: i64,
    anchor_quality: DanmakuAnchorQuality,
) {
    let observation_unix_ms = Utc::now().timestamp_millis();
    let observation_tick = host_tick_ms();
    let opened_tick = anchor_tick_for(anchor_unix_ms, observation_unix_ms, observation_tick);
    let opened_at = unix_ms_to_datetime(anchor_unix_ms).unwrap_or_else(Utc::now);
    let ordinal = {
        let mut guard = lock(&inner.recording_store);
        let Some(store) = guard.as_mut() else {
            return;
        };
        let mut next = store.clone();
        let Some(index) = next
            .danmaku_bindings
            .iter()
            .position(|binding| binding.id == binding_id)
        else {
            return;
        };
        if next.danmaku_bindings[index].state.is_terminal() {
            return;
        }
        let ordinal = next.danmaku_bindings[index].ordinal;
        let xml_media_id = next.danmaku_bindings[index].xml_media_id.clone();
        let slot = &mut next.danmaku_bindings[index];
        slot.anchor_unix_ms = anchor_unix_ms;
        slot.anchor_tick_ms = opened_tick;
        slot.anchor_quality = anchor_quality;
        slot.opened_at = opened_at;
        if let Some(media) = next
            .media_files
            .iter_mut()
            .find(|media| media.id == xml_media_id)
        {
            media.opened_at = opened_at;
        }
        if let Err(err) = next.save(&inner.data_dir) {
            drop(guard);
            inner.note_error(format!(
                "保存弹幕绑定锚点失败（视频 {}）：{err}",
                context.video_path.display()
            ));
            return;
        }
        *store = next;
        ordinal
    };
    inner.bump();
    let open = SegmentOpen::new(
        binding_id.to_string(),
        u64::from(ordinal),
        ordinal,
        context.video_path.clone(),
        opened_tick,
        anchor_unix_ms,
    );
    match runtime.request_open(open) {
        Ok(_) => {
            lock(&runtime.unopened).remove(binding_id);
            mark_xml_writing(inner, binding_id);
        }
        Err(err) => {
            lock(&runtime.unopened).remove(binding_id);
            let message = format!("无法打开弹幕 XML 分段：{err}");
            fail_binding(inner, binding_id, &message);
        }
    }
}

fn mark_xml_writing(inner: &Arc<Inner>, binding_id: &str) {
    let mut guard = lock(&inner.recording_store);
    let Some(store) = guard.as_mut() else {
        return;
    };
    let mut next = store.clone();
    let Some(binding) = next
        .danmaku_bindings
        .iter()
        .find(|binding| binding.id == binding_id)
        .cloned()
    else {
        return;
    };
    let Some(media) = next
        .media_files
        .iter_mut()
        .find(|media| media.id == binding.xml_media_id)
    else {
        return;
    };
    if media.state == MediaFileState::Opening && media.mark_writing().is_ok() {
        if let Err(err) = next.save(&inner.data_dir) {
            drop(guard);
            inner.note_error(format!("保存弹幕 XML 写入状态失败：{err}"));
            return;
        }
        *store = next;
        drop(guard);
        inner.bump();
    }
}

fn binding_event(
    binding: &DanmakuBinding,
    video_path: &str,
    xml_path: &str,
    rows: u64,
    dropped: u64,
    error: Option<String>,
    occurred_at: DateTime<Utc>,
) -> DanmakuFileClosed {
    DanmakuFileClosed {
        session_id: binding.session_id.clone(),
        binding_id: binding.id.clone(),
        attempt_id: binding.attempt_id.clone(),
        video_media_id: binding.video_media_id.clone(),
        xml_media_id: binding.xml_media_id.clone(),
        video_path: video_path.to_string(),
        xml_path: xml_path.to_string(),
        state: binding.state,
        rows,
        dropped,
        error,
        occurred_at,
    }
}

/// Mark a non-terminal binding (and its XML media) terminally failed with a
/// visible error. Used for actor open/close failures where the actor never
/// produced a terminal record.
fn fail_binding(inner: &Arc<Inner>, binding_id: &str, message: &str) {
    let stamp = Utc::now();
    let mut event = None;
    let error_to_note: Option<String>;
    {
        let mut guard = lock(&inner.recording_store);
        let Some(store) = guard.as_mut() else {
            return;
        };
        let mut next = store.clone();
        let Some(index) = next
            .danmaku_bindings
            .iter()
            .position(|binding| binding.id == binding_id)
        else {
            return;
        };
        if next.danmaku_bindings[index].state.is_terminal() {
            return;
        }
        let binding = next.danmaku_bindings[index].clone();
        let video_path = next
            .media_files
            .iter()
            .find(|media| media.id == binding.video_media_id)
            .map(|media| media.path.clone())
            .unwrap_or_default();
        let xml_path = next
            .media_files
            .iter()
            .find(|media| media.id == binding.xml_media_id)
            .map(|media| media.path.clone())
            .unwrap_or_default();
        if let Some(media) = next
            .media_files
            .iter_mut()
            .find(|media| media.id == binding.xml_media_id)
        {
            if !media.state.is_terminal() {
                let _ = media.fail(stamp, message);
            }
        }
        let dropped = next.danmaku_bindings[index].rows;
        let slot = &mut next.danmaku_bindings[index];
        slot.state = DanmakuBindingState::Failed;
        slot.closed_at = Some(stamp);
        slot.dropped_rows = slot.dropped_rows.saturating_add(dropped);
        slot.error = Some(message.to_string());
        let temp_exists = slot
            .temp_path
            .as_deref()
            .map(|path| Path::new(path).is_file())
            .unwrap_or(false);
        if !temp_exists {
            slot.temp_path = None;
        }
        let event_ref = slot.clone();
        if let Err(err) = next.save(&inner.data_dir) {
            error_to_note = Some(format!("保存弹幕绑定失败状态失败：{err}"));
        } else {
            *store = next;
            event = Some(binding_event(
                &event_ref,
                &video_path,
                &xml_path,
                event_ref.rows,
                event_ref.dropped_rows,
                Some(message.to_string()),
                stamp,
            ));
            error_to_note = Some(format!(
                "弹幕 XML 失败（视频 {} → {}）：{message}",
                video_path, xml_path
            ));
        }
    }
    if let Some(event) = event {
        publish_danmaku_event(inner, event);
        inner.bump();
    }
    if let Some(message) = error_to_note {
        inner.note_error(message);
    }
}

/// Close the XML binding belonging to a closed/failed video segment. Sends the
/// authoritative media probe (`MediaPresent` for an accepted video, `NoMedia`
/// for empty/rejected) through the ordered dispatcher, then checks the
/// persisted terminal state. Idempotent for an already terminal binding.
pub(crate) fn close_binding_for_video(inner: &Arc<Inner>, video_media_id: &str, accepted: bool) {
    if video_media_id.is_empty() {
        return;
    }
    let (binding_id, session_id) = {
        let guard = lock(&inner.recording_store);
        let Some(store) = guard.as_ref() else {
            return;
        };
        match store
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video_media_id)
        {
            Some(binding) => (binding.id.clone(), binding.session_id.clone()),
            None => return,
        }
    };
    let Some(runtime) = runtime_for_session(inner, &session_id) else {
        return;
    };
    // L2: serialize close with open for the same runtime. Without this a
    // concurrent stop/tick could send Accept before the actor processed Open
    // (UnknownSegment), failing the binding and leaving an orphan temp.
    let _open = lock(&runtime.open_lock);
    // A deferred (never actor-opened) binding must be opened with the best
    // anchor available before Accept: finish/close is the last chance to give
    // the segment an honest `recording_start_time_ms` (file creation if the
    // file exists, otherwise this first observation). This is also what makes
    // an early stop before the file exists fail cleanly with NoMedia.
    if lock(&runtime.unopened).contains(binding_id.as_str()) {
        if let Some(context) = video_binding_context(inner, video_media_id) {
            let (anchor_ms, quality) = resolve_anchor(
                &context.video_path,
                None,
                DanmakuAnchorQuality::Observed,
            );
            open_deferred_binding(
                inner,
                runtime.as_ref(),
                &context,
                &binding_id,
                anchor_ms,
                quality,
            );
        }
    }
    let binding = {
        let guard = lock(&inner.recording_store);
        let Some(store) = guard.as_ref() else {
            return;
        };
        match store
            .danmaku_bindings
            .iter()
            .find(|binding| binding.id == binding_id)
        {
            Some(binding) => binding.clone(),
            None => return,
        }
    };
    if binding.state.is_terminal() {
        let _ = runtime.request_barrier();
        return;
    }
    // Persist the closing intent before the actor seals so a crash during the
    // fsync is recovered as `Sealing` (video Closed) rather than `Open`.
    {
        let mut guard = lock(&inner.recording_store);
        if let Some(store) = guard.as_mut() {
            let mut next = store.clone();
            let mut changed = false;
            if let Some(slot) = next
                .danmaku_bindings
                .iter_mut()
                .find(|slot| slot.id == binding.id)
            {
                if !slot.state.is_terminal() && slot.state != DanmakuBindingState::Sealing {
                    slot.state = DanmakuBindingState::Sealing;
                    changed = true;
                }
            }
            if let Some(media) = next
                .media_files
                .iter_mut()
                .find(|media| media.id == binding.xml_media_id)
            {
                if matches!(media.state, MediaFileState::Opening | MediaFileState::Writing)
                    && media.begin_finalizing().is_ok()
                {
                    changed = true;
                }
            }
            if changed {
                if let Err(err) = next.save(&inner.data_dir) {
                    inner.note_error(format!("保存弹幕分段封存状态失败：{err}"));
                } else {
                    *store = next;
                }
            }
        }
    }
    let closed_tick = host_tick_ms();
    let seq = u64::from(binding.ordinal);
    let probe = if accepted {
        SegmentMediaProbe::MediaPresent
    } else {
        SegmentMediaProbe::NoMedia
    };
    match runtime.request_accept(seq, closed_tick, probe) {
        Ok(()) => {}
        // A writer failure already queued the terminal record; the accept
        // handler drains records before replying.
        Err(CoordinatorError::SegmentAlreadyClosed(_)) => {}
        Err(err) => {
            let _ = runtime.request_barrier();
            fail_binding_if_open(inner, &binding.id, &format!("关闭弹幕分段失败：{err}"));
            return;
        }
    }
    fail_binding_if_open(
        inner,
        &binding.id,
        "关闭弹幕分段后没有收到终结记录，按失败处理",
    );
}

fn fail_binding_if_open(inner: &Arc<Inner>, binding_id: &str, message: &str) {
    let (open, session_id) = {
        let guard = lock(&inner.recording_store);
        match guard.as_ref().and_then(|store| {
            store
                .danmaku_bindings
                .iter()
                .find(|binding| binding.id == binding_id)
        }) {
            Some(binding) if !binding.state.is_terminal() => {
                (true, binding.session_id.clone())
            }
            _ => (false, String::new()),
        }
    };
    if !open {
        return;
    }
    // M2: a terminal record already drained from the actor whose store write
    // failed is retried by the dispatcher. Never replace that known seal
    // outcome with a generic failure.
    if runtime_for_session(inner, &session_id).is_some()
        && has_pending_terminal_record(inner, binding_id)
    {
        return;
    }
    fail_binding(inner, binding_id, message);
}

/// Fail a non-terminal binding that has no live runtime and no pending terminal
/// record (a genuinely stalled binding, for example one whose record was lost
/// by an older build). A pending terminal record is never overwritten. Returns
/// true when the binding was failed.
pub(crate) fn fail_stalled_binding(inner: &Arc<Inner>, binding_id: &str, message: &str) -> bool {
    if has_pending_terminal_record(inner, binding_id) {
        return false;
    }
    let non_terminal = lock(&inner.recording_store).as_ref().is_some_and(|store| {
        store
            .danmaku_bindings
            .iter()
            .any(|binding| binding.id == binding_id && !binding.state.is_terminal())
    });
    if !non_terminal {
        return false;
    }
    fail_binding(inner, binding_id, message);
    true
}

/// One reconcile step for a video segment: open its binding when the video row
/// was just created and close it when the video row is being closed. Empty
/// media ids (degraded store mode) and missing runtimes are no-ops.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sync_video_segment(
    inner: &Arc<Inner>,
    video_media_id: &str,
    created: bool,
    closing: bool,
    accepted: bool,
    opened_unix_ms: i64,
    anchor_quality: DanmakuAnchorQuality,
) {
    if video_media_id.is_empty() {
        return;
    }
    if created {
        open_binding_for_video(
            inner,
            video_media_id,
            Some(opened_unix_ms),
            anchor_quality,
        );
    }
    if closing {
        close_binding_for_video(inner, video_media_id, accepted);
    }
}

/// Retract an embedded engine part that was observed open but turned out to be
/// empty/metadata-only (R4): it must not become video history and must not get
/// an XML file. Because the row/binding are created at `PartOpened` (H2), rows
/// already routed to that target are discarded by failing its segment with
/// `NoMedia` (counted as empty-segment drops), then the binding, XML media and
/// video media rows are removed again. No `DanmakuFileClosed` event is emitted
/// for a part that was never accepted.
///
/// A closed empty record that has no row (the part was never observed open) is
/// a no-op: no ephemeral actor target is opened, so the shared pre-open buffer
/// is never drained for an empty part (H3).
pub(crate) fn retract_empty_video_part(
    inner: &Arc<Inner>,
    attempt_id: &str,
    video_path: &Path,
) {
    let Some(session_id) = find_video_session_id(inner, attempt_id, video_path) else {
        return;
    };
    let runtime = runtime_for_session(inner, &session_id);
    let _open = runtime.as_ref().map(|runtime| lock(&runtime.open_lock));
    let Some((_session_id, accept_ordinal)) =
        remove_empty_video_part_rows(inner, attempt_id, video_path)
    else {
        return;
    };
    if let (Some(ordinal), Some(runtime)) = (accept_ordinal, runtime.as_ref()) {
        // The actor still owns the temp/target for this segment. Failing it
        // with the explicit NoMedia probe discards its rows (empty-segment
        // drop bucket) and removes the temp; because the store rows are already
        // gone, the terminal record is ignored (no event, no visible failure).
        let _ = runtime.request_accept(
            u64::from(ordinal),
            host_tick_ms(),
            SegmentMediaProbe::NoMedia,
        );
    }
}

fn video_row_key_matches(media: &MediaFile, attempt_id: &str, key: &str) -> bool {
    matches!(&media.owner, MediaFileOwner::Attempt(owner) if owner == attempt_id)
        && media.kind == MediaFileKind::Video
        && crate::embedded_engine::part_path_key(Path::new(&media.path)) == key
}

fn find_video_session_id(
    inner: &Arc<Inner>,
    attempt_id: &str,
    video_path: &Path,
) -> Option<String> {
    let key = crate::embedded_engine::part_path_key(video_path);
    let guard = lock(&inner.recording_store);
    guard.as_ref().and_then(|store| {
        store
            .media_files
            .iter()
            .find(|media| video_row_key_matches(media, attempt_id, &key))
            .map(|media| media.session_id.clone())
    })
}

/// Remove the video media row, its binding and the XML media row for a part
/// that turned out empty. Returns the session id and the actor ordinal whose
/// segment still has to be failed, when a non-terminal binding existed.
fn remove_empty_video_part_rows(
    inner: &Arc<Inner>,
    attempt_id: &str,
    video_path: &Path,
) -> Option<(String, Option<u32>)> {
    let key = crate::embedded_engine::part_path_key(video_path);
    let mut guard = lock(&inner.recording_store);
    let store = guard.as_mut()?;
    let mut next = store.clone();
    let video = next
        .media_files
        .iter()
        .find(|media| video_row_key_matches(media, attempt_id, &key))
        .cloned()?;
    let video_id = video.id.clone();
    let session_id = video.session_id.clone();
    let binding = next
        .danmaku_bindings
        .iter()
        .find(|binding| binding.video_media_id == video_id)
        .cloned();
    let mut accept_ordinal = None;
    if let Some(binding) = &binding {
        if !binding.state.is_terminal() {
            accept_ordinal = Some(binding.ordinal);
        }
        next.danmaku_bindings.retain(|slot| slot.id != binding.id);
        if let Some(danmaku) = next
            .danmaku_sessions
            .iter_mut()
            .find(|danmaku| danmaku.id == binding.danmaku_session_id)
        {
            danmaku.bindings.retain(|id| id != &binding.id);
        }
        let xml_id = binding.xml_media_id.clone();
        next.media_files.retain(|media| media.id != xml_id);
        if let Some(attempt) = next.attempts.iter_mut().find(|attempt| attempt.id == attempt_id) {
            attempt.media_files.retain(|id| id != &xml_id);
        }
        if let Some(session) = next.sessions.iter_mut().find(|session| session.id == binding.session_id) {
            session.media_files.retain(|id| id != &xml_id);
        }
    }
    next.media_files.retain(|media| media.id != video_id);
    if let Some(attempt) = next.attempts.iter_mut().find(|attempt| attempt.id == attempt_id) {
        attempt.media_files.retain(|id| id != &video_id);
    }
    if let Some(session) = next.sessions.iter_mut().find(|session| session.id == session_id) {
        session.media_files.retain(|id| id != &video_id);
    }
    if let Err(err) = next.save(&inner.data_dir) {
        drop(guard);
        inner.note_error(format!(
            "移除空视频分段 {} 的媒体/弹幕绑定行失败：{err}",
            video_path.display()
        ));
        return None;
    }
    *store = next;
    drop(guard);
    inner.bump();
    Some((session_id, accept_ordinal))
}

/// Stop the session-bound danmaku runtime of a finished LiveSession:
/// 1. stop the transport (no new rows),
/// 2. barrier already-queued transport rows into the actor,
/// 3. close every still-open binding with the video facts,
/// 4. end the actor session and drain/persist the terminal records,
/// 5. stop the dispatcher and mark the `DanmakuSession` stopped.
pub(crate) fn stop_session(
    inner: &Arc<Inner>,
    live_session_id: &str,
    reason: DanmakuSessionStopReason,
) {
    // Keep the runtime registered until every open binding is closed so
    // `close_binding_for_video` can reach its dispatcher.
    let runtime = lock(&inner.danmaku_runtimes).get(live_session_id).cloned();
    let Some(runtime) = runtime else {
        mark_stranded_session_stopped(inner, live_session_id, reason);
        return;
    };
    runtime.stop_flag.store(true, Ordering::SeqCst);
    // 1. Stop receiving rows.
    let mut transport_error = None;
    let mut transport_stats = None;
    // The final crate auth mode must be mirrored even when the session ends
    // before the dispatcher's next 250 ms status checkpoint: a degrade that
    // happened on the last attempt is otherwise lost from the persisted row.
    let mut transport_auth = None;
    // The crate's fixed first-degrade reason, mapped to the persisted code. A
    // re-lease/refresh failure is `credential_unavailable`; token/auth failures
    // stay `auth_failed`.
    let mut transport_degrade_reason = None;
    let transport = lock(&runtime.transport).take();
    if let Some(transport) = transport {
        transport.stop();
        let outcome = transport.join();
        transport_auth = Some(match outcome.auth_mode {
            bililiveloom_danmaku::LiveAuthMode::Anonymous => DanmakuAuthMode::Anonymous,
            bililiveloom_danmaku::LiveAuthMode::Authenticated => DanmakuAuthMode::Authenticated,
            bililiveloom_danmaku::LiveAuthMode::Degraded => DanmakuAuthMode::Degraded,
        });
        transport_degrade_reason =
            Some(persisted_auth_degrade_reason(outcome.auth_degrade_reason));
        if let Some(error) = &outcome.last_error {
            transport_error = Some(persisted_transport_error(error));
        }
        transport_stats = Some(outcome.stats);
    }
    runtime.ingress.stop_accepting();
    // 2. Flush rows that were already accepted into the ring before the
    //    transport stopped; the barrier's control command has priority over
    //    later rows, and any remaining rows are forwarded before it replies.
    let _ = runtime.request_barrier();
    // 3. Close every still-open binding in ordinal order with the video facts.
    let pending: Vec<(String, bool)> = {
        let guard = lock(&inner.recording_store);
        guard
            .as_ref()
            .map(|store| {
                let mut items: Vec<(String, u32, bool)> = store
                    .danmaku_bindings
                    .iter()
                    .filter(|binding| {
                        binding.session_id == live_session_id && !binding.state.is_terminal()
                    })
                    .map(|binding| {
                        let accepted = store
                            .media_files
                            .iter()
                            .find(|media| media.id == binding.video_media_id)
                            .is_some_and(|media| {
                                media.kind == MediaFileKind::Video
                                    && media.state == MediaFileState::Closed
                                    && media.size_bytes > 0
                            });
                        (binding.video_media_id.clone(), binding.ordinal, accepted)
                    })
                    .collect();
                items.sort_by_key(|(_, ordinal, _)| *ordinal);
                items
                    .into_iter()
                    .map(|(video_media_id, _, accepted)| (video_media_id, accepted))
                    .collect()
            })
            .unwrap_or_default()
    };
    for (video_media_id, accepted) in pending {
        close_binding_for_video(inner, &video_media_id, accepted);
    }
    // 4. End the ordered actor session and apply/drain remaining terminal
    //    records (open segments fail as SessionEnded; buffered rows counted).
    let summary = runtime
        .request_session_end(host_tick_ms())
        .ok();
    let final_stats = summary
        .as_ref()
        .map(|summary| runtime.stats_from(&summary.stats));
    // 5. Stop the dispatcher (also drops the actor handle).
    let (stop_reply, stop_wait) = mpsc::sync_channel(1);
    if runtime.send_control(DispatchCommand::Stop(stop_reply)).is_ok() {
        let _ = stop_wait.recv();
    }
    if let Some(handle) = lock(&runtime.dispatch).take() {
        let _ = handle.join();
    }
    // 6. Persist the stopped session with final counters. The cleanup below
    //    must run even when the row is missing or the save fails (M1), so this
    //    block only breaks out to the unconditional cleanup instead of returning.
    let stamp = Utc::now();
    'persist: {
        let mut guard = lock(&inner.recording_store);
        let Some(store) = guard.as_mut() else {
            break 'persist;
        };
        let mut next = store.clone();
        let Some(session) = next.danmaku_sessions.iter_mut().find(|session| {
            session.id == runtime.danmaku_session_id && session.session_id == live_session_id
        }) else {
            break 'persist;
        };
        if !session.state.is_terminal() {
            session.state = DanmakuSessionState::Stopped;
        }
        session.state = DanmakuSessionState::Stopped;
        // A stopped DanmakuSession always carries both fields (M3 invariant).
        session.ended_at.get_or_insert(stamp);
        // Keep a transport-side stop reason (for example TransportExhausted)
        // observed earlier in the session; otherwise record why the
        // LiveSession ended.
        if session.stop_reason.is_none() {
            session.stop_reason = Some(reason);
        }
        if let Some(error) = transport_error {
            session.last_error = Some(error);
        }
        if let Some(stats) = transport_stats {
            session.connections = session.connections.max(stats.successful_connections);
            session.reconnect_count = session.reconnect_count.max(stats.reconnects);
        }
        if let Some(stats) = final_stats {
            session.stats = stats;
        }
        if let Some(reported) = transport_auth {
            apply_reported_auth(session, reported, transport_degrade_reason);
        }
        if let Some(error) = lock(&runtime.actor_failure).clone() {
            if session.last_error.is_none() {
                session.last_error = Some(error);
            }
        }
        if let Err(err) = next.save(&inner.data_dir) {
            drop(guard);
            inner.note_error(format!("保存弹幕会话结束状态失败：{err}"));
            break 'persist;
        }
        *store = next;
    }
    lock(&inner.danmaku_runtimes).remove(live_session_id);
    drop(runtime);
    inner.bump();
}

/// If a `DanmakuSession` row exists for the LiveSession without a live runtime
/// (for example because the actor thread failed to start), still mark it
/// stopped when the LiveSession ends.
fn mark_stranded_session_stopped(
    inner: &Arc<Inner>,
    live_session_id: &str,
    reason: DanmakuSessionStopReason,
) {
    let danmaku_id = {
        let guard = lock(&inner.recording_store);
        guard.as_ref().and_then(|store| {
            store
                .sessions
                .iter()
                .find(|session| session.id == live_session_id)
                .and_then(|session| session.danmaku_session.clone())
        })
    };
    if let Some(danmaku_id) = danmaku_id {
        mark_session_stopped(inner, live_session_id, &danmaku_id, reason, None);
    }
}

/// Safety sweep used by supervisor stop/shutdown: stop every session-bound
/// danmaku runtime that is still registered, except the listed LiveSessions.
///
/// A size-splitter pipeline that missed the stop drain timeout is still owned
/// by the background completion path: its final part may still close and its
/// same-base XML must be allowed to seal before the session-bound danmaku
/// runtime is stopped. `recording_finish_ffmpeg_attempt` stops those sessions
/// once the pipeline has finished; a process exit leaves them to startup
/// recovery instead of failing their bindings early.
pub(crate) fn stop_all_sessions_except(
    inner: &Arc<Inner>,
    reason: DanmakuSessionStopReason,
    keep_running: &std::collections::HashSet<String>,
) {
    let ids: Vec<String> = lock(&inner.danmaku_runtimes)
        .keys()
        .filter(|id| !keep_running.contains(*id))
        .cloned()
        .collect();
    for id in ids {
        stop_session(inner, &id, reason);
    }
}

/// Flush queued rows and actor timers on every active session immediately
/// (used by tests; the dispatcher otherwise ticks on its own).
pub(crate) fn tick_active_sessions(inner: &Arc<Inner>) {
    let runtimes: Vec<Arc<DanmakuRuntime>> =
        lock(&inner.danmaku_runtimes).values().cloned().collect();
    for runtime in runtimes {
        let _ = runtime.request_barrier();
    }
}

/// Test/supervisor helper: push one normalized transport row into the bounded
/// ingress ring exactly as the real transport sink does. Returns `false` when
/// the runtime does not exist or no longer accepts rows.
#[allow(dead_code)]
pub(crate) fn push_transport_event(
    inner: &Arc<Inner>,
    live_session_id: &str,
    event: DanmakuEvent,
) -> bool {
    match runtime_for_session(inner, live_session_id) {
        Some(runtime) => runtime.ingress.push(event),
        None => false,
    }
}

/// Read-only helper used by tests/snapshots: active session ids.
#[allow(dead_code)]
pub(crate) fn active_session_ids(inner: &Arc<Inner>) -> Vec<String> {
    let mut ids: Vec<String> = lock(&inner.danmaku_runtimes).keys().cloned().collect();
    ids.sort();
    ids
}

/// Read-only helper for tests: transport→dispatcher overflow drops counted by
/// the active runtime for a LiveSession.
#[allow(dead_code)]
pub(crate) fn ingress_dropped(inner: &Arc<Inner>, live_session_id: &str) -> u64 {
    runtime_for_session(inner, live_session_id)
        .map(|runtime| runtime.ingress.dropped.load(Ordering::SeqCst))
        .unwrap_or(0)
}

/// Test helper: record `events` transport→dispatcher overflow drops for a live
/// session so the persisted counter/visibility path can be asserted.
#[allow(dead_code)]
pub(crate) fn record_ingress_drops(inner: &Arc<Inner>, live_session_id: &str, events: u64) {
    if let Some(runtime) = runtime_for_session(inner, live_session_id) {
        runtime.ingress.dropped.fetch_add(events, Ordering::SeqCst);
        runtime.ingress.wake.notify_all();
    }
}

/// Apply drained terminal XML records to the store and publish one internal
/// `DanmakuFileClosed` per record whose binding exists. Records for ephemeral
/// empty-part targets (no persisted binding) are ignored.
fn apply_records(
    inner: &Arc<Inner>,
    danmaku_session_id: &str,
    records: &[SegmentXmlRecord],
    stats: Option<DanmakuSessionCounters>,
) -> bool {
    if records.is_empty() && stats.is_none() {
        return true;
    }
    let stamp = Utc::now();
    let mut events: Vec<DanmakuFileClosed> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut persisted = false;
    let mut save_failed = false;
    {
        let mut guard = lock(&inner.recording_store);
        let Some(store) = guard.as_mut() else {
            return true;
        };
        let mut next = store.clone();
        let mut changed = false;
        for record in records {
            let Some(index) = next
                .danmaku_bindings
                .iter()
                .position(|binding| binding.id == record.binding_id)
            else {
                // The binding was retracted (an embedded part that turned out
                // empty/metadata-only) or never persisted: its terminal record
                // must not create media rows, XML, events or visible errors.
                continue;
            };
            if next.danmaku_bindings[index].state.is_terminal() {
                continue;
            }
            let binding = next.danmaku_bindings[index].clone();
            let sealed = record.state == SegmentXmlState::Sealed;
            let error = if sealed {
                None
            } else {
                Some(record_failure_text(record.failure.as_ref()))
            };
            if let Some(media) = next
                .media_files
                .iter_mut()
                .find(|media| media.id == binding.xml_media_id)
            {
                if !media.state.is_terminal() {
                    if matches!(media.state, MediaFileState::Opening | MediaFileState::Writing) {
                        let _ = media.begin_finalizing();
                    }
                    if media.state == MediaFileState::Finalizing {
                        if sealed {
                            let _ = media.close(stamp, record.bytes.max(1), None);
                        } else {
                            let _ = media.fail(
                                stamp,
                                error
                                    .clone()
                                    .unwrap_or_else(|| "弹幕 XML 封存失败".to_string()),
                            );
                        }
                    }
                }
            }
            let slot = &mut next.danmaku_bindings[index];
            slot.state = if sealed {
                DanmakuBindingState::Sealed
            } else {
                DanmakuBindingState::Failed
            };
            slot.closed_at = Some(stamp);
            slot.temp_path = if record.temp_retained {
                Some(record.temp_path.to_string_lossy().into_owned())
            } else {
                None
            };
            slot.rows = record.rows;
            slot.bytes = record.bytes;
            slot.dropped_rows = if sealed { 0 } else { record.rows };
            slot.from_buffer_rows = record.from_buffer_rows;
            slot.first_event_seq = record.first_event_seq;
            slot.last_event_seq = record.last_event_seq;
            slot.by_kind = map_kind_counts(&record.by_kind);
            slot.error = error.clone();
            let event_ref = slot.clone();
            let video_path = record.video_path.to_string_lossy().into_owned();
            let xml_path = record.xml_path.to_string_lossy().into_owned();
            events.push(binding_event(
                &event_ref,
                &video_path,
                &xml_path,
                record.rows,
                if sealed { 0 } else { record.rows },
                error.clone(),
                stamp,
            ));
            if let Some(error) = &error {
                errors.push(format!(
                    "弹幕 XML 封存失败（视频 {} → {}）：{error}",
                    record.video_path.display(),
                    record.xml_path.display()
                ));
            }
            changed = true;
        }
        if let Some(stats) = &stats {
            if let Some(session) = next
                .danmaku_sessions
                .iter_mut()
                .find(|session| session.id == danmaku_session_id)
            {
                if session.stats != *stats {
                    session.stats = stats.clone();
                    changed = true;
                }
            }
        }
        if changed {
            #[cfg(test)]
            let forced_failure = {
                let remaining = inner.test_fail_record_applies.load(Ordering::SeqCst);
                if remaining > 0 {
                    inner
                        .test_fail_record_applies
                        .store(remaining - 1, Ordering::SeqCst);
                    true
                } else {
                    false
                }
            };
            #[cfg(not(test))]
            let forced_failure = false;
            let save_result: Result<(), String> = if forced_failure {
                Err("测试注入：弹幕终结记录保存失败".to_string())
            } else {
                next.save(&inner.data_dir)
                    .map_err(|err| err.to_string())
            };
            match save_result {
                Ok(()) => {
                    *store = next;
                    persisted = true;
                }
                Err(err) => {
                    errors.push(format!("保存弹幕绑定终结状态失败：{err}"));
                    save_failed = true;
                }
            }
        }
    }
    if persisted {
        inner.bump();
        for event in events {
            publish_danmaku_event(inner, event);
        }
    }
    for error in errors {
        inner.note_error(error);
    }
    // A failed store write must keep the drained records for a retry; every
    // other outcome (including no changes) is final.
    !save_failed
}

/// Publish one internal `DanmakuFileClosed` event and surface subscriber
/// failures through the visible error state (the same policy as recording
/// events).
fn publish_danmaku_event(inner: &Arc<Inner>, event: DanmakuFileClosed) {
    let report = inner.event_hub.publish(&LoomEvent::Danmaku(event));
    if report.failed > 0 {
        let detail = if report.failures.is_empty() {
            String::new()
        } else {
            format!("：{}", report.failures.join("；"))
        };
        inner.note_error(format!(
            "弹幕文件关闭事件有 {} 个订阅者处理失败{detail}",
            report.failed
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bililiveloom_danmaku::DanmakuEventKind;
    use crate::recording::DanmakuSession;

    fn chat(tick: u64) -> DanmakuEvent {
        DanmakuEvent {
            kind: DanmakuEventKind::Chat {
                text: format!("row-{tick}"),
                uid: 1,
                username: "u".into(),
                color: 0xffffff,
                mode: 1,
                font_size: 25,
                sent_at_ms: Some(1_000 + tick as i64),
            },
            recv_tick_ms: tick,
            recv_unix_ms: 1_000 + tick as i64,
            server_ts_ms: Some(1_000 + tick as i64),
            transport_epoch: 1,
            transport_seq: tick,
            raw: None,
        }
    }

    #[test]
    fn ingress_ring_is_bounded_drops_oldest_and_counts_drops() {
        let ingress = Ingress::new(4);
        for tick in 1..=6 {
            assert!(ingress.push(chat(tick)));
        }
        assert_eq!(ingress.pending(), 4, "queue never exceeds the configured bound");
        assert_eq!(ingress.dropped.load(Ordering::SeqCst), 2, "every overflow row is counted");
        let popped: Vec<u64> = ingress
            .pop_batch(10)
            .iter()
            .map(|event| event.recv_tick_ms)
            .collect();
        assert_eq!(popped, vec![3, 4, 5, 6], "oldest rows are dropped, newest kept");
        assert!(ingress.push(chat(7)));
        ingress.stop_accepting();
        assert!(!ingress.push(chat(8)), "rows are refused after the transport stops");
        assert_eq!(ingress.pending(), 1);
    }

    #[test]
    fn l1_barrier_target_is_bounded_under_a_continuous_producer() {
        let ingress = Ingress::new(16);
        for tick in 1..=3 {
            assert!(ingress.push(chat(tick)));
        }
        // A barrier snapshots the rows accepted so far as its exclusive target.
        let target = ingress.enqueued_total();
        // The producer keeps adding rows after the snapshot.
        for tick in 4..=8 {
            assert!(ingress.push(chat(tick)));
        }
        let first: Vec<u64> = ingress
            .pop_batch_until(target, 2)
            .iter()
            .map(|event| event.recv_tick_ms)
            .collect();
        assert_eq!(first, vec![1, 2]);
        let second: Vec<u64> = ingress
            .pop_batch_until(target, 10)
            .iter()
            .map(|event| event.recv_tick_ms)
            .collect();
        assert_eq!(second, vec![3]);
        assert!(
            ingress.pop_batch_until(target, 10).is_empty(),
            "rows enqueued after the barrier target are never waited for, so the barrier terminates"
        );
        assert_eq!(ingress.pending(), 5, "rows after the target stay queued for the next batch");
        let target2 = ingress.enqueued_total();
        assert_eq!(ingress.pop_batch_until(target2, 10).len(), 5);
    }

    #[test]
    fn transport_config_attaches_credentials_only_when_leased_and_keeps_fallback() {
        let capture = SessionCaptureOptions::new(5440, "live-1", CrateCaptureOptions::default());
        // Anonymous session: no credentials, fallback still on, no caller identity.
        let anonymous = transport_config(&capture, None, None);
        assert!(anonymous.credentials.is_none());
        assert!(anonymous.credential_refresher.is_none());
        assert!(anonymous.anonymous_fallback, "one-time anonymous fallback is always enabled");
        assert!(anonymous.identity.token.is_empty(), "the core never supplies a pre-fetched token");

        // Authenticated lease: credentials are attached to the transport config,
        // the fallback remains enabled, and Debug stays redacted.
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=42; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        let refresher = LiveCredentialRefresher::new(|| None);
        let authenticated =
            transport_config(&capture, Some(credentials.clone()), Some(refresher));
        let attached = authenticated
            .credentials
            .as_ref()
            .expect("a usable lease must attach credentials to the transport config");
        assert_eq!(attached.uid(), 42);
        assert!(authenticated.anonymous_fallback, "fallback is not configurable");
        assert!(authenticated.identity.token.is_empty());
        assert!(
            authenticated.credential_refresher.is_some(),
            "an authenticated lease's refresher must be attached"
        );
        let debug = format!("{authenticated:?}");
        assert!(debug.contains("<callback>"), "{debug}");
        assert!(!debug.contains("FIXTURE_SESSDATA_VALUE"), "{debug}");
        assert!(!debug.contains("FIXTURE-BUVID3-infoc"), "{debug}");

        // No refresher supplied (for example a core-side anonymous/degraded
        // start): none is invented by transport_config.
        let without_refresher = transport_config(&capture, Some(credentials), None);
        assert!(without_refresher.credential_refresher.is_none());
        assert!(!format!("{without_refresher:?}").contains("<callback>"));
    }

    fn lease_test_account(id: &str, uid: u64, status: &str) -> crate::models::Account {
        crate::models::Account {
            id: id.into(),
            platform: crate::models::AccountPlatform::Bilibili,
            provider: crate::models::AccountProvider::Biliup,
            backend_key: "main".into(),
            uid: Some(uid),
            nickname: "fixture".into(),
            avatar: String::new(),
            status: status.into(),
            expires_at: None,
            expires_at_iso: None,
            active: false,
            has_access_token: true,
            last_synced_at: None,
        }
    }

    struct LeaseTestProvider(
        Result<DanmakuCredentials, crate::recording_credentials::CredentialError>,
    );

    impl crate::recording_credentials::RecordingCredentialProvider for LeaseTestProvider {
        fn load(
            &self,
            _backend_key: &str,
            _expected_uid: u64,
        ) -> Result<DanmakuCredentials, crate::recording_credentials::CredentialError> {
            self.0.clone()
        }
    }

    #[test]
    fn refresher_is_provided_only_for_an_authenticated_lease() {
        use crate::recording_credentials::resolve_danmaku_credential_lease;
        let provider = LeaseTestProvider(Ok(DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=42; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap()));
        let accounts = vec![lease_test_account("acct-main", 42, "valid")];

        let authenticated =
            resolve_danmaku_credential_lease("acct-main", &accounts, Some(&provider));
        let (credentials, auth) = authenticated.into_parts();
        assert_eq!(auth.mode, DanmakuAuthMode::Authenticated);
        let source = credential_refresher_source(credentials.as_ref(), &auth)
            .expect("an authenticated lease is the only source of a refresher");
        assert_eq!(source, ("acct-main".to_string(), 42));

        let anonymous = resolve_danmaku_credential_lease("", &accounts, Some(&provider));
        let (credentials, auth) = anonymous.into_parts();
        assert!(credentials.is_none());
        assert!(
            credential_refresher_source(credentials.as_ref(), &auth).is_none(),
            "anonymous leases get no refresher"
        );

        let degraded =
            resolve_danmaku_credential_lease("deleted-account", &accounts, Some(&provider));
        let (credentials, auth) = degraded.into_parts();
        assert_eq!(auth.mode, DanmakuAuthMode::Degraded);
        assert!(credentials.is_none());
        assert!(
            credential_refresher_source(credentials.as_ref(), &auth).is_none(),
            "degraded-at-start leases get no refresher"
        );

        // An Authenticated snapshot without credentials, without an account id,
        // or with only whitespace never yields a refresher source.
        let mut auth_only = DanmakuAuthSnapshot {
            mode: DanmakuAuthMode::Authenticated,
            account_id: Some("acct-main".into()),
            account_label: None,
            degraded_reason: None,
        };
        assert!(credential_refresher_source(None, &auth_only).is_none());
        let credentials = DanmakuCredentials::from_cookie(
            "SESSDATA=FIXTURE_SESSDATA_VALUE; DedeUserID=42; buvid3=FIXTURE-BUVID3-infoc",
        )
        .unwrap();
        auth_only.account_id = None;
        assert!(credential_refresher_source(Some(&credentials), &auth_only).is_none());
        auth_only.account_id = Some("   ".into());
        assert!(credential_refresher_source(Some(&credentials), &auth_only).is_none());
    }

    #[test]
    fn crate_degrade_reasons_map_to_fixed_persisted_codes() {
        assert_eq!(
            persisted_auth_degrade_reason(Some(LiveAuthDegradeReason::CredentialUnavailable)),
            DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE
        );
        assert_eq!(
            persisted_auth_degrade_reason(Some(LiveAuthDegradeReason::TokenFetchFailed)),
            DANMAKU_AUTH_DEGRADED_AUTH_FAILED
        );
        assert_eq!(
            persisted_auth_degrade_reason(Some(LiveAuthDegradeReason::AuthRejected)),
            DANMAKU_AUTH_DEGRADED_AUTH_FAILED
        );
        assert_eq!(
            persisted_auth_degrade_reason(None),
            DANMAKU_AUTH_DEGRADED_AUTH_FAILED
        );
    }

    #[test]
    fn reported_auth_records_first_degrade_reason_in_refresh_and_final_merge() {
        let options = DanmakuCaptureOptions::default();
        let fresh_row = |auth: DanmakuAuthMode, reason: Option<&str>| {
            let mut row = DanmakuSession::new("ds-1", "live-1", 5440, options.clone(), Utc::now());
            row.auth = auth;
            row.auth_degraded_reason = reason.map(str::to_string);
            row
        };
        // Both the periodic status refresh and stop_session's final merge go
        // through this mapping and then apply_reported_auth.
        let credential_unavailable =
            persisted_auth_degrade_reason(Some(LiveAuthDegradeReason::CredentialUnavailable));
        let auth_failed =
            persisted_auth_degrade_reason(Some(LiveAuthDegradeReason::AuthRejected));
        let token_failed =
            persisted_auth_degrade_reason(Some(LiveAuthDegradeReason::TokenFetchFailed));
        assert_eq!(
            credential_unavailable,
            DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE
        );
        assert_eq!(auth_failed, DANMAKU_AUTH_DEGRADED_AUTH_FAILED);
        assert_eq!(token_failed, DANMAKU_AUTH_DEGRADED_AUTH_FAILED);

        // Periodic refresh reports a re-lease failure.
        let mut refresh_row = fresh_row(DanmakuAuthMode::Authenticated, None);
        apply_reported_auth(
            &mut refresh_row,
            DanmakuAuthMode::Degraded,
            Some(credential_unavailable),
        );
        assert_eq!(refresh_row.auth, DanmakuAuthMode::Degraded);
        assert_eq!(
            refresh_row.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        // Degraded is sticky, and the first reason wins on later reports.
        apply_reported_auth(&mut refresh_row, DanmakuAuthMode::Anonymous, None);
        assert_eq!(refresh_row.auth, DanmakuAuthMode::Degraded);
        apply_reported_auth(
            &mut refresh_row,
            DanmakuAuthMode::Degraded,
            Some(auth_failed),
        );
        assert_eq!(refresh_row.auth, DanmakuAuthMode::Degraded);
        assert_eq!(
            refresh_row.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );

        // Final merge at stop reports a server auth rejection / token failure.
        let mut stop_row = fresh_row(DanmakuAuthMode::Authenticated, None);
        apply_reported_auth(&mut stop_row, DanmakuAuthMode::Degraded, Some(auth_failed));
        assert_eq!(stop_row.auth, DanmakuAuthMode::Degraded);
        assert_eq!(
            stop_row.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_AUTH_FAILED)
        );
        // Final merge at stop reports a re-lease failure.
        let mut stop_release_row = fresh_row(DanmakuAuthMode::Authenticated, None);
        apply_reported_auth(
            &mut stop_release_row,
            DanmakuAuthMode::Degraded,
            Some(credential_unavailable),
        );
        assert_eq!(
            stop_release_row.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );

        // A core-side start-time degrade already has its reason; a crate
        // Anonymous report or a later different reason must not overwrite it.
        let mut start_degraded = fresh_row(
            DanmakuAuthMode::Degraded,
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE),
        );
        apply_reported_auth(&mut start_degraded, DanmakuAuthMode::Anonymous, None);
        assert_eq!(start_degraded.auth, DanmakuAuthMode::Degraded);
        assert_eq!(
            start_degraded.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        apply_reported_auth(
            &mut start_degraded,
            DanmakuAuthMode::Degraded,
            Some(auth_failed),
        );
        assert_eq!(
            start_degraded.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );

        // No crate reason: the historical fixed auth_failed fallback is kept.
        let mut legacy = fresh_row(DanmakuAuthMode::Authenticated, None);
        apply_reported_auth(
            &mut legacy,
            DanmakuAuthMode::Degraded,
            Some(persisted_auth_degrade_reason(None)),
        );
        assert_eq!(
            legacy.auth_degraded_reason.as_deref(),
            Some(DANMAKU_AUTH_DEGRADED_AUTH_FAILED)
        );
    }

    #[test]
    fn merged_auth_mode_is_downgrade_only_and_degrade_is_sticky() {
        use DanmakuAuthMode::{Anonymous, Authenticated, Degraded};
        let merge = DanmakuRuntime::merge_auth_mode;
        assert_eq!(merge(Anonymous, Anonymous), Anonymous);
        assert_eq!(merge(Authenticated, Authenticated), Authenticated);
        // A crate-side fallback degrades the persisted row permanently.
        assert_eq!(merge(Authenticated, Degraded), Degraded);
        // A core-side load failure is persisted as Degraded while the crate
        // (correctly) reports the anonymous transport it actually runs: the
        // crate's Anonymous status must not overwrite that degrade.
        assert_eq!(merge(Degraded, Anonymous), Degraded);
        assert_eq!(merge(Degraded, Authenticated), Degraded);
        assert_eq!(merge(Degraded, Degraded), Degraded);
    }

    #[test]
    fn persisted_transport_errors_are_fixed_categories_without_reflected_credentials() {
        const SESSDATA: &str = "FIXTURE_REFLECTED_SESSDATA_9c3e";
        const REFRESH: &str = "FIXTURE_REFLECTED_REFRESH_5a1f";
        let reflected = format!("cookie=SESSDATA={SESSDATA}; refresh={REFRESH}");
        let reasons = [
            (LiveDisconnectReason::Token(reflected.clone()), "token_error"),
            (LiveDisconnectReason::Connection(reflected.clone()), "connection_error"),
            (LiveDisconnectReason::Protocol(reflected.clone()), "protocol_error"),
            (LiveDisconnectReason::Internal(reflected.clone()), "internal_error"),
            (LiveDisconnectReason::UpstreamClosed, "upstream_closed"),
            (LiveDisconnectReason::IdleTimeout, "idle_timeout"),
            (LiveDisconnectReason::AuthRejected { code: -101 }, "auth_rejected:-101"),
        ];
        for (reason, expected) in reasons {
            let text = persisted_transport_error(&reason);
            assert_eq!(text, expected);
            assert!(!text.contains(SESSDATA), "persisted error leaked a cookie: {text}");
            assert!(!text.contains(REFRESH), "persisted error leaked a refresh token: {text}");
            assert!(text.len() <= 32, "persisted error must stay a short fixed category: {text}");
        }
        // A server message reflected into an auth-error-ish string can only
        // reach the row through this category, never verbatim.
        let row = DanmakuSession::new(
            "ds-error",
            "live-error",
            5440,
            DanmakuCaptureOptions::default(),
            Utc::now(),
        );
        let mut row = row;
        row.last_error = Some(persisted_transport_error(&LiveDisconnectReason::Token(reflected)));
        let json = serde_json::to_string(&row).unwrap();
        assert!(!json.contains(SESSDATA) && !json.contains(REFRESH), "{json}");
    }
}
