//! Application backend: durable stores, queue scheduling, WebHook ingestion,
//! recorder supervision and the facade used by the desktop UI.

use crate::accounts;
use crate::automation::{plan_action, rule_matches, RuleEffect};
use crate::bili_api::{fetch_room_info, parse_room_reference};
use crate::biliup;
use crate::embedded_engine;
use crate::engine_routing;
use crate::events::{EventHub, EventSource, LoomEvent, RecordingEvent, SubscriptionId};
use crate::ffmpeg_recorder::{self, RecordingNameContext};
use crate::fsutil::{ensure_dir, read_json_or_default, write_json};
use crate::media::MediaInfo;
use crate::models::*;
use crate::notifications;
use crate::process::CancelToken;
use crate::recording;
use crate::tasks::{run_task, validate_io_targets, TaskRunResult};
use crate::tools::{self, ResolvedTools};
use crate::webhook::{BLREC_WEBHOOK_PATH, CUSTOM_WEBHOOK_PATH, DDTV_WEBHOOK_PATH, ONELIVEREC_WEBHOOK_PATH, WebhookServer};
use crate::webhook_events::{
    normalize_blrec_webhook, normalize_custom_webhook, normalize_ddtv_webhook, normalize_oneliverec_webhook,
    normalize_webhook, WebhookBatch,
};
use crate::webhook_ledger::WebhookLedger;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(test)]
use std::sync::Condvar;
use std::thread;
use std::time::{Duration, Instant};

type Notifier = Arc<dyn Fn() + Send + Sync>;

/// Grace period after an external BililiveRecorder WebHook SessionEnded while
/// waiting for late FileClosed events. BililiveRecorder documents that event
/// order is not guaranteed; a missing close settles through this timer or
/// recovery.
const BILILIVE_END_GRACE: Duration = Duration::from_secs(120);
const RECORDING_MAINTENANCE_INTERVAL: Duration = Duration::from_secs(15);
/// Upper bound for the background completion path that owns a size-splitter
/// pipeline after a stop/cancel drain timeout. The child is already gone, so
/// the only remaining work is at most the remux worker's current job plus its
/// bounded queue (3 jobs × 120 s `REMUX_TIMEOUT`) and pump drain; 390 s leaves
/// a 30 s margin. If even that is exceeded the rows stay open for startup
/// recovery rather than being closed from incomplete files.
const SPLIT_BACKGROUND_COMPLETION_WAIT: Duration = Duration::from_secs(390);

#[derive(Default)]
pub(crate) struct TasksState {
    pub tasks: Vec<TaskSnapshot>,
}

struct RecorderRuntime {
    cached: RecorderCached,
}

struct FfmpegActive {
    /// External FFmpeg/mesio child process, or the in-process embedded
    /// BililiveRecorder session. FFmpeg/mesio never run in-process.
    runtime: ActiveRuntime,
    room_id: u32,
    output: PathBuf,
    /// Effective segmentation mode actually used by this runtime. Size is
    /// implemented for every engine: embedded natively, FFmpeg and mesio
    /// through the host FLV-pipe splitter (`split` below).
    segment_mode: RecorderSegmentMode,
    /// Resolved output container for FFmpeg/mesio segment discovery. The
    /// embedded engine is always FLV.
    output_container: ffmpeg_recorder::OutputContainer,
    engine: RecorderEngine,
    /// Engine the room/global configuration asked for. Differs from `engine`
    /// only on a one-time FFmpeg fallback.
    requested_engine: RecorderEngine,
    /// Why FFmpeg replaced `requested_engine`; `None` for a normal attempt.
    fallback_reason: Option<String>,
    /// Trigger that started the attempt. Kept as evidence and to identify
    /// whether this is a manual chain; fallback no longer re-checks auto
    /// record/monitor window/title keywords for an already-started chain.
    trigger: recording::AttemptTrigger,
    session_id: String,
    started_at: chrono::DateTime<chrono::Utc>,
    http_fallback: bool,
    started_emitted: bool,
    /// Recording-domain entity ids for this process attempt.
    attempt_id: String,
    media_id: String,
    /// Absolute output root captured when this attempt started. Events for
    /// this attempt must use it even if the room config changes meanwhile.
    records_root: PathBuf,
    /// Content configuration frozen when this attempt's recording session
    /// started. Runtime fallback, HTTPS->HTTP retry decisions, save_cover and
    /// immediate-retry decisions use this snapshot, not current settings.
    config: recording::AttemptConfigSnapshot,
    /// Facts observed from the embedded engine's event callback. `None` for
    /// external processes.
    native_report: Option<embedded_engine::NativeReportHandle>,
    /// A native session that did not finish within the bounded stop window.
    /// Its files must not be finalized/renamed while it may still write.
    stop_incomplete: bool,
    /// Host FLV-pipe size splitter pipeline for FFmpeg/mesio Size recordings.
    /// `None` for Off/Time and embedded runtimes.
    split: Option<crate::split_recording::SplitRecording>,
}

/// A started host size-splitter pipeline registered with the backend so
/// startup cleanup can never remove intermediates a live or detached pipeline
/// is still reading/writing. Entries are pruned once their snapshot finishes.
struct SplitPipeline {
    intermediate_dir: PathBuf,
    snapshot: crate::split_recording::SplitSnapshotHandle,
}

/// Read-only slice of `FfmpegActive` needed to discover, register and emit
/// per-part output rows/events without holding the active map lock.
#[derive(Clone)]
struct PartContext {
    room_id: u32,
    engine: RecorderEngine,
    segment_mode: RecorderSegmentMode,
    output: PathBuf,
    output_container: ffmpeg_recorder::OutputContainer,
    session_id: String,
    attempt_id: String,
    records_root: PathBuf,
    started_at: chrono::DateTime<chrono::Utc>,
    native_report: Option<embedded_engine::NativeReportHandle>,
    /// Shared splitter snapshot for observations; `None` for Off/Time and
    /// embedded runtimes. The pump's own context carries the same handle so it
    /// can read the opened-at time of a part when applying its close.
    split: Option<crate::split_recording::SplitSnapshotHandle>,
}

impl FfmpegActive {
    fn part_context(&self) -> PartContext {
        PartContext {
            room_id: self.room_id,
            engine: self.engine,
            segment_mode: self.segment_mode,
            output: self.output.clone(),
            output_container: self.output_container,
            session_id: self.session_id.clone(),
            attempt_id: self.attempt_id.clone(),
            records_root: self.records_root.clone(),
            started_at: self.started_at,
            native_report: self.native_report.clone(),
            split: self.split.as_ref().map(|split| split.snapshot_handle()),
        }
    }

    /// True when runtime output is a set of part files rather than
    /// `FfmpegActive::output`. The embedded writer always names parts
    /// `<base>_PARTnnn.flv`; FFmpeg/mesio use `<base>_partNNN.<ext>` in Time
    /// and Size mode (Size parts come from the host FLV-pipe splitter).
    fn uses_part_files(&self) -> bool {
        self.engine == RecorderEngine::BililiveFlv
            || self.segment_mode != RecorderSegmentMode::Off
    }
}

#[derive(Debug, Clone)]
struct PartObservation {
    path: PathBuf,
    index: Option<u32>,
    opened_at: chrono::DateTime<chrono::Utc>,
    /// Whether the runtime has finished writing this part (still the current
    /// part for an external segmenter is open until superseded or exit).
    close: bool,
    size: u64,
    /// An empty/metadata-only part: never a video media row and never an XML
    /// file, but still the transient danmaku actor target so rows buffered for
    /// it are discarded and counted (R4).
    empty: bool,
    /// Where the segment's danmaku anchor tick was taken from.
    anchor_quality: recording::DanmakuAnchorQuality,
    /// Media duration reported by the splitter (size parts). `None` for
    /// runtimes without an authoritative media duration; those fall back to
    /// wall-clock open/close time when the row is closed.
    duration_ms: Option<u64>,
    /// A previously closed part whose final file is gone (or no longer a
    /// non-empty regular file). Rows must be marked Missing, not counted.
    missing: bool,
}

#[derive(Debug, Default, Clone, Copy)]
struct PartSummary {
    valid_count: usize,
    total_bytes: u64,
}

#[derive(Debug, Default, Clone)]
struct PartReconcile {
    created: bool,
    closed_now: bool,
    media_id: String,
    closed_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Upper bound on retained unfinished-finish records. A finish is retried
/// until it completes; old entries are dropped (with a visible error) only if
/// the store has been rejecting writes across this many distinct attempts.
const MAX_PENDING_FINISHES: usize = 64;

/// One attempt whose `recording_finish_ffmpeg_attempt` could not be completed
/// yet (for example a terminal XML record is still waiting for a store write).
/// Retried by the supervisor; the attempt stays non-terminal and the session
/// stays open until the retry succeeds, so nothing is lost or wedged.
#[derive(Debug, Clone)]
struct PendingFinish {
    room_id: u32,
    attempt_id: String,
    session_id: String,
    user_stopped: bool,
    end_session: bool,
}

enum ActiveRuntime {
    /// FFmpeg or mesio external recorder.
    Process(Child),
    /// Embedded BililiveRecorder session (in-process).
    Embedded(embedded_engine::NativeRecorder),
    /// Native handle already joined or detached; only metadata remains.
    Reaped,
}

fn stop_orphan_runtime(runtime: ActiveRuntime) -> Option<String> {
    match runtime {
        ActiveRuntime::Process(mut child) => {
            crate::process::kill_tree(&mut child);
            let _ = child.wait();
            None
        }
        ActiveRuntime::Embedded(recorder) => match recorder.join_within(Duration::from_secs(2)) {
            Ok(error) => error,
            Err(err) => Some(err),
        },
        ActiveRuntime::Reaped => None,
    }
}

fn join_embedded_runtime(proc: &mut FfmpegActive, timeout: Duration) -> Option<String> {
    if !matches!(proc.runtime, ActiveRuntime::Embedded(_)) {
        return None;
    }
    let runtime = std::mem::replace(&mut proc.runtime, ActiveRuntime::Reaped);
    if let ActiveRuntime::Embedded(recorder) = runtime {
        match recorder.join_within(timeout) {
            Ok(error) => error,
            Err(err) => {
                proc.stop_incomplete = true;
                Some(err)
            }
        }
    } else {
        None
    }
}

/// One process attempt routed to an explicit engine. `session_id` is set only
/// when this is a runtime fallback that must continue the existing LiveSession.
struct AttemptRoute {
    engine: RecorderEngine,
    requested_engine: RecorderEngine,
    fallback_reason: Option<String>,
    session_id: Option<String>,
    trigger: recording::AttemptTrigger,
    /// Stream choice already fetched and validated by fallback preflight.
    prefetched_choice: Option<ffmpeg_recorder::StreamChoice>,
}

/// A start failure that can be handed to the fallback policy, or a fatal
/// configuration/storage error that must be reported as-is.
enum StartAttemptError {
    Fallback(engine_routing::FallbackReason),
    Fatal(String),
    Cancelled,
}

impl StartAttemptError {
    fn fallback(code: &'static str, message: impl Into<String>) -> Self {
        Self::Fallback(engine_routing::FallbackReason::new(code, message))
    }

    fn message(&self) -> &str {
        match self {
            Self::Fallback(reason) => &reason.message,
            Self::Fatal(message) => message,
            Self::Cancelled => "录制启动已取消",
        }
    }
}

/// One in-flight start/fallback preparation for a room. The reservation makes
/// the room visible to stop/remove/shutdown during blocking live-confirm and
/// play-info work, before any runtime exists. It also counts toward the
/// concurrency limit so two concurrent starts cannot both spawn.
struct StartReservation {
    token: u64,
    cancelled: std::sync::Arc<AtomicBool>,
    /// Whether the in-flight start belongs to an explicit manual chain.
    /// Turning auto-record off cancels only non-manual preparations.
    manual: bool,
    /// A runtime fallback that continues an already-active chain. Turning
    /// auto-record off must not cancel it; stop/remove/shutdown/barrier still do.
    fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartAcquireError {
    /// The room is recording or another start/fallback preparation is in flight.
    Busy,
    /// The active + reserved recording count has reached the configured limit.
    Concurrency(usize),
}

/// RAII reservation guard. Dropping it releases the reservation unless the
/// start was committed into `ffmpeg_active` or explicitly released.
struct StartGuard {
    backend: Backend,
    room_id: u32,
    token: u64,
    generation: u64,
    /// Monitor-state generation when this start was approved. An automatic
    /// start whose room generation changed since then is cancelled at commit.
    monitor_generation: u64,
    cancelled: std::sync::Arc<AtomicBool>,
    finished: bool,
}

impl StartGuard {
    /// True when intent changed while preparation was in flight: stop marker,
    /// shutdown, a new engine generation, room removal, or direct cancellation.
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
            || self.backend.inner.shutting_down.load(Ordering::SeqCst)
            || self.backend.inner.recorder_stopping.load(Ordering::SeqCst) > 0
            || self.backend.inner.engine_generation.load(Ordering::SeqCst) != self.generation
            || lock(&self.backend.inner.ffmpeg_manual_stop).contains_key(&self.room_id)
            || !lock(&self.backend.inner.ffmpeg_rooms)
                .iter()
                .any(|room| room.room_id == self.room_id)
    }

    fn release(&mut self) {
        if self.finished {
            return;
        }
        let mut reservations = lock(&self.backend.inner.start_reservations);
        if reservations
            .get(&self.room_id)
            .is_some_and(|reservation| reservation.token == self.token)
        {
            reservations.remove(&self.room_id);
        }
        self.finished = true;
    }
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Keeps the whole supervisor in a "stopping" state while stop_recorder_inner
/// waits for active runtimes. A tick that already passed the running/generation
/// checks must not begin or commit a new start during that wait.
struct RecorderStoppingGuard<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> RecorderStoppingGuard<'a> {
    fn new(counter: &'a std::sync::atomic::AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for RecorderStoppingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Test seam that pauses start preparation after the reservation is taken:
/// either before a play-info fetch or, for a runtime fallback, after the
/// preferred runtime was removed and before the blocking live confirmation.
/// It lets tests drive stop/remove/shutdown exactly in those hand-off windows.
#[cfg(test)]
struct StartProbe {
    entered: Mutex<bool>,
    release: Mutex<bool>,
    entered_cv: Condvar,
    release_cv: Condvar,
}

#[cfg(test)]
impl StartProbe {
    fn new() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            entered: Mutex::new(false),
            release: Mutex::new(false),
            entered_cv: Condvar::new(),
            release_cv: Condvar::new(),
        })
    }

    fn block(&self) {
        {
            let mut entered = lock(&self.entered);
            *entered = true;
            self.entered_cv.notify_all();
        }
        let mut release = lock(&self.release);
        while !*release {
            release = self.release_cv.wait(release).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn wait_entered(&self) {
        let mut entered = lock(&self.entered);
        while !*entered {
            entered = self.entered_cv.wait(entered).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn release(&self) {
        let mut release = lock(&self.release);
        *release = true;
        self.release_cv.notify_all();
    }
}

/// Processed-event claim for one automation rule. The claim is removed again
/// if rule processing unwinds (panic), so a crashing action cannot consume the
/// event silently; `committed` is set once the run record has been stored.
struct AutomationClaim<'a> {
    inner: &'a Arc<Inner>,
    key: String,
    committed: bool,
}

impl Drop for AutomationClaim<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut store = lock(&self.inner.automation);
        if let Some(position) = store.processed.iter().position(|key| key == &self.key) {
            store.processed.remove(position);
            let _ = self.inner.persist_automation(&store);
        }
    }
}

/// Shared backend state. Background workers and the WebHook listener keep a
/// clone of the outer `Backend`; the server handler uses a `Weak` reference so
/// closing the last Backend can tear the listener down.
pub(crate) struct Inner {
    pub(crate) data_dir: PathBuf,
    /// Exclusive OS-level lock on the data directory for this Backend's
    /// lifetime. A second process must not run startup recovery against live
    /// files or overwrite the domain store.
    _instance_lock: fs::File,
    revision: AtomicU64,
    notifier: Mutex<Option<Notifier>>,
    pub(crate) settings: Mutex<Settings>,
    /// Non-secret account metadata. Credentials remain in the auth provider.
    pub(crate) accounts: Mutex<AccountStore>,
    /// Serializes account-list mutations. Provider CLI calls are slow, and a
    /// concurrent refresh must never resurrect an account deleted meanwhile.
    accounts_op_lock: Mutex<()>,
    /// Aliases whose login console is still open. Cleared by the child waiter
    /// and on refresh, so a double click cannot overwrite fresh credentials.
    pending_account_logins: Mutex<HashSet<String>>,
    /// True when startup paused new work because legacy account references
    /// could not be resolved. A successful account refresh retries them.
    legacy_account_block: AtomicBool,
    pub(crate) tasks: Mutex<TasksState>,
    pub(crate) presets: Mutex<PresetStore>,
    /// Bounded, metadata-only idempotency ledger for accepted WebHook events.
    /// Full events (including `raw`) are only held in memory for the EventHub
    /// fan-out and are never persisted.
    pub(crate) webhook_ledger: Mutex<WebhookLedger>,
    pub(crate) automation: Mutex<AutomationStore>,
    pub(crate) inbox: Mutex<InboxStore>,
    pub(crate) subscriptions: Mutex<SubscriptionStore>,
    pub(crate) event_hub: EventHub,
    recorder: Mutex<RecorderRuntime>,
    recorder_op_lock: Mutex<()>,
    /// Rooms managed by the in-process FFmpeg live recorder.
    ffmpeg_rooms: Mutex<Vec<FfmpegManagedRoom>>,
    /// New recording-domain store. `None` means it failed to load; the legacy
    /// recorder must continue to work in that case and must never overwrite
    /// the unreadable file. The supervisor writes through this handle as the
    /// engine is migrated onto the new entity model.
    pub(crate) recording_store: Mutex<Option<recording::RecordingStore>>,
    /// Session-bound danmaku runtimes keyed by `LiveSession.id`. At most one
    /// `DanmakuSession`/socket/actor exists per recording LiveSession and it
    /// survives segment switches, retries and engine fallback (R1).
    pub(crate) danmaku_runtimes:
        Mutex<HashMap<String, Arc<crate::danmaku_binding::DanmakuRuntime>>>,
    /// Drained terminal XML records whose store write has not succeeded yet.
    /// Kept on the backend (not on one runtime) so `stop_session` removing the
    /// runtime cannot drop them; bounded by the dispatcher and retried by
    /// dispatcher passes, finish/stop paths and the supervisor tick.
    pub(crate) pending_terminal_records: Mutex<Vec<bililiveloom_danmaku::SegmentXmlRecord>>,
    /// Attempts whose finish could not complete yet (for example terminal XML
    /// records still waiting for a store write). Retried by the supervisor tick
    /// and by refresh/start; bounded and deduplicated by attempt id.
    pending_finishes: Mutex<Vec<PendingFinish>>,
    /// Serializes supervisor reconcile/finalize/open-binding work with
    /// `recording_finish_ffmpeg_attempt`, so a tick cannot create a video row
    /// or binding for an attempt after Phase 2 of its finish.
    finish_lock: Mutex<()>,
    ffmpeg_active: Mutex<HashMap<u32, FfmpegActive>>,
    /// Starts/fallbacks in preparation, before they have an active runtime.
    start_reservations: Mutex<HashMap<u32, StartReservation>>,
    next_start_token: AtomicU64,
    #[cfg(test)]
    test_start_gate: Mutex<Option<std::sync::Arc<StartProbe>>>,
    /// Test-only gate at the whole-cache snapshot point of the supervisor tick,
    /// so an auto-record switch can be driven while a tick is in flight.
    #[cfg(test)]
    test_tick_gate: Mutex<Option<std::sync::Arc<StartProbe>>>,
    /// Test-only gate before the blocking `ffmpeg_stop_active` wait of
    /// `stop_room_recording`, so an auto-record switch can race the stop.
    #[cfg(test)]
    test_stop_gate: Mutex<Option<std::sync::Arc<StartProbe>>>,
    ffmpeg_manual_stop: Mutex<HashMap<u32, ()>>,
    /// Rooms whose auto-record switch was just turned on: automatic start is
    /// refused until a successful poll under the current monitor generation
    /// completes, so a stale cached live observation cannot auto-start.
    auto_start_pending_poll: Mutex<HashSet<u32>>,
    ffmpeg_retry_at: Mutex<HashMap<u32, chrono::DateTime<chrono::Utc>>>,
    ffmpeg_tick_lock: Mutex<()>,
    /// Serializes user/API auto-record switch mutations against the start gate
    /// and start commit, so a stale tick can never overwrite a newer switch or
    /// start a recording against it.
    monitor_transition_lock: Mutex<()>,
    /// Per-room generation bumped on every authoritative auto-record switch
    /// mutation. Supervisor decisions captured before the bump are rejected at
    /// the start gate/commit.
    monitor_generation: Mutex<HashMap<u32, u64>>,
    /// Incremented whenever the selected recorder engine is stopped/switched;
    /// supervisor threads exit when it no longer matches their generation.
    engine_generation: AtomicU64,
    /// Non-zero while the supervisor is stopping active runtimes. Start
    /// preparation/commit and ticks must not create a new runtime in that
    /// window, even if they captured the new generation.
    recorder_stopping: std::sync::atomic::AtomicUsize,
    /// Embedded `_PARTnnn` crash recovery is attempted at most once per
    /// process. After the first attempt, later supervisor restarts cannot
    /// rename files that a manual or detached native writer may still hold.
    embedded_recovery_done: AtomicBool,
    /// Leftover `.loom-split` intermediate cleanup is attempted at most once
    /// per process after an actual pass, under the same "supervisor not
    /// running" guard. Skipped calls (active runtime/reservation/detached
    /// splitter) do not consume the attempt.
    split_recovery_done: AtomicBool,
    /// Every started host size-splitter pipeline (active or detached for
    /// background completion), keyed by LiveSession id. Cleanup consults the
    /// snapshots and refuses to run while any pipeline is unfinished.
    split_pipelines: Mutex<HashMap<String, SplitPipeline>>,
    /// Set on shutdown so an in-flight auto-start cannot spawn/keep a recorder
    /// after the window has closed.
    shutting_down: AtomicBool,
    room_cache: Mutex<HashMap<u32, LiveRoomInfo>>,
    /// One-shot fallback allowances for starts that failed before a domain
    /// session existed, keyed by `room:<id>`.
    fallback_pre_start: Mutex<crate::engine::FallbackTracker>,
    /// One-shot fallback allowances for runtime failures, keyed by session id.
    fallback_session: Mutex<crate::engine::FallbackTracker>,
    /// Test-only override for the Bilibili play-info response, so supervisor
    /// routing/fallback can be exercised offline with fake binaries.
    #[cfg(test)]
    test_play_info: Mutex<Option<Value>>,
    /// Last live-status poll per room, used to honor longer per-room monitor
    /// intervals on top of the global supervisor cadence.
    room_last_poll: Mutex<HashMap<u32, Instant>>,
    /// Test-only override for the live-status poll so poll/auto-start behavior
    /// can be exercised offline. `polled_rooms` records every room the tick
    /// actually attempted to poll.
    #[cfg(test)]
    test_room_info: Mutex<Option<HashMap<u32, LiveRoomInfo>>>,
    #[cfg(test)]
    polled_rooms: Mutex<Vec<u32>>,
    /// Test-only sink for cover-download jobs, so the supervisor's
    /// save_cover decision (from the frozen snapshot) is observable without
    /// touching the network.
    #[cfg(test)]
    test_cover_jobs: Mutex<Option<Vec<(String, PathBuf)>>>,
    /// Test-only switches that simulate infrastructure failures at otherwise
    /// hard-to-reach boundaries (actor thread spawn, terminal-record save).
    #[cfg(test)]
    pub(crate) fail_danmaku_actor_spawn: AtomicBool,
    #[cfg(test)]
    pub(crate) test_fail_record_applies: std::sync::atomic::AtomicUsize,
    /// Test-only counter: make the next `times` binding-persistence writes in
    /// `open_binding_for_video` fail as if the store rejected them.
    #[cfg(test)]
    pub(crate) test_fail_binding_persists: std::sync::atomic::AtomicUsize,
    tools: Mutex<ToolsStatus>,
    webhook: Mutex<Option<WebhookServer>>,
    webhook_stopped: Mutex<WebhookStatus>,
    running: Mutex<HashMap<String, CancelToken>>,
    schedule_lock: Mutex<()>,
    live_sync_lock: Mutex<()>,
    /// Session-only queue pause. Running tasks finish; queued tasks wait.
    queue_paused: AtomicBool,
    state_error: Mutex<Option<String>>,
}

#[derive(Clone)]
pub struct Backend {
    pub(crate) inner: Arc<Inner>,
}

fn trash_meta_path(trashed: &Path) -> PathBuf {
    let parent = trashed.parent().unwrap_or_else(|| Path::new("."));
    let mut name = trashed.file_name().unwrap_or_default().to_os_string();
    name.push(".json");
    parent.join(".bltmeta").join(name)
}

fn legacy_trash_meta_path(trashed: &Path) -> PathBuf {
    let mut name = trashed.as_os_str().to_os_string();
    name.push(".bltmeta.json");
    PathBuf::from(name)
}

/// Move a file without ever replacing an existing destination. Windows uses
/// MoveFileExW WITHOUT MOVEFILE_REPLACE_EXISTING (std::fs::rename does replace
/// there); Unix uses hard_link (atomic EEXIST) then removes the source. A
/// cross-volume/unsupported fallback creates the destination with create_new
/// and only removes it on failure if this call created it.
pub(crate) fn move_no_replace(source: &Path, target: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let wide = |p: &Path| {
            let text = p.as_os_str().to_string_lossy().replace('/', "\\");
            // MoveFileExW without the extended-length prefix fails with
            // ERROR_PATH_NOT_FOUND above MAX_PATH. Apply it to absolute
            // drive/UNC paths; relative paths keep the ordinary form.
            let extended = if text.starts_with("\\\\?\\") {
                text
            } else if let Some(rest) = text.strip_prefix("\\\\") {
                format!("\\\\?\\UNC\\{rest}")
            } else if text.as_bytes().get(1) == Some(&b':') {
                format!("\\\\?\\{text}")
            } else {
                text
            };
            extended.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>()
        };
        let (src, dst) = (wide(source), wide(target));
        let ok = unsafe {
            windows_sys::Win32::Storage::FileSystem::MoveFileExW(src.as_ptr(), dst.as_ptr(), windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH)
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if !matches!(err.raw_os_error(), Some(17) | Some(50)) {
            return Err(if err.raw_os_error() == Some(183) { "目标已存在，未覆盖".to_string() } else { format!("移动失败：{err}") });
        }
        // ERROR_NOT_SAME_DEVICE / ERROR_NOT_SUPPORTED: use the safe copy fallback below.
    }
    #[cfg(not(windows))]
    {
        match std::fs::hard_link(source, target) {
            Ok(()) => {
                if let Err(err) = std::fs::remove_file(source) {
                    let _ = std::fs::remove_file(target);
                    return Err(format!("已创建目标但无法移除源：{err}"));
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Err("目标已存在，未覆盖".to_string()),
            Err(_) => {}
        }
    }
    use std::io::Write as _;
    let mut src = std::fs::File::open(source).map_err(|e| format!("打开源文件失败：{e}"))?;
    let mut dst = std::fs::OpenOptions::new().write(true).create_new(true).open(target).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists { "目标已存在，未覆盖".to_string() } else { format!("创建目标失败：{e}") }
    })?;
    if let Err(err) = std::io::copy(&mut src, &mut dst).and_then(|_| dst.flush()) {
        drop(dst);
        let _ = std::fs::remove_file(target);
        return Err(format!("复制到目标失败：{err}"));
    }
    let _ = dst.sync_all();
    drop(dst);
    drop(src);
    if let Err(err) = std::fs::remove_file(source) {
        let _ = std::fs::remove_file(target);
        return Err(format!("已复制到目标但无法移除源：{err}"));
    }
    Ok(())
}

/// Ask every active FFmpeg recorder to quit gracefully (`q\n` on stdin), wait
/// up to one shared deadline (not N × timeout), then kill and reap stragglers.
/// Display name for a supervisor-managed process engine.
fn managed_engine_label(engine: RecorderEngine) -> &'static str {
    match engine {
        RecorderEngine::Ffmpeg => "FFmpeg",
        RecorderEngine::Mesio => "mesio",
        RecorderEngine::BililiveFlv => "录播姬（内嵌引擎）",
    }
}

/// Execution gate for queued work. Saved tasks stay in the ledger; gated
/// tasks are skipped with an explanatory stage instead of being deleted.
fn task_execution_blocked(gates: &ExecutionGates, task: &TaskSnapshot) -> Option<&'static str> {
    if gates.upload_paused && matches!(&task.spec, TaskSpec::Upload(_)) {
        return Some("B 站投稿上传已暂停");
    }
    // Subscription tasks are marked automated and get a durable source label.
    // They have their own gate: an operator may re-enable generic automation
    // while subscription auto-processing is still intentionally paused.
    if gates.subscription_auto_paused
        && task.origin.as_deref().is_some_and(|origin| origin.starts_with("订阅"))
    {
        return Some("稿件订阅自动处理已暂停");
    }
    if gates.automation_paused && task.automated {
        return Some("自动化动作执行已暂停");
    }
    None
}

/// Stable prefix for room ids exposed by the supervisor's cached roster.
fn managed_engine_prefix(engine: RecorderEngine) -> &'static str {
    match engine {
        RecorderEngine::Mesio => "mesio",
        RecorderEngine::BililiveFlv => "bililive-flv",
        _ => "ffmpeg",
    }
}

/// Per-room log file prefix; `ffmpeg-recorder-<room>.log` also feeds the
/// FFmpeg-only HTTPS-fallback detection, so keep its historic name.
fn managed_engine_log_prefix(engine: RecorderEngine) -> &'static str {
    match engine {
        RecorderEngine::Mesio => "mesio-recorder",
        RecorderEngine::BililiveFlv => "bililive-flv-recorder",
        _ => "ffmpeg-recorder",
    }
}

fn existing_part_files(proc: &FfmpegActive) -> Vec<PathBuf> {
    if let Some(split) = &proc.split {
        // Size parts are known exactly from the splitter snapshot; only
        // published (closed) final files count as existing output.
        return split
            .snapshot()
            .parts
            .into_iter()
            .filter(|part| part.outcome.is_closed())
            .map(|part| part.final_path)
            .collect();
    }
    match proc.engine {
        RecorderEngine::BililiveFlv => embedded_engine::part_paths(&proc.output),
        RecorderEngine::Mesio => crate::mesio::existing_segment_outputs(&proc.output),
        RecorderEngine::Ffmpeg => {
            ffmpeg_recorder::existing_segment_outputs(&proc.output, proc.output_container)
        }
    }
}

/// Bytes written so far for an active recording, across every final part.
/// Embedded part paths are final; its progress counter covers bytes that may
/// not yet be visible in the directory listing, so use the larger value for
/// started/output-size decisions.
fn active_output_size(proc: &FfmpegActive) -> Option<u64> {
    if let Some(split) = &proc.split {
        // Accepted closed parts plus the FLV bytes of the part being written.
        // This is the splitter's own progress counter, not a directory scan;
        // for non-FLV targets it can exceed the sum of published final files
        // while a part is still pending remux.
        return Some(split.live_bytes());
    }
    let direct = fs::metadata(&proc.output).ok().map(|meta| meta.len());
    if proc.uses_part_files() {
        let mut bytes: u64 = existing_part_files(proc)
            .iter()
            .filter_map(|part| fs::metadata(part).ok().map(|meta| meta.len()))
            .sum();
        if let Some(report) = &proc.native_report {
            bytes = bytes.max(report.total_output_bytes());
        }
        if bytes > 0 {
            return Some(bytes);
        }
    }
    if direct.unwrap_or(0) > 0 {
        return direct;
    }
    direct
}

/// How long a stop/cancel waits synchronously for a size-splitter pipeline
/// (final part close + remux) before handing it to the background completion
/// path. Unit tests can shorten this through a thread-local override so the
/// timeout path is exercised without 10–15 s sleeps; production always uses
/// the caller's default.
fn split_finish_wait(default: Duration) -> Duration {
    #[cfg(test)]
    {
        if let Some(override_limit) =
            SPLIT_FINISH_WAIT_OVERRIDE.with(|limit| limit.get())
        {
            return override_limit;
        }
    }
    default
}

#[cfg(test)]
thread_local! {
    static SPLIT_FINISH_WAIT_OVERRIDE: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

/// Scoped thread-local override for [`split_finish_wait`]; restores the
/// previous value on drop.
#[cfg(test)]
struct SplitFinishWaitOverride {
    previous: Option<Duration>,
}

#[cfg(test)]
impl SplitFinishWaitOverride {
    fn set(limit: Duration) -> Self {
        let previous = SPLIT_FINISH_WAIT_OVERRIDE.with(|cell| cell.replace(Some(limit)));
        Self { previous }
    }
}

#[cfg(test)]
impl Drop for SplitFinishWaitOverride {
    fn drop(&mut self) {
        SPLIT_FINISH_WAIT_OVERRIDE.with(|cell| cell.set(self.previous));
    }
}

/// Ask every active recorder to stop, wait up to one shared deadline, then
/// kill/reap external children or join embedded sessions with a bounded extra
/// grace. Native sessions that miss the grace are detached so shutdown cannot
/// block the UI indefinitely; their files are left for the next startup's
/// crash recovery instead of being renamed while they may still be written.
fn stop_active_gracefully(procs: &mut [FfmpegActive], wait: Duration) -> Vec<String> {
    use std::io::Write as _;
    for proc in procs.iter_mut() {
        match &mut proc.runtime {
            ActiveRuntime::Process(child) => {
                if let Some(stdin) = child.stdin.as_mut() {
                    let _ = stdin.write_all(b"q\n");
                    let _ = stdin.flush();
                }
            }
            ActiveRuntime::Embedded(recorder) => recorder.stop(),
            ActiveRuntime::Reaped => {}
        }
    }
    let started = Instant::now();
    let mut alive = vec![true; procs.len()];
    loop {
        let mut remaining = 0usize;
        for (i, proc) in procs.iter_mut().enumerate() {
            if !alive[i] { continue; }
            match &mut proc.runtime {
                ActiveRuntime::Process(child) => {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        alive[i] = false;
                    } else {
                        remaining += 1;
                    }
                }
                ActiveRuntime::Embedded(recorder) => {
                    if recorder.is_finished() {
                        alive[i] = false;
                    } else {
                        remaining += 1;
                    }
                }
                ActiveRuntime::Reaped => alive[i] = false,
            }
        }
        if remaining == 0 || started.elapsed() >= wait { break; }
        thread::sleep(Duration::from_millis(50));
    }
    let mut errors = Vec::new();
    for (i, proc) in procs.iter_mut().enumerate() {
        if !alive[i] { continue; }
        match &mut proc.runtime {
            ActiveRuntime::Process(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            ActiveRuntime::Embedded(_) => {}
            ActiveRuntime::Reaped => {}
        }
    }
    // Host size-splitter drain: once the recorder process has exited, the
    // reader closes the final part and a non-FLV target may still be queued
    // for remux. Wait on one shared bounded deadline; a pipeline that misses
    // it is marked incomplete so callers skip final registration and leave
    // the rows to crash recovery instead of closing/renaming files that may
    // still be written.
    let drain_started = Instant::now();
    let drain_limit = split_finish_wait(Duration::from_secs(15));
    loop {
        let pending = procs
            .iter()
            .any(|proc| proc.split.as_ref().is_some_and(|split| !split.is_finished()));
        if !pending || drain_started.elapsed() >= drain_limit {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    for proc in procs.iter_mut() {
        if proc
            .split
            .as_ref()
            .is_some_and(|split| !split.is_finished())
            && !proc.stop_incomplete
        {
            proc.stop_incomplete = true;
            errors.push(format!(
                "直播间 {} 的大小分段收尾超时（最后一段可能仍在转封装），已转入后台等待收尾完成后登记（若进程随后退出则由下次启动恢复）",
                proc.room_id
            ));
        }
    }
    // Join every embedded session that reached completion during the shared
    // wait, and bound the extra grace for stragglers. Do this for rooms that
    // are still alive too, so a slow native stop cannot block shutdown for
    // more than the shared deadline plus this bounded join.
    for proc in procs.iter_mut() {
        if let Some(err) = join_embedded_runtime(proc, Duration::from_secs(2)) {
            errors.push(if proc.stop_incomplete {
                format!("直播间 {} 的{}", proc.room_id, err)
            } else {
                format!("内嵌录播姬停止直播间 {} 时报告错误：{err}", proc.room_id)
            });
        }
    }
    errors
}

/// Match a WebHook event's room against the configured blacklist. Accepts
/// ASCII/Chinese commas, semicolons and whitespace; `*` ignores every event.
pub fn webhook_room_blacklisted(blacklist: &str, room_id: Option<u32>) -> bool {
    let mut has_wildcard = false;
    let mut matched = false;
    for token in blacklist.split(|c: char| c == ',' || c == '，' || c == ';' || c == '；' || c.is_whitespace()).filter(|s| !s.is_empty()) {
        if token == "*" { has_wildcard = true; }
        if let Some(id) = room_id {
            if token.parse::<u32>().ok() == Some(id) { matched = true; }
        }
    }
    has_wildcard || matched
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Bounds for the startup scan that finds `.loom-split` directories under a
/// records root. Depth 16 covers any realistic name rule; the entry cap keeps
/// a pathological/very large records tree from stalling startup.
const SPLIT_CLEANUP_MAX_DEPTH: usize = 16;
const SPLIT_CLEANUP_MAX_ENTRIES: usize = 100_000;

/// Find directories named `.loom-split` below `root` without following
/// symlinks/junctions (their `file_type().is_dir()` is false) and without
/// descending into a hidden split tree while scanning. Returns the hidden
/// directories and whether a depth/entry bound truncated the scan.
fn collect_split_dirs(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut found = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    let mut truncated = false;
    'walk: while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if visited >= SPLIT_CLEANUP_MAX_ENTRIES {
                truncated = true;
                break 'walk;
            }
            visited += 1;
            // `DirEntry::file_type` does not traverse symlinks or Windows
            // reparse points, so only real directories are walked.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == std::ffi::OsStr::new(".loom-split") {
                found.push(path);
                continue;
            }
            if depth < SPLIT_CLEANUP_MAX_DEPTH {
                stack.push((path, depth + 1));
            } else {
                truncated = true;
            }
        }
    }
    (found, truncated)
}

fn settings_path(data_dir: &Path) -> PathBuf { data_dir.join("settings.json") }
fn accounts_path(data_dir: &Path) -> PathBuf { data_dir.join("accounts.json") }

fn task_has_legacy_account_ref(spec: &TaskSpec) -> bool {
    matches!(
        spec,
        TaskSpec::Upload(UploadSpec { account_id, .. })
            | TaskSpec::Download(DownloadSpec { account_id, .. })
            if account_id.trim().is_empty()
    )
}
fn tasks_path(data_dir: &Path) -> PathBuf { data_dir.join("tasks.json") }
fn presets_path(data_dir: &Path) -> PathBuf { data_dir.join("presets.json") }
fn automation_path(data_dir: &Path) -> PathBuf { data_dir.join("automation.json") }
fn inbox_path(data_dir: &Path) -> PathBuf { data_dir.join("inbox.json") }
fn subscriptions_path(data_dir: &Path) -> PathBuf { data_dir.join("subscriptions.json") }
fn ffmpeg_rooms_path(data_dir: &Path) -> PathBuf { data_dir.join("ffmpeg-rooms.json") }
/// Legacy room mirror written by the removed built-in BililiveRecorder v2
/// engine. Read at startup only to migrate its rooms into the managed room
/// pool; the file itself is left untouched for downgrade safety.
fn legacy_v2_rooms_path(data_dir: &Path) -> PathBuf { data_dir.join("v2-rooms.json") }

/// Resolve the application data directory.
///
/// Portable layout (`BiliLiveLoom.exe` next to `tools/`) keeps all state —
/// settings.json, downloads/, output/, recordings/, logs/ — inside the app
/// folder. Otherwise `BLT_DATA_DIR` overrides the normal
/// `%APPDATA%/BiliLiveLoom` location, which makes tests and portable
/// verification isolated from the user's real state.
pub fn default_data_dir() -> PathBuf {
    // Portable layout takes precedence. A failed current_exe() falls through
    // to the BLT_DATA_DIR / APPDATA resolution below.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(app_dir) = exe.parent() {
            if app_dir.join("tools").is_dir() {
                return app_dir.to_path_buf();
            }
        }
    }
    if let Some(dir) = std::env::var_os("BLT_DATA_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share"))
    };
    if let Some(base) = base {
        let next = base.join("BiliLiveLoom");
        let legacy = base.join("BiliLive-Tools-CPUI");
        if !next.exists() && legacy.is_dir() {
            // One-time rename-in-place preserves settings, task history,
            // subscriptions and recordings from the old BiliLive-Tools-CPUI
            // data directory. If a file is locked, fall back to the legacy
            // location rather than starting with an empty profile.
            if std::fs::rename(&legacy, &next).is_ok() {
                return next;
            }
            return legacy;
        }
        return next;
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join("bililive-loom-data")
}

/// Effective Bilibili live-recording timing. Per-Bilibili overrides fall back
/// to the global setting of the same name when unset (0).
#[derive(Debug, Clone, Copy)]
pub(crate) struct EffectiveRecorderTiming {
    pub interval_secs: u64,
    pub max_concurrent: u32,
}

pub(crate) fn resolve_recorder_timing(settings: &Settings) -> EffectiveRecorderTiming {
    EffectiveRecorderTiming {
        interval_secs: if settings.bili_monitor_interval_secs >= 5 {
            settings.bili_monitor_interval_secs
        } else {
            settings.monitor_interval_secs
        },
        max_concurrent: if settings.bili_recorder_max_concurrent >= 1 {
            settings.bili_recorder_max_concurrent
        } else {
            settings.recorder_max_concurrent
        },
    }
}

/// Live pacing delay before/retrying a start. Like the platform timing
/// overrides, `bili_recorder_wait_ms >= 1` wins over the global value. This is
/// a scheduling setting and therefore always read live, never frozen in an
/// attempt's configuration snapshot.
fn wait_ms_for(settings: &Settings) -> u64 {
    if settings.bili_recorder_wait_ms >= 1 {
        settings.bili_recorder_wait_ms
    } else {
        settings.recorder_wait_ms
    }
}

pub fn validate_settings(settings: &Settings) -> Result<(), String> {
    if settings.output_dir.trim().is_empty()
        || settings.records_dir.trim().is_empty()
        || settings.downloads_dir.trim().is_empty()
    {
        return Err("输出、录制和下载目录都不能为空".into());
    }
    if !(1..=16).contains(&settings.max_concurrent) {
        return Err("并发任务数需在 1–16 之间".into());
    }
    if !(1024..=65535).contains(&settings.webhook_port) {
        return Err("本地 WebHook 端口需在 1024–65535 之间".into());
    }
    if !(5..=3600).contains(&settings.monitor_interval_secs) {
        return Err("直播间监控间隔需在 5–3600 秒之间".into());
    }
    if settings.bili_monitor_interval_secs != 0 && !(5..=3600).contains(&settings.bili_monitor_interval_secs) {
        return Err("B站录制监控间隔需在 5–3600 秒之间（0 表示继承全局）".into());
    }
    if settings.bili_recorder_max_concurrent != 0 && !(1..=16).contains(&settings.bili_recorder_max_concurrent) {
        return Err("B站录制并发数需在 1–16 之间（0 表示继承全局）".into());
    }
    if settings.bili_recorder_wait_ms != 0 && settings.bili_recorder_wait_ms > 10_000 {
        return Err("B站录制等待时间需在 1–10000 毫秒之间（0 表示继承全局）".into());
    }
    if !(80..=30000).contains(&settings.recorder_quality) {
        return Err("录制画质 qn 不在支持范围（80–30000）".into());
    }
    if settings.recorder_name_rule.trim().is_empty() || settings.recorder_name_rule.contains('\0') || settings.recorder_name_rule.chars().count() > 240 {
        return Err("录制文件命名规则不能为空、不能含 NUL，且不超过 240 个字符".into());
    }
    if !(1..=16).contains(&settings.recorder_max_concurrent) {
        return Err("最大并发录制数需在 1–16 之间".into());
    }
    if settings.recorder_wait_ms > 10_000 {
        return Err("开始录制前等待需在 0–10000 毫秒之间".into());
    }
    if settings.recorder_quality_retry > 10 {
        return Err("流匹配重试次数需在 0–10 之间".into());
    }
    if settings.recorder_danmaku_account_id.chars().count() > 128
        || settings.recorder_danmaku_account_id.chars().any(char::is_control)
    {
        return Err("弹幕采集账户引用无效（不能含控制字符且不超过 128 个字符）".into());
    }
    if !(1..=1440).contains(&settings.recorder_segment_minutes) {
        return Err("录制分段的时长阈值需在 1–1440 分钟之间".into());
    }
    if !(16..=1_048_576).contains(&settings.recorder_segment_size_mb) {
        return Err("录制分段的大小阈值需在 16–1048576 MiB 之间".into());
    }
    if settings.recorder_only_audio
        && settings.recorder_output_format != RecorderOutputFormat::Auto
    {
        return Err(
            "仅录制音频只支持“自动（跟随源容器）”输出，不能同时指定输出容器；请把输出格式改为自动，或关闭仅录制音频"
                .into(),
        );
    }
    let start = settings.recorder_handle_time_start.trim();
    let end = settings.recorder_handle_time_end.trim();
    let valid_hhmm = |text: &str| {
        let Some((h, m)) = text.split_once(':') else { return false; };
        if h.len() > 2 || m.len() != 2 { return false; }
        matches!((h.parse::<u32>(), m.parse::<u32>()), (Ok(h), Ok(m)) if h < 24 && m < 60)
    };
    if start.is_empty() != end.is_empty() || (!start.is_empty() && (!valid_hhmm(start) || !valid_hhmm(end))) {
        return Err("录制监控时段需同时填写合法的 HH:MM 开始与结束时间，或两者都留空".into());
    }
    if settings.recorder_title_keywords.chars().count() > 2000 {
        return Err("禁止自动录制的标题关键词不能超过 2000 个字符".into());
    }
    if settings.recorder_custom_host.trim().chars().any(char::is_whitespace) || settings.recorder_custom_host.chars().count() > 255 {
        return Err("自定义 CDN Host 不能含空白且不超过 255 个字符".into());
    }
    if settings.webhook_blacklist.chars().count() > 2000 {
        return Err("WebHook 黑名单不能超过 2000 个字符".into());
    }
    if !(1..=1440).contains(&settings.subscription_check_minutes) {
        return Err("订阅自动检查间隔需在 1–1440 分钟之间".into());
    }
    settings.default_encode.validate()?;
    settings.default_danmaku.validate()?;
    if settings.default_upload.tid == 0 {
        return Err("默认投稿分区不能为 0".into());
    }
    if settings.default_upload.copyright != 1 && settings.default_upload.copyright != 2 {
        return Err("默认投稿类型只能是自制或转载".into());
    }
    if !matches!(settings.default_upload.submit.as_str(), "app" | "web") {
        return Err("默认提交接口只支持 app 或 web".into());
    }
    for (i, channel) in settings.notification_channels.iter().enumerate() {
        if settings.notification_channels[..i]
            .iter()
            .any(|prev| prev.name.trim().eq_ignore_ascii_case(channel.name.trim()))
        {
            return Err(format!("通知渠道名称不能重复：{}", channel.name.trim()));
        }
        channel
            .validate()
            .map_err(|err| format!("通知渠道 #{}（{}）：{err}", i + 1, channel.name.trim()))?;
    }
    let url = settings.notify_webhook_url.trim();
    if !url.is_empty() && !is_valid_http_url(url) {
        return Err("出站通知 WebHook 需是带有效主机与端口的 http(s):// 地址".into());
    }
    Ok(())
}

fn seeded_presets() -> PresetStore {
    PresetStore {
        encodes: vec![
            EncodePreset {
                id: "builtin-h264-balanced".into(),
                name: "H.264 · 均衡 1080p".into(),
                encode: EncodeOptions {
                    encoder: Encoder::H264,
                    quality: QualityMode::Crf { value: 23 },
                    audio: AudioCodec::Aac,
                    preset: "medium".into(),
                    resolution: Some([1920, 1080]),
                    hardware_decode: false,
                    fps: 0,
                    audio_bitrate_kbps: 0,
                },
                created_at: now(),
            },
            EncodePreset {
                id: "builtin-hevc-quality".into(),
                name: "H.265 · 高画质".into(),
                encode: EncodeOptions {
                    encoder: Encoder::Hevc,
                    quality: QualityMode::Crf { value: 22 },
                    audio: AudioCodec::Aac,
                    preset: "medium".into(),
                    resolution: None,
                    hardware_decode: false,
                    fps: 0,
                    audio_bitrate_kbps: 0,
                },
                created_at: now(),
            },
            EncodePreset {
                id: "builtin-copy".into(),
                name: "仅封装 · 不改编码".into(),
                encode: EncodeOptions {
                    encoder: Encoder::Copy,
                    quality: QualityMode::Crf { value: 23 },
                    audio: AudioCodec::Copy,
                    preset: String::new(),
                    resolution: None,
                    hardware_decode: false,
                    fps: 0,
                    audio_bitrate_kbps: 0,
                },
                created_at: now(),
            },
        ],
        danmakus: vec![DanmakuPreset {
            id: "builtin-danmaku-default".into(),
            name: "默认 · 雅黑 40".into(),
            options: DanmakuOptions::default(),
            created_at: now(),
        }],
        uploads: Vec::new(),
    }
}

impl Backend {
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self, String> {
        let data_dir = data_dir.as_ref().to_path_buf();
        fs::create_dir_all(&data_dir).map_err(|e| format!("无法创建数据目录 {}：{e}", data_dir.display()))?;
        let instance_lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(data_dir.join("instance.lock"))
            .map_err(|err| format!("无法创建数据目录实例锁：{err}"))?;
        if let Err(err) = instance_lock.try_lock() {
            return Err(format!(
                "数据目录 {} 已被另一个 BiliLiveLoom 实例占用，请先关闭该实例（{err}）。",
                data_dir.display()
            ));
        }
        let mut settings: Settings = read_json_or_default(&settings_path(&data_dir));
        settings.fill_missing(&data_dir);
        validate_settings(&settings)?;
        for dir in [&settings.output_dir, &settings.records_dir, &settings.downloads_dir] {
            ensure_dir(Path::new(dir)).map_err(|e| format!("无法创建目录 {dir}：{e}"))?;
        }
        ensure_dir(&data_dir.join("tmp")).map_err(|e| format!("无法创建临时目录：{e}"))?;
        ensure_dir(&data_dir.join("logs")).map_err(|e| format!("无法创建日志目录：{e}"))?;
        let _ = write_json(&settings_path(&data_dir), &settings);

        // Recover queue state. Running work cannot still be running after the
        // process owning it exited; queued work remains queued and is scheduled
        // once the backend is fully constructed.
        let tf: TasksFile = read_json_or_default(&tasks_path(&data_dir));
        let mut tasks = tf.tasks;
        let mut recovered = false;
        for task in &mut tasks {
            if task.status == TaskStatus::Running {
                task.status = TaskStatus::Failed;
                task.error = Some("应用上次退出时任务仍在运行，已标记为中断；可重新运行。".into());
                task.stage = "已中断".into();
                task.finished_at = Some(now());
                task.logs.push("[应用] 检测到上次未结束的任务，已标记为中断".into());
                recovered = true;
            }
            if task.logs.len() > 160 {
                let cut = task.logs.len() - 160;
                task.logs.drain(0..cut);
            }
        }
        if recovered {
            let _ = write_json(&tasks_path(&data_dir), &TasksFile { tasks: tasks.clone() });
        }

        let presets = if presets_path(&data_dir).is_file() {
            read_json_or_default(&presets_path(&data_dir))
        } else {
            let seeds = seeded_presets();
            let _ = write_json(&presets_path(&data_dir), &seeds);
            seeds
        };
        let mut automation: AutomationStore = read_json_or_default(&automation_path(&data_dir));
        automation.runs.truncate(500);
        let inbox: InboxStore = read_json_or_default(&inbox_path(&data_dir));
        let subscriptions: SubscriptionStore = read_json_or_default(&subscriptions_path(&data_dir));
        let mut ffmpeg_rooms: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&data_dir));
        // Upgrade path: the removed built-in BililiveRecorder v2 engine kept its
        // rooms in v2-rooms.json. Carry those rows into the shared managed room
        // pool exactly once so rooms survive the engine removal. The legacy file
        // is read-only here and never deleted; a marker stops a later restart
        // from resurrecting rooms the user removed after the upgrade.
        let legacy_v2_rooms_file = legacy_v2_rooms_path(&data_dir);
        let v2_rooms_migrated_marker = data_dir.join("v2-rooms.migrated");
        if legacy_v2_rooms_file.is_file() && !v2_rooms_migrated_marker.exists() {
            let legacy_v2_rooms = fs::read_to_string(&legacy_v2_rooms_file)
                .ok()
                .and_then(|text| serde_json::from_str::<Vec<FfmpegManagedRoom>>(&text).ok());
            if let Some(legacy_v2_rooms) = legacy_v2_rooms {
                let mut migrated = false;
                for legacy in legacy_v2_rooms {
                    if !ffmpeg_rooms.iter().any(|room| room.room_id == legacy.room_id) {
                        ffmpeg_rooms.push(legacy);
                        migrated = true;
                    }
                }
                let persisted = if migrated {
                    write_json(&ffmpeg_rooms_path(&data_dir), &ffmpeg_rooms).is_ok()
                } else {
                    true
                };
                if persisted {
                    let _ = fs::write(&v2_rooms_migrated_marker, b"1");
                }
            }
        }
        let tools_status = tools::probe(&settings);
        let mut accounts: AccountStore = read_json_or_default(&accounts_path(&data_dir));
        let has_legacy_refs = tasks.iter().any(|task| {
            task.status == TaskStatus::Queued
                && [Some(&task.spec), task.follow_up.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(task_has_legacy_account_ref)
        }) || automation.rules.iter().any(|rule| match &rule.action {
            RuleAction::Upload { account_id, .. } => account_id.trim().is_empty(),
            _ => false,
        }) || subscriptions
            .subscriptions
            .iter()
            .any(|sub| sub.account_id.trim().is_empty());
        let mut account_bootstrap_error = None;
        if has_legacy_refs && accounts.accounts.is_empty() {
            // Upgrade path: older releases had no accounts.json and resolved
            // uploads/subscriptions through the provider's active account.
            // Hydrate before any queued work is scheduled so those references
            // are upgraded, not dropped or silently switched to anonymous.
            match tools::resolve(&settings).biliup() {
                Ok(binary) => match biliup::list_accounts(binary) {
                    Ok(listing) => {
                        let hydrated = accounts::merge_listed_accounts(
                            &accounts.accounts,
                            &listing.items,
                            listing.legacy_default_cookie,
                            now(),
                        );
                        // Do not write generated ids into queued work unless the
                        // account metadata is durable first. Otherwise a later
                        // run would have non-empty ids that cannot hydrate.
                        match write_json(&accounts_path(&data_dir), &hydrated) {
                            Ok(()) => accounts = hydrated,
                            Err(err) => {
                                account_bootstrap_error =
                                    Some(format!("保存启动时读取的账户列表失败：{err}"));
                            }
                        }
                    }
                    Err(err) => account_bootstrap_error = Some(format!("读取 biliup 账户列表失败：{err}")),
                },
                Err(err) => account_bootstrap_error = Some(err),
            }
        }
        let (mut recording_store, recording_startup_error, recording_recovery_note) = match recording::RecordingStore::open(
            &data_dir,
            recording::EngineKind::from(settings.recorder_engine),
            now(),
        ) {
            Ok(outcome) => {
                let report = &outcome.recovery;
                let mut notes = Vec::new();
                let recovery_note = report.changed().then(|| format!(
                        "录制存储已完成上次异常退出的恢复：结束会话 {} 个、中断尝试 {} 个，恢复媒体文件 {} 个。",
                        report.sessions_ended,
                        report.attempts_interrupted,
                        report.media_files_closed
                            + report.media_files_failed
                            + report.media_files_missing
                    ));
                if report.media_files_unresolved > 0 {
                    notes.push(format!(
                        "有 {} 个媒体文件因暂时无法访问而未判定状态，将在下次启动时重试。",
                        report.media_files_unresolved
                    ));
                }
                if let Some(err) = &outcome.import.error {
                    notes.push(format!(
                        "旧录制房间迁移尚未完成，将在下次启动重试：{err}"
                    ));
                }
                notes.extend(outcome.import.warnings.iter().cloned());
                let error = (!notes.is_empty()).then(|| notes.join(" | "));
                (Some(outcome.store), error, recovery_note)
            }
            Err(err) => (None, Some(format!("录制领域存储未加载，旧引擎将继续运行：{err}")), None),
        };

        // WebHook idempotency ledger: metadata only. A corrupt/unsupported file
        // is backed up beside the original and reported; a missing file is a
        // clean empty ledger. Ledger load problems must never prevent the
        // backend from starting or accepting events.
        let (mut webhook_ledger, ledger_warning) = WebhookLedger::load(&data_dir, now());
        let mut startup_error = recording_startup_error;
        let mut legacy_live_notice: Option<String> = None;
        if let Some(warning) = ledger_warning {
            append_startup_note(&mut startup_error, warning);
        }
        // Upgrade path: import the removed legacy `live.json` history exactly
        // once. When the domain store itself failed to load there is nowhere
        // safe to import into, so skip import/archive and retry next startup.
        if let Some(store) = recording_store.as_mut() {
            let report = recording::legacy_live::import_legacy_live(
                store,
                &mut webhook_ledger,
                &data_dir,
                now(),
            );
            if let Some(err) = &report.error {
                append_startup_note(&mut startup_error, format!(
                    "旧版直播记录迁移尚未完成，将在下次启动重试：{err}"
                ));
            }
            if report.imported_sessions > 0 {
                legacy_live_notice = Some(format!(
                    "已将 {} 个旧版直播场次、{} 个视频文件导入录制历史；旧记录已结束并标记为旧版导入，原始引擎未知的尝试按录播姬归类。",
                    report.imported_sessions, report.imported_media_files
                ));
            }
            for warning in &report.warnings {
                append_startup_note(&mut startup_error, warning.clone());
            }
        }

        let initial_default_engine = settings.recorder_engine;
        // Hydrate the managed-room mirror from the authoritative recording
        // store: a room that exists only in `recording/store.json` (lost or
        // stale mirror file) must still be listed, polled and rendered. Mirror
        // rows absent from the store are left untouched here (the store may
        // simply not be loaded).
        if let Some(store) = recording_store.as_ref() {
            let mut changed = false;
            for room in &store.rooms {
                if ffmpeg_rooms.iter().any(|row| row.room_id == room.room_id) {
                    continue;
                }
                ffmpeg_rooms.push(FfmpegManagedRoom {
                    room_id: room.room_id,
                    auto_record: room.auto_record,
                    name: room.name.clone(),
                    title: room.title.clone(),
                    skip_live: room.skip_live.clone(),
                });
                changed = true;
            }
            if changed {
                let _ = write_json(&ffmpeg_rooms_path(&data_dir), &ffmpeg_rooms);
            }
        }
        let inner = Arc::new(Inner {
            data_dir: data_dir.clone(),
            _instance_lock: instance_lock,
            revision: AtomicU64::new(1),
            notifier: Mutex::new(None),
            settings: Mutex::new(settings),
            accounts: Mutex::new(accounts),
            accounts_op_lock: Mutex::new(()),
            pending_account_logins: Mutex::new(HashSet::new()),
            legacy_account_block: AtomicBool::new(false),
            tasks: Mutex::new(TasksState { tasks }),
            presets: Mutex::new(presets),
            webhook_ledger: Mutex::new(webhook_ledger),
            automation: Mutex::new(automation),
            inbox: Mutex::new(inbox),
            subscriptions: Mutex::new(subscriptions),
            event_hub: EventHub::new(),
            recorder: Mutex::new(RecorderRuntime {
                cached: RecorderCached { engine: initial_default_engine, ..RecorderCached::default() },
            }),
            recorder_op_lock: Mutex::new(()),
            ffmpeg_rooms: Mutex::new(ffmpeg_rooms),
            recording_store: Mutex::new(recording_store),
            danmaku_runtimes: Mutex::new(HashMap::new()),
            pending_terminal_records: Mutex::new(Vec::new()),
            pending_finishes: Mutex::new(Vec::new()),
            finish_lock: Mutex::new(()),
            ffmpeg_active: Mutex::new(HashMap::new()),
            start_reservations: Mutex::new(HashMap::new()),
            next_start_token: AtomicU64::new(1),
            #[cfg(test)]
            test_start_gate: Mutex::new(None),
            #[cfg(test)]
            test_tick_gate: Mutex::new(None),
            #[cfg(test)]
            test_stop_gate: Mutex::new(None),
            ffmpeg_manual_stop: Mutex::new(HashMap::new()),
            auto_start_pending_poll: Mutex::new(HashSet::new()),
            ffmpeg_retry_at: Mutex::new(HashMap::new()),
            ffmpeg_tick_lock: Mutex::new(()),
            monitor_transition_lock: Mutex::new(()),
            monitor_generation: Mutex::new(HashMap::new()),
            engine_generation: AtomicU64::new(0),
            recorder_stopping: std::sync::atomic::AtomicUsize::new(0),
            embedded_recovery_done: AtomicBool::new(false),
            split_recovery_done: AtomicBool::new(false),
            split_pipelines: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
            room_cache: Mutex::new(HashMap::new()),
            room_last_poll: Mutex::new(HashMap::new()),
            #[cfg(test)]
            test_room_info: Mutex::new(None),
            #[cfg(test)]
            polled_rooms: Mutex::new(Vec::new()),
            #[cfg(test)]
            test_cover_jobs: Mutex::new(None),
            #[cfg(test)]
            fail_danmaku_actor_spawn: AtomicBool::new(false),
            #[cfg(test)]
            test_fail_record_applies: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            test_fail_binding_persists: std::sync::atomic::AtomicUsize::new(0),
            fallback_pre_start: Mutex::new(crate::engine::FallbackTracker::default()),
            fallback_session: Mutex::new(crate::engine::FallbackTracker::default()),
            #[cfg(test)]
            test_play_info: Mutex::new(None),
            tools: Mutex::new(tools_status),
            webhook: Mutex::new(None),
            webhook_stopped: Mutex::new(WebhookStatus::default()),
            running: Mutex::new(HashMap::new()),
            schedule_lock: Mutex::new(()),
            live_sync_lock: Mutex::new(()),
            queue_paused: AtomicBool::new(false),
            state_error: Mutex::new(None),
        });
        let backend = Self { inner };
        {
            let weak = Arc::downgrade(&backend.inner);
            backend.inner.event_hub.subscribe(move |event| {
                // `LoomEvent::Danmaku` (terminal XML sidecar) is delivered to
                // subscribers but never runs automation rules by itself.
                let LoomEvent::Recording(recording) = event else {
                    return;
                };
                if let Some(inner) = weak.upgrade() {
                    inner.run_rules_for_event(&recording.event);
                }
            });
        }
        if let Some(note) = recording_recovery_note {
            backend.inner.push_notification("录制历史已恢复", &note, "info");
        }
        backend.recording_adopt_engine_rooms();
        spawn_recording_maintenance(Arc::downgrade(&backend.inner));
        let auto_webhook = lock(&backend.inner.settings).auto_start_webhook;
        if auto_webhook {
            if let Err(err) = backend.start_webhook() {
                backend.inner.note_error(format!("自动启动 WebHook 失败：{err}"));
            }
        }
        let (blocked, warnings) = backend.migrate_legacy_account_references(account_bootstrap_error.as_deref());
        if blocked {
            backend.inner.legacy_account_block.store(true, Ordering::SeqCst);
            backend.inner.queue_paused.store(true, Ordering::SeqCst);
        }
        if !warnings.is_empty() {
            let message = warnings.join(" | ");
            backend.inner.note_error(format!("B 站账户升级迁移未完成：{message}"));
        }
        if let Some(err) = startup_error {
            let existing = lock(&backend.inner.state_error).clone();
            backend.inner.note_error(match existing {
                Some(previous) => format!("{previous} | {err}"),
                None => err,
            });
        }
        if let Some(note) = legacy_live_notice {
            backend
                .inner
                .push_notification("旧版直播记录已导入", &note, "info");
        }
        backend.inner.schedule();
        Ok(backend)
    }

    pub fn data_dir(&self) -> &Path {
        &self.inner.data_dir
    }

    pub fn set_notifier(&self, notifier: impl Fn() + Send + Sync + 'static) {
        *lock(&self.inner.notifier) = Some(Arc::new(notifier));
    }

    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::SeqCst)
    }

    pub fn snapshot(&self) -> AppSnapshot {
        let inner = &self.inner;
        let settings = lock(&inner.settings).clone();
        let accounts = lock(&inner.accounts).clone();
        let recording = lock(&inner.recording_store).clone().unwrap_or_default();
        let tasks = lock(&inner.tasks).tasks.clone();
        let presets = lock(&inner.presets).clone();
        let automation = lock(&inner.automation).clone();
        let inbox = lock(&inner.inbox).clone();
        let subscriptions = lock(&inner.subscriptions).subscriptions.clone();
        let recorder = lock(&inner.recorder).cached.clone();
        let tools = lock(&inner.tools).clone();
        let room_cache = {
            let mut cache: Vec<(u32, LiveRoomInfo)> = lock(&inner.room_cache)
                .iter()
                .map(|(k, v)| (*k, v.clone()))
                .collect();
            cache.sort_by_key(|(id, _)| *id);
            cache
        };
        let state_error = lock(&inner.state_error).clone();
        let stats = compute_stats(&tasks, &recording, &inbox);
        AppSnapshot {
            revision: inner.revision.load(Ordering::SeqCst),
            data_dir: inner.data_dir.to_string_lossy().into_owned(),
            settings,
            accounts,
            recording,
            tasks,
            presets,
            automation,
            inbox,
            subscriptions,
            recorder,
            tools,
            webhook: self.webhook_status(),
            stats,
            room_cache,
            state_error,
        }
    }

    // ----- settings and tools -----

    fn effective_recorder_timing(&self) -> EffectiveRecorderTiming {
        resolve_recorder_timing(&lock(&self.inner.settings))
    }

    pub fn save_settings(&self, mut next: Settings) -> Result<(), String> {
        let root = self.inner.data_dir.clone();
        next.fill_missing(&root);
        validate_settings(&next)?;
        {
            let guard = lock(&self.inner.recording_store);
            if let Some(store) = guard.as_ref() {
                let base = recording::EffectiveConfig::resolve(
                    &next,
                    &recording::RoomOverrides::default(),
                )
                .ok();
                for room in &store.rooms {
                    if let Err(errors) = recording::EffectiveConfig::resolve(&next, &room.overrides) {
                        return Err(format!(
                            "保存设置会使直播间 {} 的继承录制配置无效：{}",
                            room.room_id,
                            errors
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                            .join("；")
                        ));
                    }
                    if let (Some(interval), Some(base)) = (
                        room.overrides.monitor_interval_secs,
                        base.as_ref(),
                    ) {
                        if interval < base.monitor_interval_secs.value {
                            return Err(format!(
                                "保存设置会使直播间 {} 的房间检查间隔 {} 秒短于全局/平台间隔 {} 秒；请先调整该房间的覆盖值。",
                                room.room_id, interval, base.monitor_interval_secs.value
                            ));
                        }
                    }
                }
            }
        }
        let previous = lock(&self.inner.settings).clone();
        let execution_changed = next.execution != previous.execution;
        // Recording settings never stop an active recording or restart the
        // supervisor. Scheduling fields, tool paths and fallback allowance are
        // read live; content fields are frozen into the session's attempt
        // config snapshot and apply from the next new recording session. A
        // fallback/retry inside the current session keeps the snapshot it
        // started with. The supervisor thread also re-reads its monitor
        // interval each poll instead of capturing it at startup.
        for dir in [&next.output_dir, &next.records_dir, &next.downloads_dir] {
            ensure_dir(Path::new(dir)).map_err(|e| format!("无法创建目录 {dir}：{e}"))?;
        }
        write_json(&settings_path(&root), &next).map_err(|e| format!("保存设置失败：{e}"))?;
        let webhook_running = lock(&self.inner.webhook).is_some();
        let webhook_port_changed = next.webhook_port != previous.webhook_port;
        if webhook_running && webhook_port_changed {
            self.stop_webhook();
        }
        let tools_changed = next.ffmpeg_path != previous.ffmpeg_path
            || next.ffprobe_path != previous.ffprobe_path
            || next.danmaku_factory_path != previous.danmaku_factory_path
            || next.mesio_path != previous.mesio_path
            || next.biliup_path != previous.biliup_path;
        *lock(&self.inner.settings) = next.clone();
        {
            // `RecorderCached.engine` remains the default/new-work indicator;
            // it is not the source of truth for active rooms.
            let mut rec = lock(&self.inner.recorder);
            rec.cached.engine = next.recorder_engine;
            rec.cached.version = format!("多引擎录制（默认 {}）", managed_engine_label(next.recorder_engine));
        }
        if next.recorder_engine != previous.recorder_engine || tools_changed {
            // A new fault chain starts after the engine or tool paths change.
            self.clear_pre_start_fallbacks();
        }
        if next.recorder_engine != previous.recorder_engine {
            self.recording_adopt_engine_rooms();
        }
        if tools_changed {
            let status = tools::probe(&next);
            *lock(&self.inner.tools) = status;
        }
        if (next.auto_start_webhook || webhook_running) && lock(&self.inner.webhook).is_none() {
            if let Err(err) = self.start_webhook() {
                self.inner.note_error(format!("设置已保存，但启动 WebHook 失败：{err}"));
            }
        }
        self.inner.bump();
        if execution_changed {
            // A gate may have been lifted through settings import/edit; let
            // any previously held tasks resume without waiting for another event.
            self.inner.schedule();
        }
        Ok(())
    }

    pub fn refresh_tools(&self) -> ToolsStatus {
        let settings = lock(&self.inner.settings).clone();
        let status = tools::probe(&settings);
        *lock(&self.inner.tools) = status.clone();
        self.inner.bump();
        status
    }

    pub fn resolved_tools(&self) -> ResolvedTools {
        tools::resolve(&lock(&self.inner.settings))
    }

    /// Subscribe to typed internal events. Handlers run synchronously on the
    /// producer thread and must not block; the returned id can be removed with
    /// [`Backend::unsubscribe_events`].
    pub fn subscribe_events<F>(&self, handler: F) -> SubscriptionId
    where
        F: Fn(&LoomEvent) + Send + Sync + 'static,
    {
        self.inner.event_hub.subscribe(handler)
    }

    pub fn unsubscribe_events(&self, id: SubscriptionId) -> bool {
        self.inner.event_hub.unsubscribe(id)
    }

    /// Called by the desktop app after opening: start the selected recorder
    /// engine automatically. Recording-setting changes are applied live/at the
    /// next attempt and never restart the supervisor.
    pub fn enable_auto_engine(&self) {
        let worker = self.clone();
        thread::spawn(move || {
            let _ = worker.start_recorder();
        });
    }

    pub fn export_settings(&self) -> Result<String, String> {
        let settings = lock(&self.inner.settings).clone();
        serde_json::to_string_pretty(&json!({
            "schema": "bililiveloom/settings",
            "version": 1,
            "exported_at": now(),
            "settings": settings,
        }))
        .map_err(|e| format!("导出设置失败：{e}"))
    }

    pub fn import_settings(&self, text: &str) -> Result<Settings, String> {
        let value: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("设置备份不是有效 JSON：{e}"))?;
        let schema = value.get("schema").and_then(|s| s.as_str());
        let maybe = if matches!(schema, Some("bililiveloom/settings" | "bili-live-tools-cpui/settings")) {
            value.get("settings").cloned().ok_or_else(|| "设置备份缺少 settings 字段".to_string())?
        } else if value.get("schema").is_some() {
            return Err("不是 BiliLiveLoom 的设置备份".into());
        } else {
            value
        };
        let mut settings: Settings = serde_json::from_value(maybe).map_err(|e| format!("设置备份格式不受支持：{e}"))?;
        settings.fill_missing(&self.inner.data_dir);
        validate_settings(&settings)?;
        Ok(settings)
    }

    // ----- presets -----

    pub fn save_encode_preset(&self, name: &str, encode: EncodeOptions) -> Result<EncodePreset, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err("编码模板名称需为 1–40 个字符".into());
        }
        encode.validate()?;
        let mut store = lock(&self.inner.presets);
        let preset = if let Some(existing) = store.encodes.iter_mut().find(|p| p.name == name) {
            existing.encode = encode;
            existing.clone()
        } else {
            let p = EncodePreset { id: uuid::Uuid::new_v4().to_string(), name: name.into(), encode, created_at: now() };
            store.encodes.push(p.clone());
            p
        };
        self.inner.persist_presets(&store)?;
        drop(store);
        self.inner.bump();
        Ok(preset)
    }

    pub fn delete_encode_preset(&self, id: &str) -> Result<(), String> {
        let mut store = lock(&self.inner.presets);
        let before = store.encodes.len();
        store.encodes.retain(|p| p.id != id);
        if store.encodes.len() == before {
            return Err("编码模板不存在".into());
        }
        self.inner.persist_presets(&store)?;
        drop(store);
        self.inner.bump();
        Ok(())
    }

    pub fn save_danmaku_preset(&self, name: &str, options: DanmakuOptions) -> Result<DanmakuPreset, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err("弹幕预设名称需为 1–40 个字符".into());
        }
        options.validate()?;
        let mut store = lock(&self.inner.presets);
        let preset = if let Some(existing) = store.danmakus.iter_mut().find(|p| p.name == name) {
            existing.options = options;
            existing.clone()
        } else {
            let p = DanmakuPreset { id: uuid::Uuid::new_v4().to_string(), name: name.into(), options, created_at: now() };
            store.danmakus.push(p.clone());
            p
        };
        self.inner.persist_presets(&store)?;
        drop(store);
        self.inner.bump();
        Ok(preset)
    }

    pub fn delete_danmaku_preset(&self, id: &str) -> Result<(), String> {
        let mut store = lock(&self.inner.presets);
        let before = store.danmakus.len();
        store.danmakus.retain(|p| p.id != id);
        if store.danmakus.len() == before {
            return Err("弹幕预设不存在".into());
        }
        self.inner.persist_presets(&store)?;
        drop(store);
        self.inner.bump();
        Ok(())
    }

    /// Save or update a reusable upload metadata template by name. Files,
    /// account and credentials are intentionally not part of a template.
    pub fn save_upload_template(&self, name: &str, mut template: UploadTemplate) -> Result<UploadTemplate, String> {
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 {
            return Err("投稿模板名称需为 1–40 个字符".into());
        }
        template.name = name.to_string();
        template.validate()?;
        let mut store = lock(&self.inner.presets);
        let saved = if let Some(existing) = store.uploads.iter_mut().find(|p| p.name == name) {
            template.id = existing.id.clone();
            template.created_at = existing.created_at;
            *existing = template;
            existing.clone()
        } else {
            if store.uploads.len() >= 50 {
                return Err("投稿模板最多保存 50 个，请先删除不用的模板".into());
            }
            template.id = uuid::Uuid::new_v4().to_string();
            template.created_at = now();
            store.uploads.push(template.clone());
            template
        };
        self.inner.persist_presets(&store)?;
        drop(store);
        self.inner.bump();
        Ok(saved)
    }

    pub fn delete_upload_template(&self, id: &str) -> Result<(), String> {
        let mut store = lock(&self.inner.presets);
        let before = store.uploads.len();
        store.uploads.retain(|p| p.id != id);
        if store.uploads.len() == before {
            return Err("投稿模板不存在".into());
        }
        self.inner.persist_presets(&store)?;
        drop(store);
        self.inner.bump();
        Ok(())
    }

    // ----- queue facade -----

    /// Whether new queued tasks are currently held back. This pause is
    /// session-only (not persisted) and never interrupts running tasks.
    pub fn queue_paused(&self) -> bool {
        self.inner.queue_paused.load(Ordering::SeqCst)
    }

    /// Pause/resume launching queued tasks. Resuming immediately schedules
    /// eligible queued work. Running tasks keep their normal lifecycle.
    pub fn set_queue_paused(&self, paused: bool) {
        let changed = {
            // Serialize with schedule(): once pause returns, no dispatcher that
            // already passed the old flag check can still launch a queued task.
            let _guard = lock(&self.inner.schedule_lock);
            self.inner.queue_paused.swap(paused, Ordering::SeqCst) != paused
        };
        if changed {
            self.inner.bump();
            if !paused {
                self.inner.schedule();
            }
        }
    }

    pub fn add_task(&self, spec: TaskSpec) -> Result<TaskSnapshot, String> {
        self.inner.add_task_spec(spec, false)
    }

    /// Enqueue a task and, when `follow_up` is set, automatically enqueue that
    /// task after this one succeeds. This is how the Create page implements
    /// "完成压制后自动投稿" durably across UI redraws or a restart.
    pub fn add_task_with_follow_up(
        &self,
        spec: TaskSpec,
        follow_up: Option<TaskSpec>,
    ) -> Result<TaskSnapshot, String> {
        if let Some(next) = &follow_up {
            validate_spec(next)?;
        }
        self.inner.add_task_spec_with_follow_up(spec, false, follow_up)
    }

    pub fn cancel_task(&self, id: &str) -> Result<(), String> {
        self.inner.cancel_task(id)
    }

    pub fn retry_task(&self, id: &str) -> Result<TaskSnapshot, String> {
        self.inner.retry_task(id)
    }

    pub fn remove_task(&self, id: &str) -> Result<(), String> {
        self.inner.remove_task(id)
    }

    pub fn move_queued_task(&self, id: &str, up: bool) -> Result<(), String> {
        self.inner.move_queued_task(id, up)
    }

    pub fn clear_finished_tasks(&self) -> Result<usize, String> {
        self.inner.clear_finished_tasks()
    }

    // ----- media helpers -----

    pub fn scan_library(&self, root: &str, recursive: bool) -> Result<(Vec<MediaInfo>, String), String> {
        let ffprobe = self.resolved_tools().ffprobe;
        crate::media::scan_directory(ffprobe.as_deref(), Path::new(root), recursive, 500, 2000)
    }

    /// Rename one library file in place. Never overwrites, never moves between
    /// directories, and never touches already-running tasks or their queued
    /// input paths (callers must tell the user to re-select/re-add if needed).
    pub fn rename_library_file(&self, path: &str, new_name: &str) -> Result<String, String> {
        let source = Path::new(path);
        let meta = std::fs::metadata(source).map_err(|e| format!("无法读取素材文件 {}：{e}", source.display()))?;
        if !meta.is_file() {
            return Err("只能重命名素材文件，不能重命名目录".into());
        }
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return Err("新文件名不能为空".into());
        }
        let mut components = Path::new(new_name).components();
        let single_normal = matches!(components.next(), Some(std::path::Component::Normal(_))) && components.next().is_none();
        if !single_normal || new_name.contains(':') || new_name.chars().any(|c| c == '/' || c == '\\' || c == '\0' || c.is_control()) {
            return Err("新文件名只能是单个文件名，不能包含路径分隔符、盘符前缀或控制字符".into());
        }
        let parent = source.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
        let target = parent.join(new_name);
        if target == source {
            return Err("新文件名与原文件名相同".into());
        }
        // `exists` follows symlinks and misses broken links; use
        // symlink_metadata so any directory entry at the target blocks rename.
        let mut same_file = false;
        if std::fs::symlink_metadata(&target).is_ok() {
            // On case-insensitive filesystems (NTFS) a case-only rename makes
            // the target resolve to the source itself; allow exactly that.
            same_file = std::fs::canonicalize(source).ok().zip(std::fs::canonicalize(&target).ok()).is_some_and(|(a, b)| a == b);
            if !same_file {
                return Err(format!("目标文件已存在：{new_name}"));
            }
        }
        let moved = if same_file { std::fs::rename(source, &target).map_err(|e| format!("移动失败：{e}")) } else { move_no_replace(source, &target) };
        moved.map_err(|e| format!("重命名失败（文件可能被占用、名称无效或目标已存在）：{e}"))?;
        Ok(target.to_string_lossy().into_owned())
    }

    /// Move one ordinary library file into the application-managed trash
    /// directory (`<data_dir>/library-trash`). Recoverable: bytes are never
    /// deleted; there is no restore UI yet. Never overwrites a trash entry.
    pub fn trash_library_file(&self, path: &str) -> Result<String, String> {
        // Make the recorded undo/restore path absolute up front. Scanned
        // library roots may be relative; restore intentionally accepts only
        // absolute original paths.
        let source = std::path::absolute(Path::new(path)).map_err(|e| format!("无法解析素材绝对路径 {path}：{e}"))?;
        let meta = std::fs::symlink_metadata(&source).map_err(|e| format!("无法读取素材文件 {}：{e}", source.display()))?;
        if !meta.file_type().is_file() {
            return Err("只能移除普通素材文件（目录与符号链接不支持）".into());
        }
        let name = source.file_name().and_then(|n| n.to_str()).filter(|n| !n.is_empty()).ok_or_else(|| "素材文件名无法识别".to_string())?;
        let trash_dir = self.inner.data_dir.join("library-trash");
        ensure_dir(&trash_dir).map_err(|e| format!("无法创建应用回收站目录：{e}"))?;
        let unique = uuid::Uuid::new_v4().simple().to_string();
        let target = trash_dir.join(format!("{}-{}-{}", chrono::Utc::now().timestamp_millis(), &unique[..8], name));
        if std::fs::symlink_metadata(&target).is_ok() {
            return Err("应用回收站目标已存在，未移动文件".into());
        }
        move_no_replace(&source, &target).map_err(|e| format!("移到应用回收站失败：{e}"))?;
        // Best-effort persistent metadata so the entry can be listed and
        // restored after an app restart. A write failure does not undo the
        // move; it only makes the entry a manual/legacy one.
        let meta_path = trash_meta_path(&target);
        if let Some(parent) = meta_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let trash_meta = TrashMeta {
            original_path: source.to_string_lossy().into_owned(),
            trashed_at_ms: chrono::Utc::now().timestamp_millis(),
            size_bytes: meta.len(),
        };
        if let Err(err) = write_json(&meta_path, &trash_meta) {
            *lock(&self.inner.state_error) = Some(format!("写入回收站元数据失败：{err}"));
        }
        Ok(target.to_string_lossy().into_owned())
    }

    /// Restore one app-trash file to its original absolute path. Refuses to
    /// overwrite an existing file and only accepts direct children of this
    /// data directory's `library-trash` folder.
    pub fn restore_library_file(&self, trashed_path: &str, original_path: &str) -> Result<(), String> {
        let trash_dir = self.inner.data_dir.join("library-trash");
        let trash = Path::new(trashed_path);
        if trash.parent() != Some(trash_dir.as_path()) || trash.file_name().is_none() {
            return Err("只能还原应用回收站 library-trash 中的文件".into());
        }
        let meta = std::fs::symlink_metadata(trash).map_err(|e| format!("无法读取回收站文件：{e}"))?;
        if !meta.file_type().is_file() {
            return Err("只能还原普通文件".into());
        }
        let original = Path::new(original_path);
        if !original.is_absolute() || original.file_name().is_none() {
            return Err("还原目标必须是带文件名的绝对路径".into());
        }
        if std::fs::symlink_metadata(original).is_ok() {
            return Err(format!("原位置已存在同名文件，未覆盖：{}", original.display()));
        }
        let parent = original.parent().ok_or_else(|| "还原目标缺少父目录".to_string())?;
        ensure_dir(parent).map_err(|e| format!("无法重建原目录：{e}"))?;
        // Kernel-level no-replace move (or create_new copy on another volume);
        // a concurrently created same-name original is never overwritten or
        // deleted by this restore.
        move_no_replace(trash, original).map_err(|e| format!("还原失败：{e}"))?;
        let _ = std::fs::remove_file(trash_meta_path(trash));
        let _ = std::fs::remove_file(legacy_trash_meta_path(trash));
        Ok(())
    }

    /// List application-trash files newest first, with original paths from
    /// metadata sidecars when available (legacy entries have `None`).
    pub fn list_library_trash(&self) -> Vec<TrashEntry> {
        let trash_dir = self.inner.data_dir.join("library-trash");
        let mut entries = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(&trash_dir) else { return entries; };
        for item in read_dir.flatten() {
            let path = item.path();
            let name_string = item.file_name().to_string_lossy().into_owned();
            if name_string.ends_with(".bltmeta.json") {
                // Legacy versions wrote sidecars next to entries. Skip only
                // when the matching base file exists, so a real trashed file
                // whose name ends in `.bltmeta.json` is not hidden.
                let base = path.with_file_name(&name_string[..name_string.len() - ".bltmeta.json".len()]);
                if base.is_file() {
                    continue;
                }
            }
            let Ok(file_meta) = std::fs::symlink_metadata(&path) else { continue; };
            if !file_meta.file_type().is_file() {
                continue;
            }
            let meta: Option<TrashMeta> = std::fs::read_to_string(trash_meta_path(&path))
                .or_else(|_| std::fs::read_to_string(legacy_trash_meta_path(&path)))
                .ok()
                .and_then(|text| serde_json::from_str(&text).ok());
            let (original_path, trashed_at_ms) = match meta {
                Some(meta) => (Some(meta.original_path), meta.trashed_at_ms),
                None => {
                    let modified = file_meta.modified().ok().and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64).unwrap_or(0);
                    (None, modified)
                }
            };
            let display_name = original_path.as_deref().and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()).map(str::to_string)).unwrap_or_else(|| name_string.splitn(3, '-').nth(2).unwrap_or(&name_string).to_string());
            entries.push(TrashEntry { trashed_path: path.to_string_lossy().into_owned(), name: display_name, original_path, size_bytes: file_meta.len(), trashed_at_ms });
        }
        entries.sort_by(|a, b| b.trashed_at_ms.cmp(&a.trashed_at_ms));
        entries
    }

    /// Suggest a non-conflicting output path using the configured output root.
    pub fn suggest_output(&self, input: &str, suffix: &str, extension: &str) -> String {
        let settings = lock(&self.inner.settings);
        let out_dir = Path::new(&settings.output_dir);
        let p = crate::media::suggested_output(Path::new(input), out_dir, suffix, extension);
        crate::fsutil::unique_path(&p).to_string_lossy().into_owned()
    }

    // ----- WebHook -----

    pub fn start_webhook(&self) -> Result<WebhookStatus, String> {
        if let Some(server) = lock(&self.inner.webhook).as_ref() {
            return Ok(server.status());
        }
        let port = lock(&self.inner.settings).webhook_port;
        let weak = Arc::downgrade(&self.inner);
        let server = WebhookServer::start(port, move |path, payload| {
            let inner = weak.upgrade().ok_or_else(|| "应用正在退出".to_string())?;
            inner.ingest_webhook(path, payload)
        })?;
        let status = server.status();
        *lock(&self.inner.webhook) = Some(server);
        *lock(&self.inner.webhook_stopped) = status.clone();
        self.inner.bump();
        Ok(status)
    }

    pub fn stop_webhook(&self) -> WebhookStatus {
        let server = lock(&self.inner.webhook).take();
        let status = if let Some(mut server) = server {
            let mut status = server.status();
            server.stop();
            status.running = false;
            status
        } else {
            let mut status = lock(&self.inner.webhook_stopped).clone();
            status.running = false;
            status
        };
        *lock(&self.inner.webhook_stopped) = status.clone();
        self.inner.bump();
        status
    }

    pub fn webhook_status(&self) -> WebhookStatus {
        if let Some(server) = lock(&self.inner.webhook).as_ref() {
            server.status()
        } else {
            lock(&self.inner.webhook_stopped).clone()
        }
    }

    // ----- recorder -----

    pub fn recorder_cached(&self) -> RecorderCached {
        lock(&self.inner.recorder).cached.clone()
    }

    fn recorder_engine(&self) -> RecorderEngine {
        lock(&self.inner.settings).recorder_engine
    }

    /// Effective config for one room: room overrides layered over the global
    /// defaults. Engine, records dir, naming, format, retries and only-audio
    /// all come from this resolved view.
    fn room_effective_config(
        &self,
        settings: &Settings,
        room_id: u32,
    ) -> Result<recording::EffectiveConfig, String> {
        recording::EffectiveConfig::resolve(settings, &self.inner.recording_room_overrides(room_id))
            .map_err(|errors| {
                format!(
                    "直播间 {room_id} 的录制配置无效：{}",
                    errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("；")
                )
            })
    }

    fn room_engine(&self, settings: &Settings, room_id: u32) -> RecorderEngine {
        engine_routing::effective_engine(settings, &self.inner.recording_room_overrides(room_id))
    }

    fn clear_pre_start_fallback(&self, room_id: u32) {
        lock(&self.inner.fallback_pre_start).finish(&format!("room:{room_id}"));
    }

    fn clear_pre_start_fallbacks(&self) {
        *lock(&self.inner.fallback_pre_start) = crate::engine::FallbackTracker::default();
    }

    fn session_has_fallback(&self, session_id: &str) -> bool {
        lock(&self.inner.recording_store).as_ref().is_some_and(|store| {
            store
                .attempts
                .iter()
                .any(|attempt| attempt.session_id == session_id && attempt.fallback_reason.is_some())
        })
    }

    /// Play-info source used by the start path. Unit tests inject a fixed
    /// response so routing and fallback can run offline with fake binaries.
    fn fetch_play_info_for_start(&self, room_id: u32, quality: u32) -> Result<Value, String> {
        #[cfg(test)]
        if let Some(value) = lock(&self.inner.test_play_info).clone() {
            return Ok(value);
        }
        ffmpeg_recorder::fetch_play_info(room_id, quality)
    }

    /// Confirm the room is still live before starting a fallback. Uses the
    /// cached status first; when production has a live cache hint it re-checks
    /// the public room state so a normal stream end is not misread as a
    /// mid-run engine failure. Unit tests use the cache as their seam.
    fn confirm_room_live_for_fallback(&self, room_id: u32) -> bool {
        let cached_live = lock(&self.inner.room_cache)
            .get(&room_id)
            .is_some_and(|info| info.live_status == 1);
        if cfg!(test) {
            return cached_live;
        }
        match fetch_room_info(room_id) {
            Ok(info) => {
                let live = info.live_status == 1;
                lock(&self.inner.room_cache).insert(room_id, info);
                live
            }
            Err(_) => cached_live,
        }
    }

    /// Authoritative auto-record switch for a room.
    ///
    /// The recording store's `Room.auto_record` wins once loaded; only rooms
    /// missing from the store (or a store that failed to load) fall back to the
    /// managed-room mirror. A room with no row anywhere never auto-records.
    fn room_auto_record(&self, room_id: u32) -> bool {
        let from_store = {
            let guard = lock(&self.inner.recording_store);
            guard.as_ref().and_then(|store| {
                store
                    .rooms
                    .iter()
                    .find(|room| room.room_id == room_id)
                    .map(|room| room.auto_record)
            })
        };
        if let Some(auto_record) = from_store {
            return auto_record;
        }
        lock(&self.inner.ffmpeg_rooms)
            .iter()
            .find(|room| room.room_id == room_id)
            .is_some_and(|room| room.auto_record)
    }

    fn store_has_room(&self, room_id: u32) -> bool {
        lock(&self.inner.recording_store)
            .as_ref()
            .is_some_and(|store| store.rooms.iter().any(|room| room.room_id == room_id))
    }

    /// Current-live skip marker for a room. The recording store wins when it
    /// has a row; the managed-room mirror is the fallback when the store failed
    /// to load.
    fn room_skip_live(&self, room_id: u32) -> Option<recording::SkippedLive> {
        let from_store = {
            let guard = lock(&self.inner.recording_store);
            guard.as_ref().and_then(|store| {
                store
                    .rooms
                    .iter()
                    .find(|room| room.room_id == room_id)
                    .map(|room| room.skip_live.clone())
            })
        };
        if let Some(skip_live) = from_store {
            return skip_live;
        }
        lock(&self.inner.ffmpeg_rooms)
            .iter()
            .find(|room| room.room_id == room_id)
            .and_then(|room| room.skip_live.clone())
    }

    /// Persist (or clear) a room's current-live skip marker in the recording
    /// store and the managed-room mirror. Callers hold `monitor_transition_lock`.
    fn persist_room_skip_live(
        &self,
        room_id: u32,
        skip_live: Option<recording::SkippedLive>,
    ) -> Result<(), String> {
        let mut store_error = None;
        {
            let mut guard = lock(&self.inner.recording_store);
            if let Some(store) = guard.as_mut() {
                if let Some(position) = store.rooms.iter().position(|room| room.room_id == room_id) {
                    if store.rooms[position].skip_live != skip_live {
                        let mut next = store.clone();
                        next.rooms[position].skip_live = skip_live.clone();
                        next.rooms[position].updated_at = now();
                        match next.save(&self.inner.data_dir) {
                            Ok(()) => *store = next,
                            Err(err) => store_error = Some(err.to_string()),
                        }
                    }
                }
            }
        }
        {
            let mut rooms = lock(&self.inner.ffmpeg_rooms);
            let mut changed = false;
            if let Some(room) = rooms.iter_mut().find(|room| room.room_id == room_id) {
                if room.skip_live != skip_live {
                    room.skip_live = skip_live;
                    changed = true;
                }
            }
            if changed {
                if let Err(err) = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms) {
                    self.inner.note_error(format!("保存录制房间镜像失败：{err}"));
                }
            }
        }
        match store_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn auto_start_pending_poll(&self, room_id: u32) -> bool {
        lock(&self.inner.auto_start_pending_poll).contains(&room_id)
    }

    /// Whether a persisted skip marker still applies to the cached live
    /// observation. A marker keyed to the same live start applies; an unkeyed
    /// marker, or a live start that is not known on either side, is treated as
    /// applying until a successful poll proves a different live or offline.
    fn skip_applies_to_cached_live(
        &self,
        room_id: u32,
        marker: &recording::SkippedLive,
        cache: &HashMap<u32, LiveRoomInfo>,
    ) -> bool {
        Self::skip_applies_to_live(marker, cache.get(&room_id).and_then(|info| info.live_started_at))
    }

    fn skip_applies_to_live(
        marker: &recording::SkippedLive,
        current: Option<chrono::DateTime<chrono::Utc>>,
    ) -> bool {
        match (&marker.live_started_at, current) {
            (Some(marked), Some(current)) => *marked == current,
            _ => true,
        }
    }

    /// Persist the authoritative auto-record switch into the store and project
    /// it into the managed-room mirror. Callers hold `monitor_transition_lock`
    /// and own requiring a fresh poll before the next automatic start.
    ///
    /// Turning the switch off cancels only in-flight automatic preparations
    /// (and never an active recording) and leaves any current-live skip
    /// untouched. Turning it on clears the transient manual-stop barrier, the
    /// current-live skip marker and the one-shot start-fallback allowance, and
    /// arms the fresh-poll gate so the next successful poll can auto-start.
    fn persist_room_auto_record_locked(&self, room_id: u32, auto_record: bool) -> Result<(), String> {
        let previous = self.room_auto_record(room_id);
        let mirror_row = lock(&self.inner.ffmpeg_rooms)
            .iter()
            .find(|room| room.room_id == room_id)
            .cloned();
        {
            let mut guard = lock(&self.inner.recording_store);
            // When the domain store failed to load, monitoring still works on
            // the legacy mirror + in-memory barrier; there is simply nothing
            // durable to update. A loaded store is authoritative and must save
            // successfully before the mutation is accepted.
            if let Some(store) = guard.as_mut() {
                let mut next = store.clone();
                let stamp = now();
                if let Some(room) = next.rooms.iter_mut().find(|room| room.room_id == room_id) {
                    room.auto_record = auto_record;
                    room.updated_at = stamp;
                } else {
                    let mut room = recording::Room::new(room_id, auto_record, stamp);
                    if let Some(mirror) = &mirror_row {
                        room.name = mirror.name.clone();
                        room.title = mirror.title.clone();
                    }
                    next.rooms.push(room);
                }
                next.save(&self.inner.data_dir).map_err(|err| err.to_string())?;
                *store = next;
            }
        }
        {
            let mut rooms = lock(&self.inner.ffmpeg_rooms);
            if let Some(room) = rooms.iter_mut().find(|room| room.room_id == room_id) {
                room.auto_record = auto_record;
                if let Err(err) = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms) {
                    self.inner.note_error(format!("保存录制房间镜像失败：{err}"));
                }
            }
        }
        if previous && !auto_record {
            // Turning auto-record off only cancels automatic preparations. A
            // manual start and an in-flight runtime fallback of the active
            // chain keep their intent, and an active runtime is never
            // interrupted here.
            self.cancel_non_manual_starts(room_id);
        }
        let mut skip_error = None;
        if auto_record {
            lock(&self.inner.ffmpeg_manual_stop).remove(&room_id);
            lock(&self.inner.auto_start_pending_poll).insert(room_id);
            self.clear_pre_start_fallback(room_id);
            if let Err(err) = self.persist_room_skip_live(room_id, None) {
                skip_error = Some(err);
            }
        } else {
            lock(&self.inner.auto_start_pending_poll).remove(&room_id);
        }
        self.bump_monitor_generation(room_id);
        self.refresh_stopped_room_view(room_id);
        match skip_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Keep the cached `RecorderRoom` view in sync when the supervisor is not
    /// running (`ffmpeg_update_cached` only refreshes while running). When it
    /// is running that function refreshes every room instead.
    fn refresh_stopped_room_view(&self, room_id: u32) {
        if lock(&self.inner.recorder).cached.running {
            return;
        }
        let auto_record = self.room_auto_record(room_id);
        let (live_status, cached_cover) = lock(&self.inner.room_cache)
            .get(&room_id)
            .map(|info| (info.live_status, info.cover.trim().to_string()))
            .unwrap_or((0, String::new()));
        let cover = if !cached_cover.is_empty() {
            cached_cover
        } else {
            lock(&self.inner.recording_store)
                .as_ref()
                .and_then(|store| store.rooms.iter().find(|room| room.room_id == room_id))
                .map(|room| room.cover.clone())
                .filter(|cover| !cover.trim().is_empty())
                .unwrap_or_default()
        };
        let recording = lock(&self.inner.ffmpeg_active).contains_key(&room_id);
        let mut rec = lock(&self.inner.recorder);
        if let Some(view) = rec.cached.rooms.iter_mut().find(|room| room.room_id == room_id) {
            recording::project_recorder_room(&mut *view, auto_record, live_status);
            view.is_recording = recording;
            if !cover.is_empty() {
                view.cover = cover;
            }
        }
    }

    /// Whether `room_id` has a room row in the mirror or the recording store.
    fn room_row_exists(&self, room_id: u32) -> bool {
        let in_mirror = {
            lock(&self.inner.ffmpeg_rooms)
                .iter()
                .any(|room| room.room_id == room_id)
        };
        in_mirror || self.store_has_room(room_id)
    }

    /// Re-key a legacy room stored under a short id (`old_id`) to its canonical
    /// room id (`new_id`): the `ffmpeg_rooms` mirror, the recording store's
    /// `Room`, `LiveSession`, `RecordingAttempt` and `DanmakuSession` rows, and
    /// the in-memory poll/runtime caches. Both files are persisted before the
    /// in-memory state is switched; `Ok(false)` means nothing was changed
    /// because the room is unknown or an active runtime/reservation owns one of
    /// the ids (the caller retries on a later poll once it is idle).
    ///
    /// Callers hold `monitor_transition_lock`.
    fn rekey_room_locked(&self, old_id: u32, new_id: u32) -> Result<bool, String> {
        if old_id == new_id || new_id == 0 {
            return Ok(false);
        }
        // Do not race an active runtime or an in-flight start/fallback that
        // still uses the old id: its finish path writes rows under that id.
        if {
            let active = lock(&self.inner.ffmpeg_active);
            active.contains_key(&old_id) || active.contains_key(&new_id)
        } {
            return Ok(false);
        }
        if {
            let reservations = lock(&self.inner.start_reservations);
            reservations.contains_key(&old_id) || reservations.contains_key(&new_id)
        } {
            return Ok(false);
        }
        let mirror_has_old = lock(&self.inner.ffmpeg_rooms)
            .iter()
            .any(|room| room.room_id == old_id);
        let store_has_old = self.store_has_room(old_id);
        if !mirror_has_old && !store_has_old {
            return Ok(false);
        }
        let stamp = now();
        // 1) Recording store: rename/merge the room row and every row carrying
        //    the old room id, then persist under the store lock.
        {
            let mut guard = lock(&self.inner.recording_store);
            if let Some(store) = guard.as_mut() {
                let mut next = store.clone();
                let mut changed = false;
                if let Some(position) = next.rooms.iter().position(|room| room.room_id == old_id) {
                    let old_room = next.rooms.remove(position);
                    if let Some(target) = next.rooms.iter_mut().find(|room| room.room_id == new_id) {
                        // The canonical row already exists and stays authoritative.
                        if target.name.trim().is_empty() && !old_room.name.trim().is_empty() {
                            target.name = old_room.name.clone();
                        }
                        if target.title.trim().is_empty() && !old_room.title.trim().is_empty() {
                            target.title = old_room.title.clone();
                        }
                        if target.cover.trim().is_empty() && !old_room.cover.trim().is_empty() {
                            target.cover = old_room.cover.clone();
                        }
                        if target.skip_live.is_none() && old_room.skip_live.is_some() {
                            target.skip_live = old_room.skip_live.clone();
                        }
                        target.updated_at = stamp;
                    } else {
                        let mut room = old_room;
                        room.room_id = new_id;
                        room.updated_at = stamp;
                        next.rooms.push(room);
                    }
                    changed = true;
                }
                for session in &mut next.sessions {
                    if session.room_id == old_id {
                        session.room_id = new_id;
                        session.updated_at = stamp;
                        changed = true;
                    }
                }
                for attempt in &mut next.attempts {
                    if attempt.room_id == old_id {
                        attempt.room_id = new_id;
                        changed = true;
                    }
                }
                for danmaku in &mut next.danmaku_sessions {
                    if danmaku.room_id == old_id {
                        danmaku.room_id = new_id;
                        changed = true;
                    }
                }
                if changed {
                    next.save(&self.inner.data_dir).map_err(|err| err.to_string())?;
                    *store = next;
                }
            }
        }
        // 2) Managed-room mirror: move the row (or drop the duplicate when the
        //    canonical row already exists).
        {
            let mut rooms = lock(&self.inner.ffmpeg_rooms);
            let mut changed = false;
            if let Some(position) = rooms.iter().position(|room| room.room_id == old_id) {
                let old_room = rooms.remove(position);
                if let Some(target) = rooms.iter_mut().find(|room| room.room_id == new_id) {
                    if target.name.trim().is_empty() && !old_room.name.trim().is_empty() {
                        target.name = old_room.name;
                    }
                    if target.title.trim().is_empty() && !old_room.title.trim().is_empty() {
                        target.title = old_room.title;
                    }
                    if target.skip_live.is_none() && old_room.skip_live.is_some() {
                        target.skip_live = old_room.skip_live;
                    }
                } else {
                    let mut room = old_room;
                    room.room_id = new_id;
                    rooms.push(room);
                }
                changed = true;
            } else if store_has_old && !rooms.iter().any(|room| room.room_id == new_id) {
                rooms.push(FfmpegManagedRoom {
                    room_id: new_id,
                    auto_record: false,
                    name: String::new(),
                    title: String::new(),
                    skip_live: None,
                });
                changed = true;
            }
            if changed {
                if let Err(err) = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms) {
                    self.inner.note_error(format!("保存录制房间镜像失败：{err}"));
                }
            }
        }
        // 3) In-memory caches keyed by room id.
        {
            let mut cache = lock(&self.inner.room_cache);
            if let Some(mut info) = cache.remove(&old_id) {
                info.room_id = new_id;
                cache.entry(new_id).or_insert(info);
            }
        }
        {
            let mut last = lock(&self.inner.room_last_poll);
            if let Some(at) = last.remove(&old_id) {
                last.entry(new_id).or_insert(at);
            }
        }
        {
            let mut retry = lock(&self.inner.ffmpeg_retry_at);
            if let Some(at) = retry.remove(&old_id) {
                retry.entry(new_id).or_insert(at);
            }
        }
        {
            let mut stop = lock(&self.inner.ffmpeg_manual_stop);
            if stop.remove(&old_id).is_some() {
                stop.entry(new_id).or_insert(());
            }
        }
        {
            let mut generations = lock(&self.inner.monitor_generation);
            let generation = generations.remove(&old_id).unwrap_or(0);
            let next = generations.entry(new_id).or_insert(0);
            *next = (*next).max(generation).wrapping_add(1);
        }
        {
            let mut pending = lock(&self.inner.auto_start_pending_poll);
            if pending.remove(&old_id) {
                pending.insert(new_id);
            }
        }
        Ok(true)
    }

    fn monitor_generation(&self, room_id: u32) -> u64 {
        lock(&self.inner.monitor_generation)
            .get(&room_id)
            .copied()
            .unwrap_or(0)
    }

    fn bump_monitor_generation(&self, room_id: u32) {
        let mut generations = lock(&self.inner.monitor_generation);
        let slot = generations.entry(room_id).or_insert(0);
        *slot = slot.wrapping_add(1);
    }

    /// Live-status poll source. Unit tests install a deterministic map so
    /// polling/auto-start behavior can be exercised without the network.
    fn fetch_room_info_for_poll(&self, room_id: u32) -> Result<LiveRoomInfo, String> {
        #[cfg(test)]
        {
            lock(&self.inner.polled_rooms).push(room_id);
            if let Some(map) = lock(&self.inner.test_room_info).as_ref() {
                return map
                    .get(&room_id)
                    .cloned()
                    .ok_or_else(|| format!("测试未提供直播间 {room_id} 的信息"));
            }
        }
        fetch_room_info(room_id)
    }

    /// Room-info source used by add-room (and short→canonical resolution).
    /// Unit tests install the same deterministic map as the poll seam.
    fn fetch_room_info_for_add(&self, room_id: u32) -> Result<LiveRoomInfo, String> {
        #[cfg(test)]
        {
            if let Some(map) = lock(&self.inner.test_room_info).as_ref() {
                return map
                    .get(&room_id)
                    .cloned()
                    .ok_or_else(|| format!("测试未提供直播间 {room_id} 的信息"));
            }
        }
        fetch_room_info(room_id)
    }

    /// Download the room cover next to the output when the recording session's
    /// frozen snapshot (not the current room config) asked for it.
    fn spawn_cover_download(&self, cover_url: String, cover_path: PathBuf) {
        #[cfg(test)]
        {
            if let Some(jobs) = lock(&self.inner.test_cover_jobs).as_mut() {
                jobs.push((cover_url, cover_path));
                return;
            }
        }
        let _ = thread::Builder::new()
            .name("blt-recorder-cover".into())
            .spawn(move || {
                let _ = ffmpeg_recorder::download_cover(&cover_url, &cover_path);
            });
    }

    /// Start the shared supervisor, which can run FFmpeg, mesio and embedded
    /// rooms concurrently under their effective room configuration. The desktop
    /// app calls this at startup; settings changes are applied live or at the
    /// next attempt and do not restart it. Calling it while running only
    /// refreshes the default-engine indicator.
    pub fn start_recorder(&self) -> Result<RecorderCached, String> {
        if self.inner.shutting_down.load(Ordering::SeqCst) {
            return Err("应用正在退出，取消启动录制引擎".into());
        }
        let engine = self.recorder_engine();
        // One supervisor manages every room and engine. Changing the default
        // engine (or calling start again) must not stop rooms that are already
        // recording, including rooms explicitly overridden to another engine.
        let already_running = lock(&self.inner.recorder).cached.running;
        if already_running {
            let changed = {
                let mut rec = lock(&self.inner.recorder);
                let changed = rec.cached.engine != engine;
                rec.cached.engine = engine;
                if changed {
            rec.cached.version = format!("多引擎录制（默认 {}）", managed_engine_label(engine));
                }
                changed
            };
            if changed {
                self.inner.bump();
            }
            return Ok(self.recorder_cached());
        }
        let result = self.start_ffmpeg_recorder();
        if let Err(err) = &result {
            let mut rec = lock(&self.inner.recorder);
            rec.cached.running = false;
            rec.cached.engine = engine;
            rec.cached.error.get_or_insert_with(|| err.clone());
        }
        if result.is_err() {
            self.inner.bump();
        }
        result
    }

    fn ffmpeg_update_cached(&self) {
        if !lock(&self.inner.recorder).cached.running {
            return;
        }
        let settings = lock(&self.inner.settings).clone();
        let rooms = lock(&self.inner.ffmpeg_rooms).clone();
        let cache = lock(&self.inner.room_cache).clone();
        let active_engines: HashMap<u32, RecorderEngine> = lock(&self.inner.ffmpeg_active)
            .iter()
            .map(|(room_id, proc)| (*room_id, proc.engine))
            .collect();
        let auto_records: HashMap<u32, bool> = rooms
            .iter()
            .map(|room| (room.room_id, self.room_auto_record(room.room_id)))
            .collect();
        let stored_covers: HashMap<u32, String> = lock(&self.inner.recording_store)
            .as_ref()
            .map(|store| store.rooms.iter().map(|room| (room.room_id, room.cover.clone())).collect())
            .unwrap_or_default();
        let views: Vec<RecorderRoom> = rooms.iter().map(|room| {
            let info = cache.get(&room.room_id);
            let recording = active_engines.contains_key(&room.room_id);
            let auto_record = auto_records.get(&room.room_id).copied().unwrap_or(false);
            // Status/identity follows the process actually running for this
            // room, or the room's effective preference while idle. Never the
            // global default alone.
            let engine = active_engines
                .get(&room.room_id)
                .copied()
                .unwrap_or_else(|| self.room_engine(&settings, room.room_id));
            let mut view = RecorderRoom {
                id: format!("{}-{}", managed_engine_prefix(engine), room.room_id), room_id: room.room_id,
                short_id: info.map(|i| i.short_id).unwrap_or(0), uid: info.map(|i| i.uid).unwrap_or(0),
                group_id: None,
                name: info.map(|i| i.uname.clone()).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| room.name.clone()),
                title: info.map(|i| i.title.clone()).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| room.title.clone()),
                cover: info.map(|i| i.cover.clone()).filter(|s| !s.trim().is_empty())
                    .or_else(|| stored_covers.get(&room.room_id).cloned())
                    .unwrap_or_default(),
                parent_area_name: None, area_name: None, is_streaming: false,
                is_recording: recording, auto_record,
            };
            recording::project_recorder_room(
                &mut view,
                auto_record,
                info.map(|i| i.live_status).unwrap_or(0),
            );
            view
        }).collect();
        let mut rec = lock(&self.inner.recorder);
        rec.cached.rooms = views;
        rec.cached.last_sync = Some(now());
    }

    fn ffmpeg_emit_event(
        &self,
        room_id: u32,
        event_type: &str,
        session_id: &str,
        records_root: &Path,
        output: Option<&Path>,
        duration: Option<f64>,
        size: Option<u64>,
    ) {
        self.ffmpeg_emit_event_with_id(
            room_id,
            event_type,
            session_id,
            records_root,
            output,
            duration,
            size,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn ffmpeg_emit_event_with_id(
        &self,
        room_id: u32,
        event_type: &str,
        session_id: &str,
        records_root: &Path,
        output: Option<&Path>,
        duration: Option<f64>,
        size: Option<u64>,
        event_id: Option<&str>,
    ) {
        let info = lock(&self.inner.room_cache).get(&room_id).cloned();
        let managed = lock(&self.inner.ffmpeg_rooms).iter().find(|r| r.room_id == room_id).cloned().unwrap_or_default();
        let name = info.as_ref().map(|i| i.uname.clone()).filter(|s| !s.trim().is_empty()).unwrap_or(managed.name);
        let title = info.as_ref().map(|i| i.title.clone()).filter(|s| !s.trim().is_empty()).unwrap_or(managed.title);
        let mut data = serde_json::Map::new();
        data.insert("SessionId".into(), json!(session_id));
        if let Some(output) = output {
            let relative = output
                .strip_prefix(records_root)
                .unwrap_or(output);
            data.insert("RelativePath".into(), json!(relative.to_string_lossy().replace('\\', "/")));
            if let Some(size) = size { data.insert("FileSize".into(), json!(size)); }
            if let Some(duration) = duration { data.insert("Duration".into(), json!(duration)); }
        }
        let payload = json!({
            "version": 3,
            "type": event_type,
            "id": event_id.map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            "occurredAt": now().to_rfc3339(),
            "room": {"number": room_id, "name": name, "title": title},
            "data": Value::Object(data),
            // Internal-only trusted marker; the public webhook server does not
            // accept this path, and external normalizers ignore this field.
            "_loomRecordsRoot": records_root.to_string_lossy(),
        });
        let _ = self.inner.clone().ingest_webhook("/webhook/internal-ffmpeg", payload);
    }

    /// Deterministic internal event id for a per-part transition so a repeated
    /// reconcile (tick racing a stop/finalize) cannot double-emit the same
    /// opening or closing event.
    fn ffmpeg_emit_part_event(
        &self,
        ctx: &PartContext,
        event_type: &str,
        path: &Path,
        duration: Option<f64>,
        size: Option<u64>,
    ) {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.to_string_lossy().to_lowercase().hash(&mut hasher);
        let kind = if event_type.ends_with("opened") {
            "opened"
        } else {
            "closed"
        };
        let id = format!(
            "loom-part-{}-{}-{:016x}",
            ctx.session_id,
            kind,
            hasher.finish()
        );
        self.ffmpeg_emit_event_with_id(
            ctx.room_id,
            event_type,
            &ctx.session_id,
            &ctx.records_root,
            Some(path),
            duration,
            size,
            Some(&id),
        );
    }

    /// Before the embedded engine starts rooms, inspect leftover `_PARTnnn`
    /// files. Embedded part names are final: recovery preserves valid parts in
    /// place and removes zero-byte (media-less) parts. It never renames files.
    /// Checks the global and every room's effective records directory and runs
    /// at most once per process, before any supervisor/start.
    fn recover_embedded_parts(&self, settings: &Settings) {
        // Only scan while the supervisor is not running. Scanning during a
        // live supervisor could inspect/delete `_PARTnnn` files that an active
        // embedded session is still writing. Such a race
        // could leave callbacks/finalization looking for missing paths and
        // corrupt attribution of the recording. Leftovers from an active-session
        // crash are recovered at the next supervisor start, after shutdown has
        // drained every runtime.
        // At most one attempt per process. Even "cached.running == false" is not
        // enough: a manual start can run before the supervisor is started, and
        // a timed-out native stop deliberately detaches a worker that may still
        // be writing. Once this flag is set, no later supervisor restart can
        // rename those files; leftovers are recovered by the next process.
        if self.inner.embedded_recovery_done.swap(true, Ordering::SeqCst) {
            return;
        }
        if lock(&self.inner.recorder).cached.running
            || self.inner.recorder_stopping.load(Ordering::SeqCst) > 0
            || self.inner.shutting_down.load(Ordering::SeqCst)
            || !lock(&self.inner.ffmpeg_active).is_empty()
            || !lock(&self.inner.start_reservations).is_empty()
        {
            return;
        }
        let mut roots = vec![PathBuf::from(&settings.records_dir)];
        for room in lock(&self.inner.ffmpeg_rooms).clone() {
            if let Ok(config) = recording::EffectiveConfig::resolve(
                settings,
                &self.inner.recording_room_overrides(room.room_id),
            ) {
                roots.push(PathBuf::from(config.records_dir.value));
            }
        }
        roots.sort();
        roots.dedup();
        let mut report = embedded_engine::RecoveryReport::default();
        for root in roots {
            let part = embedded_engine::recover_leftover_parts(&root);
            report.preserved.extend(part.preserved);
            report.removed_empty += part.removed_empty;
            report.failures.extend(part.failures);
            report.truncated |= part.truncated;
        }
        if !report.preserved.is_empty() || report.removed_empty > 0 {
            self.inner.push_notification(
                "已检查内嵌录播姬遗留分段文件",
                &format!(
                    "启动前检查保留了 {} 个上次异常退出遗留的有效分段文件（保持引擎最终文件名，不改名），清理了 {} 个零字节空分段；它们未关联到录制尝试。",
                    report.preserved.len(),
                    report.removed_empty
                ),
                "warning",
            );
            self.inner.bump();
        }
        if report.truncated {
            self.inner.note_error("内嵌录播姬遗留分段扫描达到目录上限，部分目录未检查；可在录制目录中手动查找 _PART 文件".into());
        }
        if !report.failures.is_empty() {
            self.inner.note_error(format!("恢复内嵌录播姬遗留分段失败：{}", report.failures.join("；")));
        }
    }

    /// Remove leftover hidden `.loom-split/<session>/` intermediate directories
    /// from a previous process that died while a size-segmented recording was
    /// open. Only intermediates live there; final FLV/TS/MKV/MP4 parts are
    /// never touched.
    ///
    /// The splitter creates intermediates under
    /// `<effective records dir>/.loom-split/<session>/`, a root this scan
    /// reaches directly. The records tree is also walked (bounded, without
    /// following symlinks/junctions and never descending into a `.loom-split`
    /// tree) so owner/name-rule subdirectories that older versions used as
    /// `<output parent>/.loom-split/<session>/` are cleaned too. Only
    /// UUID-named session directories are removed: a user name rule may
    /// legitimately contain a literal `.loom-split` component with final files
    /// directly or in non-session subdirectories, and those are left alone.
    ///
    /// Runs at most once per process, and only after a real pass: skipped calls
    /// (supervisor running, start reservation, stopping/shutdown, or a live or
    /// detached size-splitter pipeline still unfinished) leave the once flag
    /// clear so a later supervisor start can retry. FLV partial parts are final
    /// files: they stay in place and are recovered by ordinary row recovery,
    /// while an open non-FLV part has no final file yet and recovers as Missing.
    fn recover_split_intermediates(&self, settings: &Settings) {
        if self.inner.split_recovery_done.load(Ordering::SeqCst) {
            return;
        }
        // Active and detached pipelines (background completion after a stop
        // drain timeout) are registered from start until their snapshot
        // finishes. Prune finished ones; any unfinished one vetoes cleanup.
        let live_paths: Vec<PathBuf> = {
            let mut pipelines = lock(&self.inner.split_pipelines);
            pipelines.retain(|_, pipeline| !pipeline.snapshot.is_finished());
            pipelines
                .values()
                .map(|pipeline| pipeline.intermediate_dir.clone())
                .collect()
        };
        if !live_paths.is_empty()
            || lock(&self.inner.recorder).cached.running
            || self.inner.recorder_stopping.load(Ordering::SeqCst) > 0
            || self.inner.shutting_down.load(Ordering::SeqCst)
            || !lock(&self.inner.ffmpeg_active).is_empty()
            || !lock(&self.inner.start_reservations).is_empty()
        {
            return;
        }
        // Claim the pass only now. Another concurrent caller may have claimed
        // it between the checks and this swap; only one performs the pass.
        if self.inner.split_recovery_done.swap(true, Ordering::SeqCst) {
            return;
        }
        let mut roots = vec![PathBuf::from(&settings.records_dir)];
        for room in lock(&self.inner.ffmpeg_rooms).clone() {
            if let Ok(config) = recording::EffectiveConfig::resolve(
                settings,
                &self.inner.recording_room_overrides(room.room_id),
            ) {
                roots.push(PathBuf::from(config.records_dir.value));
            }
        }
        // Output paths are derived from `std::path::absolute(records_dir)`;
        // scan the same absolute roots even when settings store a relative
        // records directory.
        for root in &mut roots {
            *root = std::path::absolute(&*root).unwrap_or_else(|_| root.clone());
        }
        roots.sort();
        roots.dedup();
        let mut removed = 0usize;
        let mut failures = Vec::new();
        let mut truncated = false;
        for root in roots {
            let (hidden_dirs, root_truncated) = collect_split_dirs(&root);
            truncated |= root_truncated;
            for hidden in hidden_dirs {
                let Ok(entries) = fs::read_dir(&hidden) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(kind) = entry.file_type() else { continue };
                    // Never follow symlinks/junctions out of the hidden tree.
                    if !kind.is_dir() {
                        continue;
                    }
                    let path = entry.path();
                    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    // The splitter's private sessions are UUID directories.
                    // Anything else may be user output under a literal
                    // `.loom-split` name-rule component: leave it untouched.
                    if uuid::Uuid::parse_str(name).is_err() {
                        continue;
                    }
                    if live_paths.iter().any(|live| {
                        path.starts_with(live) || live.starts_with(&path)
                    }) {
                        continue;
                    }
                    match fs::remove_dir_all(&path) {
                        Ok(()) => removed += 1,
                        Err(err) => failures.push(format!("{}：{err}", path.display())),
                    }
                }
                // Only removes the hidden directory when nothing else (for
                // example a user's literal `.loom-split` output) lives in it.
                let _ = fs::remove_dir(&hidden);
            }
        }
        if removed > 0 {
            self.inner.push_notification(
                "已清理遗留的分段中间文件",
                &format!(
                    "启动前清理了 {removed} 个上次异常退出遗留的 .loom-split 分段中间会话目录；FLV 最终分段保持原位，非 FLV 未完成转封装的零散分段没有最终文件。"
                ),
                "warning",
            );
            self.inner.bump();
        }
        if truncated {
            self.inner.note_error(
                "遗留 .loom-split 扫描达到目录深度/条目上限，部分子目录未检查；可手动检查录制目录中的 .loom-split"
                    .into(),
            );
        }
        if !failures.is_empty() {
            self.inner.note_error(format!(
                "清理遗留 .loom-split 中间目录失败：{}",
                failures.join("；")
            ));
        }
    }

    fn part_ordinal(base: &Path, part: &Path, marker: &str) -> Option<u32> {
        let stem = base.file_stem()?.to_string_lossy();
        let ext = base.extension().and_then(|ext| ext.to_str()).unwrap_or("flv");
        let name = part.file_name()?.to_str()?;
        let rest = name
            .strip_prefix(&format!("{stem}{marker}"))?
            .strip_suffix(&format!(".{ext}"))?;
        if rest.len() < 3 || !rest.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        rest.parse().ok()
    }

    fn part_opened_at(path: &Path, fallback: chrono::DateTime<chrono::Utc>) -> chrono::DateTime<chrono::Utc> {
        fs::metadata(path)
            .and_then(|meta| meta.created())
            .map(chrono::DateTime::<chrono::Utc>::from)
            .unwrap_or(fallback)
    }

    /// Duration stored on a closed part row and reported by its closed event.
    /// A splitter's media duration is authoritative; wall-clock open/close is
    /// only the fallback for runtimes that have no media timeline (for example
    /// an embedded callback with a missing timestamp or a file-creation anchor).
    fn closed_part_duration_seconds(
        stamp: chrono::DateTime<chrono::Utc>,
        opened_at: chrono::DateTime<chrono::Utc>,
        media_duration_ms: Option<u64>,
    ) -> f64 {
        media_duration_ms
            .map(|ms| ms as f64 / 1000.0)
            .unwrap_or_else(|| {
                (stamp - opened_at).num_milliseconds().max(0) as f64 / 1000.0
            })
    }

    fn remove_empty_part(&self, path: &Path) {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => self
                .inner
                .note_error(format!("无法移除空分段 {}：{err}", path.display())),
        }
    }

    /// Discover parts that are known to be closed (embedded) or currently
    /// visible (FFmpeg/mesio Time). Empty/`hasMedia: false` parts are removed
    /// here and never reach media rows or events.
    fn observe_parts(&self, ctx: &PartContext, finished: bool) -> Vec<PartObservation> {
        if ctx.engine == RecorderEngine::BililiveFlv {
            let Some(report) = &ctx.native_report else {
                return Vec::new();
            };
            let snapshot = report.snapshot();
            // (wall time at open, came from the engine's PartOpened callback)
            let mut open_times: HashMap<String, (chrono::DateTime<chrono::Utc>, bool)> = snapshot
                .opened_parts
                .iter()
                .map(|open| {
                    (
                        embedded_engine::part_path_key(&open.path),
                        (
                            open.opened_at.unwrap_or(ctx.started_at),
                            open.opened_at.is_some(),
                        ),
                    )
                })
                .collect();
            let mut anchor_for = |path: &Path,
                                  fallback: chrono::DateTime<chrono::Utc>|
             -> (chrono::DateTime<chrono::Utc>, recording::DanmakuAnchorQuality) {
                match open_times.remove(&embedded_engine::part_path_key(path)) {
                    Some((opened_at, true)) => {
                        (opened_at, recording::DanmakuAnchorQuality::Callback)
                    }
                    Some((opened_at, false)) => {
                        (opened_at, recording::DanmakuAnchorQuality::FileCreation)
                    }
                    None => {
                        let created = fs::metadata(path)
                            .ok()
                            .and_then(|meta| meta.created().ok())
                            .is_some();
                        let opened_at = Self::part_opened_at(path, fallback);
                        (
                            opened_at,
                            if created {
                                recording::DanmakuAnchorQuality::FileCreation
                            } else {
                                recording::DanmakuAnchorQuality::Observed
                            },
                        )
                    }
                }
            };
            let mut observations = Vec::new();
            let reported_closed: HashSet<String> = snapshot
                .closed_parts
                .iter()
                .map(|record| embedded_engine::part_path_key(&record.path))
                .collect();
            let scanned_paths = if finished {
                embedded_engine::part_paths(&ctx.output)
            } else {
                Vec::new()
            };
            let scanned_keys: HashSet<String> = scanned_paths
                .iter()
                .map(|path| embedded_engine::part_path_key(path))
                .collect();
            // H2: a part the engine has opened is a real segment target from
            // `PartOpened` on (its final `<base>_PARTnnn` path is already
            // known). Its video row and XML binding are created at the next
            // supervisor observation, so rows arriving while it is open are
            // routed to it instead of waiting in the pre-open FIFO until
            // `PartClosed`. Parts that also have a closed/reported/scanned
            // observation are handled by the closed loops below.
            for open in &snapshot.opened_parts {
                let key = embedded_engine::part_path_key(&open.path);
                if reported_closed.contains(&key) || scanned_keys.contains(&key) {
                    continue;
                }
                let path = embedded_engine::on_disk_spelling(&open.path);
                let metadata = fs::metadata(&path);
                let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
                let (opened_at, anchor_quality) = match open.opened_at {
                    Some(opened_at) => (opened_at, recording::DanmakuAnchorQuality::Callback),
                    None => {
                        let created = metadata
                            .as_ref()
                            .ok()
                            .and_then(|meta| meta.created().ok())
                            .is_some();
                        (
                            Self::part_opened_at(&path, ctx.started_at),
                            if created {
                                recording::DanmakuAnchorQuality::FileCreation
                            } else {
                                recording::DanmakuAnchorQuality::Observed
                            },
                        )
                    }
                };
                observations.push(PartObservation {
                    path,
                    index: embedded_engine::part_index(&ctx.output, &open.path),
                    opened_at,
                    close: false,
                    size,
                    empty: false,
                    anchor_quality,
                    duration_ms: None,
                    missing: false,
                });
            }
            for record in &snapshot.closed_parts {
                let metadata = fs::metadata(&record.path);
                let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
                let index = embedded_engine::part_index(&ctx.output, &record.path);
                let (opened_at, anchor_quality) = anchor_for(&record.path, ctx.started_at);
                if record.has_media == Some(false)
                    || size == 0
                    || !metadata.as_ref().is_ok_and(|meta| meta.is_file())
                {
                    if metadata.is_ok() {
                        self.remove_empty_part(&record.path);
                    }
                    // R4/H3: empty or metadata-only part. If it was observed
                    // open, `reconcile_recording_parts` retracts its row/binding
                    // and discards its rows; otherwise this is a no-op and the
                    // shared pre-open buffer is left untouched.
                    observations.push(PartObservation {
                        path: embedded_engine::on_disk_spelling(&record.path),
                        index,
                        opened_at,
                        close: true,
                        size: 0,
                        empty: true,
                        anchor_quality,
                        duration_ms: None,
                        missing: false,
                    });
                    continue;
                }
                observations.push(PartObservation {
                    path: embedded_engine::on_disk_spelling(&record.path),
                    index,
                    opened_at,
                    close: true,
                    size,
                    empty: false,
                    anchor_quality,
                    duration_ms: None,
                    missing: false,
                });
            }
            // A missing PartClosed callback (for example after an abnormal
            // engine exit) still leaves its part on disk. Only trust the
            // filesystem once the runtime has finished; an active part may
            // still be empty.
            if finished {
                for scanned in scanned_paths {
                    if reported_closed.contains(&embedded_engine::part_path_key(&scanned)) {
                        continue;
                    }
                    let metadata = fs::metadata(&scanned);
                    let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
                    let (opened_at, anchor_quality) = anchor_for(&scanned, ctx.started_at);
                    let index = embedded_engine::part_index(&ctx.output, &scanned);
                    if size == 0 || !metadata.as_ref().is_ok_and(|meta| meta.is_file()) {
                        if metadata.is_ok() {
                            self.remove_empty_part(&scanned);
                        }
                        observations.push(PartObservation {
                            path: scanned.clone(),
                            index,
                            opened_at,
                            close: true,
                            size: 0,
                            empty: true,
                            anchor_quality,
                            duration_ms: None,
                            missing: false,
                        });
                        continue;
                    }
                    observations.push(PartObservation {
                        path: embedded_engine::on_disk_spelling(&scanned),
                        index,
                        opened_at,
                        close: true,
                        size,
                        empty: false,
                        anchor_quality,
                        duration_ms: None,
                        missing: false,
                    });
                }
                // An opened part with neither a PartClosed callback nor a file
                // on disk at the end must not leave an open video row/binding
                // and temp XML behind: treat it as empty (retract).
                for open in &snapshot.opened_parts {
                    let key = embedded_engine::part_path_key(&open.path);
                    if reported_closed.contains(&key) || scanned_keys.contains(&key) {
                        continue;
                    }
                    let (opened_at, anchor_quality) = match open.opened_at {
                        Some(opened_at) => {
                            (opened_at, recording::DanmakuAnchorQuality::Callback)
                        }
                        None => (
                            Self::part_opened_at(&open.path, ctx.started_at),
                            recording::DanmakuAnchorQuality::Observed,
                        ),
                    };
                    observations.push(PartObservation {
                        path: embedded_engine::on_disk_spelling(&open.path),
                        index: embedded_engine::part_index(&ctx.output, &open.path),
                        opened_at,
                        close: true,
                        size: 0,
                        empty: true,
                        anchor_quality,
                        duration_ms: None,
                        missing: false,
                    });
                }
            }
            observations.sort_by_key(|part| {
                (part.index.unwrap_or(u32::MAX), part.path.clone())
            });
            // Duplicate PartClosed callbacks (or a callback plus the filesystem
            // scan) may report the same part with a different case spelling.
            // Never count it twice: keep one observation per case-folded path.
            observations.dedup_by(|a, b| {
                embedded_engine::part_path_key(&a.path) == embedded_engine::part_path_key(&b.path)
            });
            return observations;
        }
        // Size mode for FFmpeg/mesio: parts come from the host splitter's
        // snapshot (the same snapshot the update pump applied). Open parts are
        // visible for tick/reap; closed parts are final; a Failed part (remux
        // failure) is never an observation, the pump marks its row Failed.
        if ctx.segment_mode == RecorderSegmentMode::Size {
            let Some(split) = &ctx.split else {
                return Vec::new();
            };
            let snapshot = split.snapshot();
            let mut observations = Vec::new();
            for part in snapshot.parts {
                match part.outcome {
                    crate::split_recording::SplitPartOutcome::Failed { .. } => continue,
                    crate::split_recording::SplitPartOutcome::Open => {
                        // For a direct-FLV target the open part is a valid
                        // partial FLV; its current size is read from disk. A
                        // non-FLV open part has no final file yet (size 0).
                        let size = fs::metadata(&part.final_path)
                            .ok()
                            .filter(|meta| meta.is_file())
                            .map(|meta| meta.len())
                            .unwrap_or(0);
                        observations.push(PartObservation {
                            path: part.final_path,
                            index: Some(part.index),
                            opened_at: part.opened_at,
                            close: false,
                            size,
                            empty: false,
                            anchor_quality: recording::DanmakuAnchorQuality::Callback,
                            duration_ms: None,
                            missing: false,
                        });
                    }
                    crate::split_recording::SplitPartOutcome::Closed {
                        size_bytes,
                        duration_ms,
                        ..
                    } => {
                        // The snapshot size is only a hint: the published final
                        // may have been deleted/quarantined or truncated after
                        // its remux. Re-stat before trusting/counting it, and
                        // report a missing final so its row becomes Missing
                        // instead of staying a counted Closed row. A transient
                        // I/O/permission error keeps the snapshot size; only
                        // "gone" (or not a non-empty regular file) is missing.
                        let observed = match fs::metadata(&part.final_path) {
                            Ok(meta) if meta.is_file() && meta.len() > 0 => Some(meta.len()),
                            Ok(_) => None,
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    std::io::ErrorKind::NotFound
                                        | std::io::ErrorKind::NotADirectory
                                ) =>
                            {
                                None
                            }
                            Err(_) => Some(size_bytes),
                        };
                        match observed {
                            Some(actual) => observations.push(PartObservation {
                                path: part.final_path,
                                index: Some(part.index),
                                opened_at: part.opened_at,
                                close: true,
                                size: actual,
                                empty: false,
                                anchor_quality: recording::DanmakuAnchorQuality::Callback,
                                duration_ms: Some(duration_ms),
                                missing: false,
                            }),
                            None => observations.push(PartObservation {
                                path: part.final_path,
                                index: Some(part.index),
                                opened_at: part.opened_at,
                                close: true,
                                size: 0,
                                empty: false,
                                anchor_quality: recording::DanmakuAnchorQuality::Callback,
                                duration_ms: None,
                                missing: true,
                            }),
                        }
                    }
                }
            }
            observations.sort_by_key(|part| (part.index.unwrap_or(u32::MAX), part.path.clone()));
            observations.dedup_by(|a, b| {
                embedded_engine::part_path_key(&a.path) == embedded_engine::part_path_key(&b.path)
            });
            return observations;
        }
        if ctx.segment_mode != RecorderSegmentMode::Time {
            return Vec::new();
        }
        let parts = match ctx.engine {
            RecorderEngine::Mesio => crate::mesio::existing_segment_outputs(&ctx.output),
            RecorderEngine::Ffmpeg => {
                ffmpeg_recorder::existing_segment_outputs(&ctx.output, ctx.output_container)
            }
            RecorderEngine::BililiveFlv => Vec::new(),
        };
        let max_index = parts
            .iter()
            .filter_map(|part| Self::part_ordinal(&ctx.output, part, "_part"))
            .max();
        let mut observations = Vec::new();
        for part in parts {
            let metadata = fs::metadata(&part);
            let size = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
            let index = Self::part_ordinal(&ctx.output, &part, "_part");
            let created = metadata
                .as_ref()
                .ok()
                .and_then(|meta| meta.created().ok())
                .is_some();
            let anchor_quality = if created {
                recording::DanmakuAnchorQuality::FileCreation
            } else {
                recording::DanmakuAnchorQuality::Observed
            };
            let opened_at = Self::part_opened_at(&part, ctx.started_at);
            if size == 0 {
                if finished && metadata.is_ok() {
                    self.remove_empty_part(&part);
                    observations.push(PartObservation {
                        path: part.clone(),
                        index,
                        opened_at,
                        close: true,
                        size: 0,
                        empty: true,
                        anchor_quality,
                        duration_ms: None,
                        missing: false,
                    });
                }
                continue;
            }
            if !metadata.as_ref().is_ok_and(|meta| meta.is_file()) {
                continue;
            }
            let close = finished
                || index
                    .zip(max_index)
                    .is_some_and(|(index, latest)| index < latest);
            observations.push(PartObservation {
                path: part.clone(),
                index,
                opened_at,
                close,
                size,
                empty: false,
                anchor_quality,
                duration_ms: None,
                missing: false,
            });
        }
        observations.sort_by_key(|part| (part.index.unwrap_or(u32::MAX), part.path.clone()));
        observations.dedup_by(|a, b| {
            embedded_engine::part_path_key(&a.path) == embedded_engine::part_path_key(&b.path)
        });
        observations
    }

    /// Idempotently create/open/close one domain media row for a valid part and
    /// report which transitions happened so the caller can emit exactly one
    /// opening/closing WebHook event. Part names are never changed.
    #[allow(clippy::too_many_arguments)]
    fn recording_reconcile_part(
        &self,
        ctx: &PartContext,
        path: &Path,
        segment_index: Option<u32>,
        opened_at: chrono::DateTime<chrono::Utc>,
        close: bool,
        size: u64,
        media_duration_ms: Option<u64>,
    ) -> Result<PartReconcile, String> {
        let stamp = now();
        let mut result = PartReconcile {
            created: false,
            closed_now: false,
            closed_at: None,
            ..Default::default()
        };
        if ctx.attempt_id.is_empty() {
            // Degraded-store mode: the supervisor still runs and emits
            // events; deterministic event ids keep repeated ticks idempotent.
            result.created = true;
            result.closed_now = close && size > 0;
            result.closed_at = (close && size > 0).then_some(stamp);
            return Ok(result);
        }
        let mut guard = lock(&self.inner.recording_store);
        let Some(store) = guard.as_mut() else {
            result.created = true;
            result.closed_now = close && size > 0;
            result.closed_at = (close && size > 0).then_some(stamp);
            return Ok(result);
        };
        let mut next = store.clone();
        let owner = recording::MediaFileOwner::attempt(ctx.attempt_id.clone());
        let relative = path
            .strip_prefix(&ctx.records_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let existing = next
            .media_files
            .iter()
            .position(|media| {
                media.owner == owner
                    && embedded_engine::part_path_key(Path::new(&media.path))
                        == embedded_engine::part_path_key(path)
            });
        let mut changed = false;
        let media_id;
        if let Some(index) = existing {
            media_id = next.media_files[index].id.clone();
            let media = &mut next.media_files[index];
            if media.segment_index.is_none() && segment_index.is_some() {
                media.segment_index = segment_index;
                changed = true;
            }
            if !media.state.is_terminal() {
                if media.state == recording::MediaFileState::Opening {
                    media.mark_writing().map_err(|err| err.to_string())?;
                    changed = true;
                }
                if close {
                    if matches!(
                        media.state,
                        recording::MediaFileState::Opening | recording::MediaFileState::Writing
                    ) {
                        media.begin_finalizing().map_err(|err| err.to_string())?;
                        changed = true;
                    }
                    if media.state == recording::MediaFileState::Finalizing {
                        let duration = Self::closed_part_duration_seconds(
                            stamp,
                            media.opened_at,
                            media_duration_ms,
                        );
                        if size > 0 {
                            media
                                .close(stamp, size, Some(duration))
                                .map_err(|err| err.to_string())?;
                            result.closed_now = true;
                            result.closed_at = Some(stamp);
                        } else {
                            media
                                .fail(stamp, "录制分段为空，未登记为有效媒体")
                                .map_err(|err| err.to_string())?;
                        }
                        changed = true;
                    }
                }
            }
            if close
                && media.state == recording::MediaFileState::Closed
                && size > 0
                && media.size_bytes != size
            {
                // A later observation re-stat'ed the published final: keep the
                // closed row's size in sync with the actual file length
                // instead of the splitter snapshot's hint.
                media.size_bytes = size;
                changed = true;
            }
        } else {
            // A tick that raced a finalizer must not add a new part row to an
            // already-ended local session/terminal attempt.
            let session_terminal = next
                .sessions
                .iter()
                .find(|session| session.id == ctx.session_id)
                .is_some_and(|session| session.state.is_terminal())
                || next
                    .attempts
                    .iter()
                    .find(|attempt| attempt.id == ctx.attempt_id)
                    .is_some_and(|attempt| attempt.state.is_terminal());
            if session_terminal {
                return Ok(PartReconcile::default());
            }
            let id = uuid::Uuid::new_v4().to_string();
            let mut media = recording::MediaFile::new(
                id.clone(),
                ctx.session_id.clone(),
                owner.clone(),
                recording::MediaFileKind::Video,
                path.to_string_lossy().into_owned(),
                relative,
                opened_at,
            );
            media.segment_index = segment_index;
            media.mark_writing().map_err(|err| err.to_string())?;
            if close {
                media.begin_finalizing().map_err(|err| err.to_string())?;
                if size > 0 {
                    let duration = Self::closed_part_duration_seconds(
                        stamp,
                        opened_at,
                        media_duration_ms,
                    );
                    media
                        .close(stamp, size, Some(duration))
                        .map_err(|err| err.to_string())?;
                    result.closed_at = Some(stamp);
                } else {
                    media
                        .fail(stamp, "录制分段为空，未登记为有效媒体")
                        .map_err(|err| err.to_string())?;
                }
            }
            next.media_files.push(media);
            changed = true;
            media_id = id;
            result.created = true;
            result.closed_now = close && size > 0;
        }
        // The attempt and session both link every registered part.
        if let Some(attempt) = next
            .attempts
            .iter_mut()
            .find(|attempt| attempt.id == ctx.attempt_id)
        {
            if !attempt.media_files.contains(&media_id) {
                attempt.media_files.push(media_id.clone());
                changed = true;
            }
        }
        if let Some(session) = next
            .sessions
            .iter_mut()
            .find(|session| session.id == ctx.session_id)
        {
            if !session.media_files.contains(&media_id) {
                session.media_files.push(media_id.clone());
                changed = true;
            }
            if changed {
                session.updated_at = stamp;
            }
        }
        result.media_id = media_id;
        if changed {
            next.save(&self.inner.data_dir).map_err(|err| err.to_string())?;
            *store = next;
            drop(guard);
            self.inner.bump();
        }
        Ok(result)
    }

    /// A size part that was previously observed/published is gone (deleted,
    /// quarantined, replaced by a non-file, or truncated to zero bytes). Mark
    /// its existing video row Missing even when it had already been Closed,
    /// close/discard a still-open XML binding, and report the loss once.
    /// Never creates a row and never emits a FileClosed event.
    fn recording_mark_part_missing(&self, ctx: &PartContext, path: &Path) {
        if ctx.attempt_id.is_empty() {
            return;
        }
        let stamp = now();
        let owner = recording::MediaFileOwner::attempt(ctx.attempt_id.clone());
        let mut media_id = String::new();
        let mut changed = false;
        {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else {
                return;
            };
            let mut next = store.clone();
            if let Some(media) = next.media_files.iter_mut().find(|media| {
                media.owner == owner
                    && media.kind == recording::MediaFileKind::Video
                    && embedded_engine::part_path_key(Path::new(&media.path))
                        == embedded_engine::part_path_key(path)
            }) {
                media_id = media.id.clone();
                if matches!(
                    media.state,
                    recording::MediaFileState::Opening | recording::MediaFileState::Writing
                ) {
                    let _ = media.begin_finalizing();
                }
                if matches!(
                    media.state,
                    recording::MediaFileState::Finalizing | recording::MediaFileState::Closed
                ) && media
                    .mark_missing_after_close(
                        stamp,
                        "分段最终文件在收尾前丢失或已变为空文件",
                    )
                    .is_ok()
                {
                    changed = true;
                }
            }
            if changed {
                // A Sealed binding requires both its video and XML rows to be
                // Closed. A video row that just became Missing cannot keep a
                // sealed pairing: invalidate the binding and its XML row in the
                // same store transaction so the store stays consistent. The
                // physical XML file is retained for manual recovery; non-sealed
                // bindings are closed/failed below through the normal path.
                if let Some(binding_index) = next
                    .danmaku_bindings
                    .iter()
                    .position(|binding| binding.video_media_id == media_id)
                {
                    let xml_media_id = next.danmaku_bindings[binding_index]
                        .xml_media_id
                        .clone();
                    let binding = &mut next.danmaku_bindings[binding_index];
                    if binding.state == recording::DanmakuBindingState::Sealed {
                        binding.state = recording::DanmakuBindingState::Failed;
                        binding.closed_at.get_or_insert(stamp);
                        binding.error = Some(
                            "关联的视频分段最终文件丢失，弹幕 XML 不再作为有效配对（文件保留以便手动恢复）"
                                .into(),
                        );
                        if let Some(xml) =
                            next.media_files.iter_mut().find(|media| media.id == xml_media_id)
                        {
                            let _ = xml.fail_after_close(
                                stamp,
                                "关联的视频分段最终文件丢失，弹幕文件不再配对",
                            );
                        }
                    }
                }
                if let Err(err) = next.save(&self.inner.data_dir) {
                    self.inner
                        .note_error(format!("保存丢失分段状态失败：{err}"));
                    return;
                }
                *store = next;
            }
        }
        if !changed {
            return;
        }
        if !media_id.is_empty() {
            crate::danmaku_binding::close_binding_for_video(&self.inner, &media_id, false);
        }
        self.recording_add_attempt_warning(
            &ctx.attempt_id,
            &format!("分段最终文件丢失，已标记为 Missing：{}", path.display()),
        );
        self.inner.note_error(format!(
            "直播间 {} 的分段最终文件丢失或为空，已标记为 Missing：{}",
            ctx.room_id,
            path.display()
        ));
    }

    /// Register and (when requested) emit per-part events for every valid part
    /// of a segmented runtime. Safe to call repeatedly while the runtime is
    /// active: rows are deduplicated by owner/path and events are only emitted
    /// for row transitions.
    fn reconcile_recording_parts(
        &self,
        ctx: &PartContext,
        finished: bool,
        emit_events: bool,
    ) -> PartSummary {
        // Serialize with finish/finalize: a tick that already observed the
        // runtime must not create/close a row or binding for an attempt while
        // (or after) its finish Phase 2 seals the bindings. Terminal
        // sessions/attempts are also refused below.
        let _finish = lock(&self.inner.finish_lock);
        self.reconcile_recording_parts_locked(ctx, finished, emit_events)
    }

    fn reconcile_recording_parts_locked(
        &self,
        ctx: &PartContext,
        finished: bool,
        emit_events: bool,
    ) -> PartSummary {
        let mut summary = PartSummary::default();
        for observation in self.observe_parts(ctx, finished) {
            let close = observation.close || finished;
            if observation.missing {
                // A final part that disappeared (even after its row was
                // Closed) must become Missing and stop counting as valid
                // output. It gets no FileClosed event and no new row.
                self.recording_mark_part_missing(ctx, &observation.path);
                continue;
            }
            if observation.empty {
                // R4/H3: an empty/metadata-only part never becomes a media row
                // or XML. If it was observed open, retract the row/binding and
                // fail its segment with NoMedia (rows assigned to it are
                // discarded and counted). A closed empty record without a row
                // is a no-op: no actor target is opened, so the shared pre-open
                // buffer is never drained for an empty part.
                crate::danmaku_binding::retract_empty_video_part(
                    &self.inner,
                    &ctx.attempt_id,
                    &observation.path,
                );
                continue;
            }
            match self.recording_reconcile_part(
                ctx,
                &observation.path,
                observation.index,
                observation.opened_at,
                close,
                observation.size,
                observation.duration_ms,
            ) {
                Ok(result) => {
                    // An embedded part observed only at PartOpened is still
                    // provisional (it may turn out metadata-only and be
                    // retracted). Defer its FileOpening event until PartClosed
                    // confirms media, so an empty part leaves neither a file
                    // row nor a dangling FileOpening event.
                    let provisional_embedded_open =
                        ctx.engine == RecorderEngine::BililiveFlv && !close;
                    if emit_events && result.created && !provisional_embedded_open {
                        self.ffmpeg_emit_part_event(
                            ctx,
                            "recording.output.opened",
                            &observation.path,
                            None,
                            None,
                        );
                    }
                    if emit_events && result.closed_now {
                        if ctx.engine == RecorderEngine::BililiveFlv && !result.created {
                            // The row was created at PartOpened; announce its
                            // opening together with the close confirmation.
                            self.ffmpeg_emit_part_event(
                                ctx,
                                "recording.output.opened",
                                &observation.path,
                                None,
                                None,
                            );
                        }
                        // Prefer the splitter's media duration; wall-clock
                        // open/close is only the fallback where no media
                        // timeline exists.
                        let duration = observation.duration_ms.map(|ms| ms as f64 / 1000.0);
                        let duration = duration.or_else(|| {
                            result.closed_at.map(|closed| {
                                (closed - observation.opened_at).num_milliseconds().max(0) as f64
                                    / 1000.0
                            })
                        });
                        self.ffmpeg_emit_part_event(
                            ctx,
                            "recording.output.closed",
                            &observation.path,
                            duration,
                            Some(observation.size),
                        );
                    }
                    // Session-bound danmaku binding: open after the video row
                    // is durable, close after the video FileClosed event. XML
                    // seal/failure is signalled separately through the internal
                    // Danmaku event.
                    // `created=true` makes the open idempotent: an existing row
                    // keeps its binding, a missing binding (for example after a
                    // failed store write) is created. `closing` then seals it.
                    crate::danmaku_binding::sync_video_segment(
                        &self.inner,
                        &result.media_id,
                        !result.media_id.is_empty(),
                        close,
                        observation.size > 0,
                        observation.opened_at.timestamp_millis(),
                        observation.anchor_quality,
                    );
                }
                Err(err) => self.inner.note_error(format!(
                    "登记录制分段 {} 失败：{err}",
                    observation.path.display()
                )),
            }
            if observation.size > 0 {
                summary.valid_count += 1;
                summary.total_bytes += observation.size;
            }
        }
        summary
    }

    /// Reconcile all currently running segmented runtimes. Called from the
    /// supervisor tick so embedded PartClosed events and newly visible FFmpeg/
    /// mesio segment files become media rows/events while recording continues.
    fn reconcile_active_parts(&self, emit_events: bool) {
        let contexts: Vec<PartContext> = {
            let active = lock(&self.inner.ffmpeg_active);
            active
                .values()
                .filter(|proc| proc.uses_part_files() && !proc.stop_incomplete)
                .map(FfmpegActive::part_context)
                .collect()
        };
        for ctx in contexts {
            self.reconcile_recording_parts(&ctx, false, emit_events);
        }
    }

    /// Final part registration for a finished/stopped runtime: discover every
    /// valid part, close its row, and emit any still-missing per-part events.
    fn finalize_recording_parts(&self, proc: &FfmpegActive, emit_events: bool) -> PartSummary {
        if proc.stop_incomplete {
            return PartSummary::default();
        }
        // Wait for the splitter pipeline to apply every update (its final
        // non-FLV part may still be remuxing). The wait is bounded and never
        // happens under the active-map or store locks: callers removed the
        // runtime from `ffmpeg_active` first.
        if let Some(split) = &proc.split {
            if !split.wait_finished(Duration::from_secs(30)) {
                self.inner.note_error(format!(
                    "直播间 {} 的大小分段收尾超时，未完成最终登记",
                    proc.room_id
                ));
                return PartSummary::default();
            }
        }
        if proc.uses_part_files() {
            let ctx = proc.part_context();
            let _finish = lock(&self.inner.finish_lock);
            self.reconcile_recording_parts_locked(&ctx, true, emit_events)
        } else {
            let bytes = fs::metadata(&proc.output).map(|meta| meta.len()).unwrap_or(0);
            PartSummary {
                valid_count: usize::from(bytes > 0),
                total_bytes: bytes,
            }
        }
    }

    /// Apply one size-splitter update on the pump thread. This is the only
    /// place the split runtime touches the store: the pipe reader never does.
    /// Row transitions and event ids are idempotent with the tick/finalize
    /// reconciliation path (owner/path plus deterministic event ids), so a
    /// tick that races the pump cannot double-emit or double-close.
    fn apply_split_update(
        &self,
        ctx: &PartContext,
        update: crate::split_recording::SplitUpdate,
    ) {
        use crate::split_recording::SplitUpdate;
        let emit_events = !self.inner.shutting_down.load(Ordering::SeqCst);
        match update {
            SplitUpdate::Opened {
                index,
                final_path,
                opened_at_unix_ms,
            } => {
                let opened_at =
                    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(opened_at_unix_ms)
                        .unwrap_or_else(now);
                self.split_open_part(ctx, index, &final_path, opened_at, emit_events);
            }
            SplitUpdate::Closed {
                index,
                final_path,
                size_bytes,
                duration_ms,
                ..
            } => {
                let opened_at = self.split_part_opened_at(ctx, index);
                self.split_close_part(
                    ctx,
                    index,
                    &final_path,
                    opened_at,
                    size_bytes,
                    duration_ms,
                    emit_events,
                );
            }
            SplitUpdate::Failed {
                index,
                final_path,
                reason,
            } => {
                self.split_fail_part(ctx, index, &final_path, &reason);
            }
            SplitUpdate::Fatal { error } => {
                self.recording_add_attempt_warning(
                    &ctx.attempt_id,
                    &format!("按大小分段失败：{error}"),
                );
                self.inner.note_error(format!(
                    "直播间 {} 的大小分段失败：{error}",
                    ctx.room_id
                ));
            }
        }
    }

    fn split_part_opened_at(
        &self,
        ctx: &PartContext,
        index: u32,
    ) -> chrono::DateTime<chrono::Utc> {
        ctx.split
            .as_ref()
            .and_then(|split| split.snapshot().part(index).map(|part| part.opened_at))
            .unwrap_or_else(now)
    }

    fn split_open_part(
        &self,
        ctx: &PartContext,
        index: u32,
        path: &Path,
        opened_at: chrono::DateTime<chrono::Utc>,
        emit_events: bool,
    ) {
        // The pump thread must not race finish/reconcile for this room.
        let _finish = lock(&self.inner.finish_lock);
        match self.recording_reconcile_part(ctx, path, Some(index), opened_at, false, 0, None) {
            Ok(result) => {
                if emit_events && result.created {
                    self.ffmpeg_emit_part_event(
                        ctx,
                        "recording.output.opened",
                        path,
                        None,
                        None,
                    );
                }
                // Bind the same-base XML as soon as the video row exists. The
                // splitter opened the file itself and observed its first media
                // tag, so the anchor is a callback-grade wall time.
                crate::danmaku_binding::sync_video_segment(
                    &self.inner,
                    &result.media_id,
                    !result.media_id.is_empty(),
                    false,
                    false,
                    opened_at.timestamp_millis(),
                    recording::DanmakuAnchorQuality::Callback,
                );
            }
            Err(err) => self.inner.note_error(format!(
                "登记按大小分段 {} 失败：{err}",
                path.display()
            )),
        }
    }

    fn split_close_part(
        &self,
        ctx: &PartContext,
        index: u32,
        path: &Path,
        opened_at: chrono::DateTime<chrono::Utc>,
        size_bytes: u64,
        duration_ms: u64,
        emit_events: bool,
    ) {
        let _finish = lock(&self.inner.finish_lock);
        match self.recording_reconcile_part(
            ctx,
            path,
            Some(index),
            opened_at,
            true,
            size_bytes,
            Some(duration_ms),
        ) {
            Ok(result) => {
                // A row created only now (the open update was not applied, for
                // example because its event was emitted while shutting down)
                // still gets its opening event when events are enabled.
                if emit_events && result.created {
                    self.ffmpeg_emit_part_event(
                        ctx,
                        "recording.output.opened",
                        path,
                        None,
                        None,
                    );
                }
                if emit_events && result.closed_now {
                    // Splitter media duration, not wall-clock open/close: a
                    // 600 s part that took 60 s to remux is 600 s, and a first
                    // part with pre-roll is longer than its keyframe-to-close
                    // wall time.
                    let duration = Some(duration_ms as f64 / 1000.0);
                    self.ffmpeg_emit_part_event(
                        ctx,
                        "recording.output.closed",
                        path,
                        duration,
                        Some(size_bytes),
                    );
                }
                // Close the XML binding only after the final video outcome:
                // accepted (media present) seals the XML, rejected (no media)
                // discards rows and removes the temp file.
                crate::danmaku_binding::sync_video_segment(
                    &self.inner,
                    &result.media_id,
                    !result.media_id.is_empty(),
                    true,
                    size_bytes > 0,
                    opened_at.timestamp_millis(),
                    recording::DanmakuAnchorQuality::Callback,
                );
            }
            Err(err) => self.inner.note_error(format!(
                "登记按大小分段 {} 失败：{err}",
                path.display()
            )),
        }
    }

    /// A non-FLV part failed to remux: its video row becomes Failed (no
    /// FileClosed event, no XML), an attempt warning records the skip, and the
    /// recording continues with the next part.
    #[allow(unused_assignments)]
    fn split_fail_part(&self, ctx: &PartContext, index: u32, path: &Path, reason: &str) {
        if ctx.attempt_id.is_empty() {
            return;
        }
        let _finish = lock(&self.inner.finish_lock);
        let message = format!("分段转封装失败：{reason}");
        let stamp = now();
        let opened_at = self.split_part_opened_at(ctx, index);
        let mut failed_id = String::new();
        {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else {
                return;
            };
            let mut next = store.clone();
            let owner = recording::MediaFileOwner::attempt(ctx.attempt_id.clone());
            let existing = next.media_files.iter().position(|media| {
                media.owner == owner
                    && media.kind == recording::MediaFileKind::Video
                    && embedded_engine::part_path_key(Path::new(&media.path))
                        == embedded_engine::part_path_key(path)
            });
            let mut changed = false;
            let media_id;
            if let Some(position) = existing {
                media_id = next.media_files[position].id.clone();
                let media = &mut next.media_files[position];
                if !media.state.is_terminal() {
                    if media.state == recording::MediaFileState::Opening {
                        let _ = media.mark_writing();
                    }
                    let _ = media.begin_finalizing();
                    if media.state == recording::MediaFileState::Finalizing {
                        if media.fail(stamp, message.clone()).is_ok() {
                            changed = true;
                        }
                    }
                }
            } else {
                let session_terminal = next
                    .sessions
                    .iter()
                    .find(|session| session.id == ctx.session_id)
                    .is_some_and(|session| session.state.is_terminal())
                    || next
                        .attempts
                        .iter()
                        .find(|attempt| attempt.id == ctx.attempt_id)
                        .is_some_and(|attempt| attempt.state.is_terminal());
                if session_terminal {
                    return;
                }
                let id = uuid::Uuid::new_v4().to_string();
                let relative = path
                    .strip_prefix(&ctx.records_root)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let mut media = recording::MediaFile::new(
                    id.clone(),
                    ctx.session_id.clone(),
                    owner.clone(),
                    recording::MediaFileKind::Video,
                    path.to_string_lossy().into_owned(),
                    relative,
                    opened_at,
                );
                media.segment_index = Some(index);
                let mark = (|| -> Result<(), recording::TransitionError> {
                    media.mark_writing()?;
                    media.begin_finalizing()?;
                    media.fail(stamp, message.clone())?;
                    Ok(())
                })();
                if mark.is_err() {
                    self.inner.note_error(format!(
                        "标记转封装失败的分段状态失败：{}",
                        path.display()
                    ));
                    return;
                }
                next.media_files.push(media);
                media_id = id;
                changed = true;
            }
            if !media_id.is_empty() {
                if let Some(attempt) =
                    next.attempts.iter_mut().find(|attempt| attempt.id == ctx.attempt_id)
                {
                    if !attempt.media_files.contains(&media_id) {
                        attempt.media_files.push(media_id.clone());
                        changed = true;
                    }
                }
                if let Some(session) =
                    next.sessions.iter_mut().find(|session| session.id == ctx.session_id)
                {
                    if !session.media_files.contains(&media_id) {
                        session.media_files.push(media_id.clone());
                        changed = true;
                    }
                    if changed {
                        session.updated_at = stamp;
                    }
                }
            }
            if changed {
                if let Err(err) = next.save(&self.inner.data_dir) {
                    self.inner
                        .note_error(format!("保存转封装失败的分段状态失败：{err}"));
                    return;
                }
                *store = next;
            }
            failed_id = media_id;
        }
        if !failed_id.is_empty() {
            // NoMedia probe: discards rows buffered for the target and removes
            // the temporary XML. The Failed video row stays in history without
            // a FileClosed event.
            crate::danmaku_binding::close_binding_for_video(&self.inner, &failed_id, false);
        }
        self.recording_add_attempt_warning(
            &ctx.attempt_id,
            &format!("分段 {index} 转封装失败，已跳过该分段：{reason}"),
        );
        self.inner.note_error(format!(
            "直播间 {} 的分段 {} 转封装失败：{reason}",
            ctx.room_id,
            path.display()
        ));
    }

    /// Persist a non-fatal warning on an attempt (for example size
    /// segmentation part failures). Idempotent.
    fn recording_add_attempt_warning(&self, attempt_id: &str, warning: &str) {
        if attempt_id.is_empty() {
            return;
        }
        let mut guard = lock(&self.inner.recording_store);
        let Some(store) = guard.as_mut() else { return };
        let mut next = store.clone();
        let Some(attempt) = next.attempts.iter_mut().find(|attempt| attempt.id == attempt_id) else {
            return;
        };
        if attempt.warnings.iter().any(|existing| existing == warning) {
            return;
        }
        attempt.warnings.push(warning.to_string());
        if let Err(err) = next.save(&self.inner.data_dir) {
            self.inner
                .note_error(format!("保存录制尝试警告失败：{err}"));
            return;
        }
        *store = next;
        drop(guard);
        self.inner.bump();
    }

    /// Decide whether a finished preferred engine process gets the single
    /// FFmpeg fallback. For an already-started chain only the trigger=Manual
    /// bypass, the stop barrier, the live check and the one-shot allowance
    /// matter. Auto-record, monitor window and title keywords are NOT
    /// re-checked here: turning auto-record off must not interrupt the fallback
    /// of the recording that is already running.
    /// The concurrency slot is reserved before the blocking live confirmation.
    fn runtime_fallback_reason_for(
        &self,
        proc: &FfmpegActive,
        output_bytes: u64,
        exit_success: bool,
    ) -> Option<(engine_routing::FallbackReason, StartGuard)> {
        if proc.engine != proc.requested_engine
            || proc.fallback_reason.is_some()
            || proc.requested_engine == RecorderEngine::Ffmpeg
        {
            return None;
        }
        if self.inner.shutting_down.load(Ordering::SeqCst)
            || lock(&self.inner.ffmpeg_manual_stop).contains_key(&proc.room_id)
        {
            return None;
        }
        // Reserve the room's slot before the blocking live confirmation and
        // subsequent play-info fetch. Stop/remove/shutdown can now see this
        // fallback preparation and cancel it; the reservation also counts
        // toward concurrency.
        let guard = self
            .begin_start_protected(
                proc.room_id,
                proc.trigger == recording::AttemptTrigger::Manual,
                true,
            )
            .ok()?;
        #[cfg(test)]
        {
            // Drop the lock guard before blocking in the test seam; otherwise
            // the test could not clear the gate while the reaper is paused.
            let gate = { lock(&self.inner.test_start_gate).clone() };
            if let Some(gate) = gate {
                gate.block();
            }
        }
        if guard.is_cancelled() {
            return None;
        }
        let live = self.confirm_room_live_for_fallback(proc.room_id);
        let reason = engine_routing::runtime_reason(
            proc.requested_engine,
            proc.engine,
            output_bytes,
            exit_success,
            live,
            false,
            self.inner.shutting_down.load(Ordering::SeqCst),
            self.session_has_fallback(&proc.session_id),
        )?;
        if guard.is_cancelled() {
            return None;
        }
        // Atomically consume the per-session allowance; concurrent reaps or a
        // second finalizer must not launch two fallback processes.
        if !lock(&self.inner.fallback_session).consume(proc.session_id.clone()) {
            return None;
        }
        Some((reason, guard))
    }

    fn ffmpeg_reap_finished(&self) -> usize {
        // Finished Size pipelines are no longer in use and need no cleanup
        // guard. Pruning here keeps the registry bounded in long-lived
        // processes between supervisor starts.
        lock(&self.inner.split_pipelines).retain(|_, pipeline| !pipeline.snapshot.is_finished());
        // (room id, active recording, normal completion, runtime error detail)
        let mut finished: Vec<(u32, FfmpegActive, bool, Option<String>)> = Vec::new();
        let mut failed: Vec<(u32, RecorderEngine, Option<String>)> = Vec::new();
        {
            let mut active = lock(&self.inner.ffmpeg_active);
            let ids: Vec<u32> = active.keys().copied().collect();
            for id in ids {
                let Some(item) = active.get_mut(&id) else { continue };
                let engine = item.engine;
                enum Exit {
                    Done(bool, Option<String>),
                    Running,
                    Error(String),
                }
                // A Size runtime is finished only after the child exited AND
                // the splitter pipeline applied its last update (the final
                // non-FLV part may still be remuxing after the child exits).
                let split_pending = item
                    .split
                    .as_ref()
                    .is_some_and(|split| !split.is_finished());
                let exit = match &mut item.runtime {
                    ActiveRuntime::Process(child) => match child.try_wait() {
                        Ok(Some(_)) if split_pending => Exit::Running,
                        Ok(Some(status)) => Exit::Done(status.success(), None),
                        Ok(None) => Exit::Running,
                        Err(err) => Exit::Error(format!("等待录制进程失败：{err}")),
                    },
                    ActiveRuntime::Embedded(recorder) if recorder.is_finished() => {
                        let error = recorder.error();
                        let success = embedded_engine::session_succeeded(
                            error.as_deref(),
                            recorder.end_reason().as_deref(),
                        );
                        Exit::Done(success, error)
                    }
                    ActiveRuntime::Embedded(_) => Exit::Running,
                    ActiveRuntime::Reaped => Exit::Done(false, Some("录制运行时已被回收".into())),
                };
                match exit {
                    Exit::Done(success, error) => {
                        if let Some(proc) = active.remove(&id) {
                            finished.push((id, proc, success, error));
                        }
                    }
                    Exit::Running => {}
                    Exit::Error(err) => failed.push((id, engine, Some(err))),
                }
            }
        }
        let count = finished.len();
        let mut retry_ids: Vec<(u32, FfmpegActive)> = Vec::new();
        // (room id, content snapshot frozen at that session's start)
        let mut closed_ids: Vec<(u32, recording::AttemptConfigSnapshot)> = Vec::new();
        for (id, mut proc, mut success, mut runtime_error) in finished {
            // Fold a splitter failure (malformed FLV pipe, disk error, pump
            // panic) into the runtime result before the attempt is finalized.
            if let Some(split) = &proc.split {
                if let Some(error) = split.fatal_error() {
                    success = false;
                    match runtime_error.as_mut() {
                        Some(existing) if !existing.trim().is_empty() => {
                            existing.push_str("；");
                            existing.push_str(&error);
                        }
                        _ => runtime_error = Some(error),
                    }
                }
            }
            // A finished native worker still owns its thread and release path;
            // join it before finalizing files or emitting closed events.
            if let Some(join_error) = join_embedded_runtime(&mut proc, Duration::from_secs(2)) {
                success = false;
                if proc.stop_incomplete {
                    runtime_error.get_or_insert(join_error.clone());
                    // The files may still be written by the detached worker;
                    // end the attempt/session without renaming or fallback.
                    self.recording_finish_ffmpeg_attempt(&proc, false, true);
                    lock(&self.inner.recorder).cached.error = Some(format!(
                        "内嵌录播姬未能及时结束：直播间 {id}：{join_error}"
                    ));
                    continue;
                }
                runtime_error.get_or_insert(join_error);
            }
            let part_layout = proc.uses_part_files();
            let part_summary = self.finalize_recording_parts(
                &proc,
                !self.inner.shutting_down.load(Ordering::SeqCst),
            );
            let duration = (now() - proc.started_at).num_milliseconds().max(0) as f64 / 1000.0;
            let bytes = part_summary.total_bytes;
            let size = (bytes > 0).then_some(bytes);
            if let Some((reason, mut guard)) =
                self.runtime_fallback_reason_for(&proc, bytes, success)
            {
                // Stop/remove/shutdown may have won the race during the live
                // confirm or after the allowance was marked; in that case the
                // preferred attempt ends normally and no fallback starts.
                if guard.is_cancelled() {
                    self.recording_finish_ffmpeg_attempt(&proc, false, true);
                    if !part_layout && bytes > 0 {
                        self.ffmpeg_emit_event(
                            id,
                            "recording.output.closed",
                            &proc.session_id,
                            &proc.records_root,
                            Some(&proc.output),
                            Some(duration),
                            size,
                        );
                    }
                    continue;
                }
                // Keep the preferred attempt in history and the LiveSession open
                // for the fallback attempt. A valid output file is still
                // announced once via its normal closed event.
                let finalized = self.recording_finish_ffmpeg_attempt(&proc, false, false);
                if !part_layout && bytes > 0 {
                    self.ffmpeg_emit_event(
                        id,
                        "recording.output.closed",
                        &proc.session_id,
                        &proc.records_root,
                        Some(&proc.output),
                        Some(duration),
                        size,
                    );
                }
                if !finalized {
                    // The attempt could not be finalized yet (for example a
                    // terminal XML record is still waiting for a store write).
                    // Do not start the fallback against a non-terminal attempt
                    // or leave the session open: the queued finish retry will
                    // end it once the store accepts the write.
                    self.mark_pending_finish_end_session(&proc.attempt_id);
                    continue;
                }
                let settings = lock(&self.inner.settings).clone();
                // A fallback continues the same recording session, so it keeps
                // the parent's frozen content snapshot verbatim. Content
                // settings changed after the session started only apply to the
                // next new session.
                let config = proc.config.clone();
                if let Err(err) = self.start_fallback_attempt(
                    id,
                    Some(&proc.session_id),
                    proc.requested_engine,
                    &reason.text(),
                    &settings,
                    &config,
                    proc.http_fallback,
                    &mut guard,
                    None,
                ) {
                    if err != "录制启动已取消" {
                        lock(&self.inner.recorder).cached.error = Some(format!(
                            "{} 回退到 FFmpeg 失败：直播间 {id}：{err}（原因：{}）",
                            managed_engine_label(proc.engine),
                            reason.text()
                        ));
                    }
                }
                continue;
            }
            if !self.recording_finish_ffmpeg_attempt(&proc, false, true) {
                // Queued for retry (pending terminal records). Skip the
                // retry-immediately/error bookkeeping; the retry completes the
                // attempt and ends the session once the store accepts it.
                continue;
            }
            let engine_label = managed_engine_label(proc.engine);
            let log_prefix = managed_engine_log_prefix(proc.engine);
            let quick_failure = bytes == 0;
            if quick_failure && !proc.http_fallback && proc.engine == RecorderEngine::Ffmpeg {
                let log = fs::read_to_string(self.inner.data_dir.join("logs").join(format!("{log_prefix}-{id}.log"))).unwrap_or_default();
                let tail: String = log.chars().rev().take(4000).collect::<String>().chars().rev().collect();
                if tail.contains("Unable to acquire security credentials") || tail.contains("tls") || tail.contains("SSL") {
                    retry_ids.push((id, proc));
                    continue;
                }
            }
            if !success {
                failed.push((id, proc.engine, runtime_error.clone()));
            }
            if bytes == 0 {
                let detail = runtime_error
                    .as_deref()
                    .filter(|detail| !detail.trim().is_empty())
                    .map(|detail| format!("：{detail}"))
                    .unwrap_or_default();
                let log_hint = if proc.engine == RecorderEngine::BililiveFlv {
                    String::new()
                } else {
                    format!("（详见 logs/{log_prefix}-{id}.log）")
                };
                lock(&self.inner.recorder).cached.error = Some(format!(
                    "{engine_label} 未能录制出有效文件：直播间 {id}{log_hint}{detail}"
                ));
                continue;
            }
            closed_ids.push((id, proc.config.clone()));
            if !part_layout
                && bytes > 0
                && !self.inner.shutting_down.load(Ordering::SeqCst)
            {
                self.ffmpeg_emit_event(id, "recording.output.closed", &proc.session_id, &proc.records_root, Some(&proc.output), Some(duration), size);
            }
        }
        for (id, proc) in retry_ids {
            // HTTPS -> HTTP retry keeps the actual engine (FFmpeg) and the
            // original requested-engine/fallback evidence. It creates a new
            // recording session (session_id None) and therefore resolves a
            // fresh content snapshot from current settings.
            let settings = lock(&self.inner.settings).clone();
            let effective = match self.room_effective_config(&settings, id) {
                Ok(config) => config,
                Err(err) => {
                    lock(&self.inner.recorder).cached.error = Some(format!("HTTPS 直播流失败，HTTP 回退也未成功：直播间 {id}：{err}"));
                    continue;
                }
            };
            let snapshot = recording::AttemptConfigSnapshot::from_effective(&effective);
            let route = AttemptRoute {
                engine: RecorderEngine::Ffmpeg,
                requested_engine: proc.requested_engine,
                fallback_reason: proc.fallback_reason.clone(),
                session_id: None,
                trigger: recording::AttemptTrigger::Fallback,
                prefetched_choice: None,
            };
            // This retry creates a NEW LiveSession, so it is an automatic start:
            // it must pass the same auto-record/live/barrier gates as the
            // normal auto-start. Turning auto-record off while the TLS-failed
            // attempt was running must not start a fresh recording.
            let mut guard = {
                let _monitor = lock(&self.inner.monitor_transition_lock);
                if !self.https_retry_auto_gate_allows(id) {
                    continue;
                }
                match self.begin_start(id, false) {
                    Ok(guard) => guard,
                    Err(_) => {
                        lock(&self.inner.recorder).cached.error = Some(format!(
                            "HTTPS 直播流失败，HTTP 回退也未成功：直播间 {id}：录制正在启动或已达并发上限"
                        ));
                        continue;
                    }
                }
            };
            if let Err(err) =
                self.start_engine_attempt(id, &settings, &snapshot, &route, true, &mut guard)
            {
                lock(&self.inner.recorder).cached.error = Some(format!(
                    "HTTPS 直播流失败，HTTP 回退也未成功：直播间 {id}：{}",
                    err.message()
                ));
            }
        }
        if !closed_ids.is_empty() {
            let cache = lock(&self.inner.room_cache).clone();
            for (id, attempt_config) in closed_ids {
                // The retry decision comes from the ended attempt's frozen
                // snapshot. "Retry immediately" itself is a new auto chain, so
                // it additionally requires auto-record to still be enabled
                // (and a still-live, un-stopped room).
                if !attempt_config.record_retry_immediately { continue; }
                let approved_generation = self.monitor_generation(id);
                if !self.room_auto_record(id) { continue; }
                let info = cache.get(&id);
                if !info.is_some_and(|i| i.live_status == 1) { continue; }
                if lock(&self.inner.ffmpeg_manual_stop).contains_key(&id) {
                    continue;
                }
                // "立即重试" still needs a small backoff if FFmpeg keeps
                // exiting right away (offline lag / unsupported stream),
                // otherwise the supervisor would busy-loop.
                {
                    let mut retries = lock(&self.inner.ffmpeg_retry_at);
                    if retries.get(&id).is_some_and(|last| (now() - *last).num_seconds() < 15) { continue; }
                    retries.insert(id, now());
                }
                if let Err(err) = self.ffmpeg_start_recording_checked(
                    id,
                    recording::AttemptTrigger::Retry,
                    Some(approved_generation),
                ) {
                    lock(&self.inner.recorder).cached.error = Some(format!("录制结束后立即重试失败：直播间 {id}：{err}"));
                }
            }
        }
        if !failed.is_empty() {
            let labels = failed
                .iter()
                .map(|(id, engine, detail)| match detail {
                    Some(detail) if !detail.trim().is_empty() => {
                        format!("{id}（{}：{detail}）", managed_engine_label(*engine))
                    }
                    _ => format!("{id}（{}）", managed_engine_label(*engine)),
                })
                .collect::<Vec<_>>()
                .join(", ");
            lock(&self.inner.recorder).cached.error = Some(format!("录制引擎退出异常：直播间 {labels}"));
        }
        count
    }

    fn ffmpeg_tick(&self) -> Result<(), String> {
        let _tick = lock(&self.inner.ffmpeg_tick_lock);
        if self.inner.recorder_stopping.load(Ordering::SeqCst) > 0 {
            // A stop is draining active runtimes. Do not reap/auto-start into
            // that window; the stop path finalizes its own runtimes.
            return Ok(());
        }
        // Retry any attempt whose finish could not complete earlier (pending
        // terminal XML records after a store write failure).
        self.retry_pending_finishes();
        // Monitor generation snapshot for this tick's auto-start decisions.
        // Any user auto-record switch after this point invalidates them.
        let mut monitor_generations: HashMap<u32, u64> = lock(&self.inner.ffmpeg_rooms)
            .iter()
            .map(|room| (room.room_id, self.monitor_generation(room.room_id)))
            .collect();
        let settings = lock(&self.inner.settings).clone();
        self.ffmpeg_reap_finished();
        {
            let mut active = lock(&self.inner.ffmpeg_active);
            let mut ready: Vec<(u32, String, std::path::PathBuf, String, std::path::PathBuf, bool)> = Vec::new();
            for (id, proc) in active.iter_mut() {
                let started_now = match &proc.runtime {
                    ActiveRuntime::Embedded(_) => {
                        proc.native_report
                            .as_ref()
                            .is_some_and(|report| report.started())
                            || active_output_size(proc).unwrap_or(0) > 0
                    }
                    _ => active_output_size(proc).unwrap_or(0) > 0,
                };
                if !proc.started_emitted && started_now {
                    proc.started_emitted = true;
                    ready.push((
                        *id,
                        proc.session_id.clone(),
                        proc.output.clone(),
                        proc.media_id.clone(),
                        proc.records_root.clone(),
                        // save_cover is a content option frozen per recording
                        // session; it must not follow a mid-session setting change.
                        proc.config.save_cover,
                    ));
                }
            }
            drop(active);
            for (id, session_id, output, media_id, records_root, save_cover) in ready {
                if !media_id.is_empty() {
                    self.recording_mark_ffmpeg_writing(&media_id);
                }
                self.ffmpeg_emit_event(id, "recording.started", &session_id, &records_root, None, None, None);
                if save_cover {
                    if let Some(cover_url) = lock(&self.inner.room_cache).get(&id).map(|info| info.cover.clone()).filter(|u| !u.trim().is_empty()) {
                        let cover_path = output.with_extension("cover.jpg");
                        self.spawn_cover_download(cover_url, cover_path);
                    }
                }
            }
        }
        // Surface per-part rows/events while segmented sessions are still
        // running (embedded PartClosed, FFmpeg/mesio segment files appearing
        // or being superseded). This is idempotent with reap/finalize.
        self.reconcile_active_parts(!self.inner.shutting_down.load(Ordering::SeqCst));
        if !lock(&self.inner.recorder).cached.running {
            return Ok(());
        }
        let managed = lock(&self.inner.ffmpeg_rooms).clone();
        let previous = lock(&self.inner.room_cache).clone();
        #[cfg(test)]
        if let Some(gate) = lock(&self.inner.test_tick_gate).clone() {
            gate.block();
        }
        let mut fetch_errors = Vec::new();
        let timing = resolve_recorder_timing(&settings);
        let poll_started = Instant::now();
        let previous_polls = lock(&self.inner.room_last_poll).clone();
        let mut polled_now = Vec::new();
        // Each successful poll carries the monitor generation it was started
        // under. A switch mutation during the poll bumps the generation, so
        // this observation is stale and must not be written under the new
        // generation.
        let mut polled_ok: Vec<(u32, u64, LiveRoomInfo)> = Vec::new();
        // Successful polls accepted under the current generation, keyed by
        // their canonical room id. Used below for cover persistence and for
        // clearing a no-longer-applicable current-live skip marker.
        let mut successful_polls: HashMap<u32, LiveRoomInfo> = HashMap::new();
        // Every row in the room pool is always polled and notified; only the
        // auto-record switch decides whether a live room starts recording.
        for room in &managed {
            let interval = recording::EffectiveConfig::resolve(
                &settings,
                &self.inner.recording_room_overrides(room.room_id),
            )
            .map(|config| config.monitor_interval_secs.value)
            .unwrap_or(timing.interval_secs);
            if previous_polls.get(&room.room_id).is_some_and(|last| {
                poll_started.duration_since(*last) < Duration::from_secs(interval)
            }) {
                continue;
            }
            polled_now.push(room.room_id);
            let generation = self.monitor_generation(room.room_id);
            match self.fetch_room_info_for_poll(room.room_id) {
                Ok(info) => polled_ok.push((room.room_id, generation, info)),
                Err(err) => fetch_errors.push(format!("直播间 {}：{err}", room.room_id)),
            }
        }
        {
            let mut last = lock(&self.inner.room_last_poll);
            last.retain(|room_id, _| {
                managed.iter().any(|room| room.room_id == *room_id)
            });
            for room_id in polled_now {
                last.insert(room_id, poll_started);
            }
        }
        // Update ONLY the rooms actually polled, under the monitor transition
        // lock and only when their monitor generation is still the one the poll
        // started under. A poll of a legacy short-id room whose room info names
        // a different canonical room id re-keys the room (mirror, store rows,
        // caches) before the observation is stored under the canonical id. An
        // active runtime defers the re-key and keeps the observation under the
        // stored id. Never write a pre-poll snapshot back: a concurrent switch
        // clears the cache and bumps the generation, and a stale whole-cache
        // write would restore the pre-switch `live_status == 1` entry under
        // the new generation.
        {
            let _monitor = lock(&self.inner.monitor_transition_lock);
            for (room_id, generation, info) in polled_ok {
                if self.monitor_generation(room_id) != generation {
                    continue;
                }
                let canonical = if info.room_id != 0 && info.room_id != room_id {
                    match self.rekey_room_locked(room_id, info.room_id) {
                        Ok(true) => {
                            monitor_generations.insert(
                                info.room_id,
                                self.monitor_generation(info.room_id),
                            );
                            lock(&self.inner.room_last_poll).insert(info.room_id, poll_started);
                            info.room_id
                        }
                        Ok(false) => room_id,
                        Err(err) => {
                            self.inner.note_error(format!(
                                "直播间 {room_id} 迁移到正式房间号 {} 失败：{err}",
                                info.room_id
                            ));
                            room_id
                        }
                    }
                } else {
                    room_id
                };
                successful_polls.insert(canonical, info.clone());
                lock(&self.inner.room_cache).insert(canonical, info);
                // A successful poll under the current generation satisfies the
                // fresh-poll gate armed by turning auto-record on. A poll whose
                // generation went stale above returns before reaching here.
                lock(&self.inner.auto_start_pending_poll).remove(&canonical);
            }
        }
        // Re-read the pool: a poll may have re-keyed a legacy short-id room to
        // its canonical id above. Every later loop/retention uses the pool as
        // it is now, so the old id is never auto-started or retained.
        let managed = lock(&self.inner.ffmpeg_rooms).clone();
        let cache = lock(&self.inner.room_cache).clone();
        let mut metadata_changed = false;
        {
            let mut rooms = lock(&self.inner.ffmpeg_rooms);
            for room in rooms.iter_mut() {
                if let Some(info) = cache.get(&room.room_id) {
                    if !info.uname.trim().is_empty() && room.name != info.uname { room.name = info.uname.clone(); metadata_changed = true; }
                    if !info.title.trim().is_empty() && room.title != info.title { room.title = info.title.clone(); metadata_changed = true; }
                }
            }
            if metadata_changed { let _ = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms); }
        }
        if metadata_changed {
            self.recording_adopt_engine_rooms();
        }
        // Persist the latest non-empty cover into the recording-store Room so
        // the card can keep showing it even when a later poll has no cover.
        for (room_id, info) in &successful_polls {
            if !info.cover.trim().is_empty() {
                self.recording_update_room_metadata(*room_id, None, None, Some(info.cover.as_str()));
            }
        }
        let mut previous_live = previous;
        previous_live.retain(|room_id, _| {
            managed.iter().any(|room| room.room_id == *room_id)
        });
        let mut cache_live = cache.clone();
        cache_live.retain(|room_id, _| {
            managed.iter().any(|room| room.room_id == *room_id)
        });
        let transitions = live_start_transitions(&previous_live, &cache_live);
        if settings.notify_live_start && !transitions.is_empty() { self.notify_live_start(&transitions, &settings); }
        // A current-live skip marker only suppresses the live that was stopped.
        // A successful poll that shows a different live started, or two
        // consecutive successful non-live polls, clears the marker and the
        // in-memory stop barrier. A failed poll never reaches this loop, so it
        // cannot clear either. Guarded by the poll generation so a concurrent
        // auto-record switch (newer intent) wins.
        {
            let _monitor = lock(&self.inner.monitor_transition_lock);
            for room in &managed {
                let Some(info) = successful_polls.get(&room.room_id) else { continue; };
                let Some(generation) = monitor_generations.get(&room.room_id).copied() else { continue; };
                if self.monitor_generation(room.room_id) != generation { continue; }
                let Some(marker) = self.room_skip_live(room.room_id) else { continue; };
                let different_live = info.live_status == 1
                    && info.live_started_at.is_some()
                    && marker.live_started_at.is_some()
                    && info.live_started_at != marker.live_started_at;
                let confirmed_offline = info.live_status != 1
                    && previous_live.get(&room.room_id).is_some_and(|prev| prev.live_status != 1);
                if !different_live && !confirmed_offline { continue; }
                if let Err(err) = self.persist_room_skip_live(room.room_id, None) {
                    self.inner.note_error(format!(
                        "清除直播间 {} 的本场跳过状态失败：{err}",
                        room.room_id
                    ));
                    continue;
                }
                lock(&self.inner.ffmpeg_manual_stop).remove(&room.room_id);
            }
        }
        let max_concurrent = timing.max_concurrent.max(1) as usize;
        let mut active_count = {
            let active = {
                let active = lock(&self.inner.ffmpeg_active);
                active.len()
            };
            let reserved = {
                let reservations = lock(&self.inner.start_reservations);
                reservations.len()
            };
            active + reserved
        };
        let mut start_errors = Vec::new();
        for room in &managed {
            // A room with auto-record off is still polled and notified, but
            // never auto-starts. Explicit manual starts are unaffected.
            if !self.room_auto_record(room.room_id) {
                continue;
            }
            let info = cache.get(&room.room_id);
            if !info.is_some_and(|i| i.live_status == 1) {
                continue;
            }
            if self.auto_start_pending_poll(room.room_id) {
                continue;
            }
            if let Some(marker) = self.room_skip_live(room.room_id) {
                if self.skip_applies_to_cached_live(room.room_id, &marker, &cache) {
                    continue;
                }
            }
            if lock(&self.inner.ffmpeg_manual_stop).contains_key(&room.room_id) { continue; }
            if lock(&self.inner.ffmpeg_active).contains_key(&room.room_id)
                || self.start_in_flight(room.room_id)
            {
                continue;
            }
            if active_count >= max_concurrent { start_errors.push(format!("{}：已达到并发录制上限 {max_concurrent}", room.room_id)); continue; }
            let effective = match recording::EffectiveConfig::resolve(
                &settings,
                &self.inner.recording_room_overrides(room.room_id),
            ) {
                Ok(config) => config,
                Err(errors) => {
                    start_errors.push(format!(
                        "{}：录制配置无效：{}",
                        room.room_id,
                        errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("；")
                    ));
                    continue;
                }
            };
            if !ffmpeg_recorder::handling_time_allows(
                &effective.handle_time_start.value,
                &effective.handle_time_end.value,
                chrono::Local::now(),
            ) {
                continue;
            }
            if let Some(info) = cache.get(&room.room_id) {
                if ffmpeg_recorder::title_keyword_matches(&effective.title_keywords.value, &info.title) { continue; }
            }
            let approved_generation = monitor_generations.get(&room.room_id).copied();
            match self.ffmpeg_start_recording_checked(
                room.room_id,
                recording::AttemptTrigger::Auto,
                approved_generation,
            ) {
                Ok(()) => {
                    active_count += 1;
                    if effective.wait_ms.value > 0 {
                        thread::sleep(Duration::from_millis(effective.wait_ms.value.min(2000)));
                    }
                }
                Err(err) => start_errors.push(format!("{}：{err}", room.room_id)),
            }
        }
        self.ffmpeg_update_cached();
        {
            let mut rec = lock(&self.inner.recorder);
            if !start_errors.is_empty() || !fetch_errors.is_empty() {
                let mut parts = Vec::new();
                if !start_errors.is_empty() { parts.push(format!("启动录制失败：{}", start_errors.join("；"))); }
                if !fetch_errors.is_empty() { parts.push(format!("刷新直播间失败：{}", fetch_errors.join("；"))); }
                let mut msg = parts.join(" | ");
                if msg.chars().count() > 500 { msg = msg.chars().take(500).collect(); }
                rec.cached.error = Some(msg);
            } else if rec.cached.error.as_deref().is_some_and(|e| e.starts_with("启动录制失败") || e.starts_with("刷新直播间失败") || e.contains("录制引擎退出异常")) {
                rec.cached.error = None;
            }
        }
        self.inner.bump();
        Ok(())
    }

    fn ffmpeg_start_recording(&self, room_id: u32, trigger: recording::AttemptTrigger) -> Result<(), String> {
        self.ffmpeg_start_recording_mode(room_id, false, trigger)
    }

    /// As [`Self::ffmpeg_start_recording`], carrying the monitor generation
    /// the supervisor based its automatic-start decision on.
    fn ffmpeg_start_recording_checked(
        &self,
        room_id: u32,
        trigger: recording::AttemptTrigger,
        approved_monitor_generation: Option<u64>,
    ) -> Result<(), String> {
        self.start_room_attempt_checked(room_id, trigger, false, approved_monitor_generation)
    }

    /// Start a normal attempt: resolve the room's effective engine, try it, and
    /// apply the single FFmpeg fallback on eligible start failures.
    fn ffmpeg_start_recording_mode(
        &self,
        room_id: u32,
        http_fallback: bool,
        trigger: recording::AttemptTrigger,
    ) -> Result<(), String> {
        self.start_room_attempt(room_id, trigger, http_fallback)
    }

    /// Reserve the room's recording slot before any blocking start/fallback
    /// preparation. Stop/remove/shutdown can cancel this reservation and the
    /// final commit revalidates under the same lock.
    fn begin_start(&self, room_id: u32, manual: bool) -> Result<StartGuard, StartAcquireError> {
        self.begin_start_protected(room_id, manual, false)
    }

    /// As [`Self::begin_start`], with `fallback` marking a runtime fallback
    /// that continues an active chain (protected from mode-leave cancellation).
    fn begin_start_protected(
        &self,
        room_id: u32,
        manual: bool,
        fallback: bool,
    ) -> Result<StartGuard, StartAcquireError> {
        if self.inner.recorder_stopping.load(Ordering::SeqCst) > 0
            || self.inner.shutting_down.load(Ordering::SeqCst)
        {
            return Err(StartAcquireError::Busy);
        }
        let max_concurrent = {
            let settings = lock(&self.inner.settings).clone();
            resolve_recorder_timing(&settings).max_concurrent.max(1) as usize
        };
        let mut reservations = lock(&self.inner.start_reservations);
        let active = lock(&self.inner.ffmpeg_active);
        if active.contains_key(&room_id) || reservations.contains_key(&room_id) {
            return Err(StartAcquireError::Busy);
        }
        if active.len() + reservations.len() >= max_concurrent {
            return Err(StartAcquireError::Concurrency(max_concurrent));
        }
        let token = self.inner.next_start_token.fetch_add(1, Ordering::SeqCst);
        let generation = self.inner.engine_generation.load(Ordering::SeqCst);
        let monitor_generation = self.monitor_generation(room_id);
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        reservations.insert(
            room_id,
            StartReservation {
                token,
                cancelled: cancelled.clone(),
                manual,
                fallback,
            },
        );
        Ok(StartGuard {
            backend: self.clone(),
            room_id,
            token,
            generation,
            monitor_generation,
            cancelled,
            finished: false,
        })
    }

    /// Cancel an in-flight start/fallback preparation for `room_id`. Returns
    /// true when a reservation was present.
    fn cancel_start(&self, room_id: u32) -> bool {
        let reservations = lock(&self.inner.start_reservations);
        if let Some(reservation) = reservations.get(&room_id) {
            reservation.cancelled.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    fn cancel_all_starts(&self) {
        let reservations = lock(&self.inner.start_reservations);
        for reservation in reservations.values() {
            reservation.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// Cancel only in-flight starts that do not belong to an explicit manual
    /// chain. Used when Auto monitoring is left (`Manual`/`Off`): a manual start
    /// racing with the mode change keeps its user intent.
    fn cancel_non_manual_starts(&self, room_id: u32) {
        let reservations = lock(&self.inner.start_reservations);
        if let Some(reservation) = reservations.get(&room_id) {
            if !reservation.manual && !reservation.fallback {
                reservation.cancelled.store(true, Ordering::SeqCst);
            }
        }
    }

    fn start_in_flight(&self, room_id: u32) -> bool {
        lock(&self.inner.start_reservations).contains_key(&room_id)
    }

    /// Gate for an HTTPS→HTTP retry, which creates a NEW LiveSession and is
    /// therefore an automatic start: it requires auto-record to be on right
    /// now, the room to be currently live and no stop barrier. Callers take
    /// `monitor_transition_lock` around this gate and `begin_start`.
    fn https_retry_auto_gate_allows(&self, room_id: u32) -> bool {
        if !self.room_auto_record(room_id) {
            return false;
        }
        if self.auto_start_pending_poll(room_id) {
            return false;
        }
        let info = lock(&self.inner.room_cache).get(&room_id).cloned();
        if !info.as_ref().is_some_and(|info| info.live_status == 1) {
            return false;
        }
        if let Some(marker) = self.room_skip_live(room_id) {
            if Self::skip_applies_to_live(&marker, info.as_ref().and_then(|info| info.live_started_at)) {
                return false;
            }
        }
        if lock(&self.inner.ffmpeg_manual_stop).contains_key(&room_id) {
            return false;
        }
        true
    }

    fn start_concurrency_exceeded(&self, settings: &Settings) -> bool {
        let max = resolve_recorder_timing(settings).max_concurrent.max(1) as usize;
        let reserved = {
            let reservations = lock(&self.inner.start_reservations);
            reservations.len()
        };
        let active = {
            let active = lock(&self.inner.ffmpeg_active);
            active.len()
        };
        active + reserved > max
    }

    /// Atomically verify a finished preparation and promote its runtime to the
    /// active map. If intent changed while preparing (stop, remove, shutdown,
    /// generation change, duplicate/concurrency loss), the freshly created
    /// runtime is stopped, any finalizable parts are handled, and the domain
    /// attempt is closed instead of being left untracked.
    fn commit_start(&self, guard: &mut StartGuard, active: FfmpegActive) -> Result<(), String> {
        let room_id = active.room_id;
        // Serialize with auto-record switches: the automatic gate below and
        // the insertion into `ffmpeg_active` are atomic w.r.t. the switch.
        let _monitor = lock(&self.inner.monitor_transition_lock);
        let mut reservations = lock(&self.inner.start_reservations);
        let token_matches = reservations
            .get(&room_id)
            .is_some_and(|reservation| reservation.token == guard.token);
        let automatic = matches!(
            active.trigger,
            recording::AttemptTrigger::Auto | recording::AttemptTrigger::Retry
        );
        let cancelled = guard.cancelled.load(Ordering::SeqCst)
            || self.inner.shutting_down.load(Ordering::SeqCst)
            || self.inner.recorder_stopping.load(Ordering::SeqCst) > 0
            || self.inner.engine_generation.load(Ordering::SeqCst) != guard.generation
            || (automatic
                && (!self.room_auto_record(room_id)
                    || self.monitor_generation(room_id) != guard.monitor_generation))
            || lock(&self.inner.ffmpeg_manual_stop).contains_key(&room_id)
            || !lock(&self.inner.ffmpeg_rooms)
                .iter()
                .any(|room| room.room_id == room_id)
            || !token_matches;
        let mut active_map = lock(&self.inner.ffmpeg_active);
        let duplicate = active_map.contains_key(&room_id);
        if cancelled || duplicate {
            drop(active_map);
            drop(reservations);
            let mut active = active;
            let runtime = std::mem::replace(&mut active.runtime, ActiveRuntime::Reaped);
            let stop_error = stop_orphan_runtime(runtime);
            if let Some(err) = stop_error {
                active.stop_incomplete = true;
                self.inner.note_error(format!(
                    "取消录制启动时停止运行时失败：直播间 {room_id}：{err}"
                ));
            }
            // The child is gone (or the runtime failed to stop): let the size
            // splitter drain the pipe and finish the last part before the
            // attempt is finalized. If the bounded wait expires, the pipeline
            // (and with it the open rows) is handed to the background
            // completion path; the attempt/session must NOT be ended from
            // incomplete files.
            let mut split_running = false;
            if let Some(split) = &active.split {
                if split.wait_finished(split_finish_wait(Duration::from_secs(10))) {
                    active.stop_incomplete = false;
                } else {
                    active.stop_incomplete = true;
                    split_running = true;
                    self.inner.note_error(format!(
                        "取消录制启动时大小分段收尾超时：直播间 {room_id}；已转入后台等待收尾完成后登记"
                    ));
                }
            }
            let user_stopped = lock(&self.inner.ffmpeg_manual_stop).contains_key(&room_id);
            if split_running {
                self.handoff_split_completion(active, user_stopped, true, false);
            } else {
                let _ = self.finalize_recording_parts(&active, false);
                self.recording_finish_ffmpeg_attempt(&active, user_stopped, true);
            }
            guard.release();
            return Err(if duplicate {
                "直播间已有活动录制，重复启动已取消".to_string()
            } else {
                "录制启动已取消".to_string()
            });
        }
        reservations.remove(&room_id);
        guard.finished = true;
        active_map.insert(room_id, active);
        drop(active_map);
        drop(reservations);
        self.ffmpeg_update_cached();
        self.refresh_stopped_room_view(room_id);
        self.inner.bump();
        Ok(())
    }

    fn start_room_attempt(
        &self,
        room_id: u32,
        trigger: recording::AttemptTrigger,
        http_fallback: bool,
    ) -> Result<(), String> {
        self.start_room_attempt_checked(room_id, trigger, http_fallback, None)
    }

    /// `approved_monitor_generation` is the per-room monitor generation the
    /// supervisor captured when it decided to auto-start (with the poll result
    /// it based that decision on). An automatic start is refused at the gate
    /// if the user changed the auto-record switch in the meantime, closing the
    /// stale-cache off→on race.
    fn start_room_attempt_checked(
        &self,
        room_id: u32,
        trigger: recording::AttemptTrigger,
        http_fallback: bool,
        approved_monitor_generation: Option<u64>,
    ) -> Result<(), String> {
        let automatic = matches!(
            trigger,
            recording::AttemptTrigger::Auto | recording::AttemptTrigger::Retry
        );
        // A supervisor/retry start (Auto/Retry) only begins while auto-record
        // is still on. This closes the race where the tick observed it on and
        // the user turns it off before the reservation is created. It never
        // gates explicit manual starts, and a fallback that continues an
        // already-started chain goes through start_fallback_attempt instead.
        if automatic && (!self.room_auto_record(room_id) || self.auto_start_pending_poll(room_id)) {
            return Ok(());
        }
        // Gate + reservation are atomic w.r.t. auto-record switch mutations.
        let mut guard = {
            let _monitor = lock(&self.inner.monitor_transition_lock);
            // Only a new manual start is a user intent that overrides a
            // previous stop barrier and current-live skip. Automatic/retry
            // starts must never clear them: a tick that already passed its
            // checks can otherwise erase the barrier that a concurrent
            // stop_room_recording just installed while it waits for the old
            // runtime. A manual start never changes the persisted auto-record
            // switch.
            if !http_fallback && trigger == recording::AttemptTrigger::Manual {
                lock(&self.inner.ffmpeg_manual_stop).remove(&room_id);
                if self.room_skip_live(room_id).is_some() {
                    if let Err(err) = self.persist_room_skip_live(room_id, None) {
                        self.inner.note_error(format!(
                            "直播间 {room_id} 清除本场跳过状态失败：{err}"
                        ));
                    }
                }
            }
            if automatic
                && (!self.room_auto_record(room_id)
                    || self.auto_start_pending_poll(room_id)
                    || self.room_skip_live(room_id).is_some_and(|marker| {
                        let cache = lock(&self.inner.room_cache);
                        Self::skip_applies_to_live(
                            &marker,
                            cache.get(&room_id).and_then(|info| info.live_started_at),
                        )
                    })
                    || approved_monitor_generation
                        .is_some_and(|expected| self.monitor_generation(room_id) != expected))
            {
                return Ok(());
            }
            match self.begin_start(room_id, trigger == recording::AttemptTrigger::Manual) {
                Ok(guard) => guard,
                // Idempotent: an active recording or another start/fallback
                // preparation already owns this room.
                Err(StartAcquireError::Busy) => return Ok(()),
                Err(StartAcquireError::Concurrency(limit)) => {
                    return Err(format!("已达到并发录制上限 {limit}"));
                }
            }
        };
        let settings = lock(&self.inner.settings).clone();
        let effective = self.room_effective_config(&settings, room_id)?;
        // Freeze the content configuration for this new recording session.
        // Fallback/HTTPS retry/retry/save_cover decisions of this chain reuse
        // this snapshot; fallback attempts of the same session copy it.
        let snapshot = recording::AttemptConfigSnapshot::from_effective(&effective);
        let preferred = snapshot.engine;
        let route = AttemptRoute {
            engine: preferred,
            requested_engine: preferred,
            fallback_reason: None,
            session_id: None,
            trigger,
            prefetched_choice: None,
        };
        match self.start_engine_attempt(room_id, &settings, &snapshot, &route, http_fallback, &mut guard) {
            Ok(()) => Ok(()),
            Err(StartAttemptError::Fatal(message)) => {
                if preferred == RecorderEngine::Ffmpeg {
                    // A provider/argument failure after stream selection (for
                    // example AV1 -> MPEG-TS) has no process row yet; record
                    // durable failed-start evidence instead of only a toast.
                    self.recording_record_failed_attempt(
                        room_id,
                        None,
                        RecorderEngine::Ffmpeg,
                        RecorderEngine::Ffmpeg,
                        trigger,
                        None,
                        &message,
                        Some(snapshot.clone()),
                    );
                }
                Err(message)
            }
            Err(StartAttemptError::Cancelled) => Err("录制启动已取消".into()),
            Err(StartAttemptError::Fallback(reason)) => {
                if preferred == RecorderEngine::Ffmpeg {
                    return Err(reason.text());
                }
                // The auto-record / monitor-window / title-keyword gates were
                // already applied when this chain was started (or the user
                // explicitly started it). They are not re-checked here: turning
                // auto monitoring off after the chain started must not block
                // its one-time fallback.
                if !self.confirm_room_live_for_fallback(room_id) {
                    return Err(format!("{}（直播间未在直播，未执行 FFmpeg 回退）", reason.message));
                }
                // AV1 cannot be muxed into MPEG-TS. Fetch and validate an
                // explicit TS target or an Auto target (which may resolve to a
                // TS HLS source) *before* consuming the one-shot allowance, so
                // an unservable request fails plainly instead of burning the
                // fallback on FFmpeg argument rejection. FLV/MKV/MP4 targets
                // are handled by their runtime argument builder as before.
                let mut prefetched = None;
                if matches!(
                    snapshot.output_format,
                    RecorderOutputFormat::Ts | RecorderOutputFormat::Auto
                ) {
                    if let Ok(choice) = self.fetch_choice_for_start(room_id, &snapshot, wait_ms_for(&settings)) {
                        if let Err(err) = ffmpeg_recorder::validate_record_request(
                            &choice,
                            snapshot.only_audio,
                            snapshot.output_format,
                        ) {
                            return Err(format!(
                                "{}；FFmpeg 无法处理该请求，未使用本次 FFmpeg 回退：{err}",
                                reason.text()
                            ));
                        }
                        prefetched = Some(choice);
                    }
                }
                let key = format!("room:{room_id}");
                if !lock(&self.inner.fallback_pre_start).consume(key) {
                    return Err(format!("{}（该直播间当前故障链已使用过一次 FFmpeg 回退）", reason.message));
                }
                match self.start_fallback_attempt(
                    room_id,
                    None,
                    preferred,
                    &reason.text(),
                    &settings,
                    &snapshot,
                    http_fallback,
                    &mut guard,
                    prefetched,
                ) {
                    Ok(()) => Ok(()),
                    Err(err) if err == "录制启动已取消" => Err(err),
                    Err(err) => Err(format!("{}；FFmpeg 回退也失败：{err}", reason.text())),
                }
            }
        }
    }

    /// Start FFmpeg as the one-time fallback for `requested_engine`, continuing
    /// `session_id` when the preferred process had already created a session.
    #[allow(clippy::too_many_arguments)]
    fn start_fallback_attempt(
        &self,
        room_id: u32,
        session_id: Option<&str>,
        requested_engine: RecorderEngine,
        reason: &str,
        settings: &Settings,
        config: &recording::AttemptConfigSnapshot,
        http_fallback: bool,
        guard: &mut StartGuard,
        prefetched_choice: Option<ffmpeg_recorder::StreamChoice>,
    ) -> Result<(), String> {
        let route = AttemptRoute {
            engine: RecorderEngine::Ffmpeg,
            requested_engine,
            fallback_reason: Some(reason.to_string()),
            session_id: session_id.map(str::to_string),
            trigger: recording::AttemptTrigger::Fallback,
            prefetched_choice,
        };
        match self.start_engine_attempt(room_id, settings, config, &route, http_fallback, guard) {
            Ok(()) => Ok(()),
            Err(StartAttemptError::Cancelled) => {
                // The preferred attempt was already closed with the session
                // left open for this fallback. A stop/remove/shutdown that
                // cancels the fallback must not leave that session open.
                if let Some(existing) = session_id {
                    self.recording_end_open_session(room_id, existing);
                }
                Err("录制启动已取消".into())
            }
            Err(err) => {
                let message = err.message().to_string();
                self.recording_record_failed_attempt(
                    room_id,
                    session_id,
                    RecorderEngine::Ffmpeg,
                    requested_engine,
                    recording::AttemptTrigger::Fallback,
                    Some(reason.to_string()),
                    &message,
                    Some(config.clone()),
                );
                Err(message)
            }
        }
    }

    /// Start exactly one engine for `route.engine`: an external FFmpeg/mesio
    /// child process, or the in-process embedded BililiveRecorder session. All
    /// engine-specific checks (capabilities, assets/binaries, selected source,
    /// arguments, naming) use this explicit engine, never the global default.
    fn fetch_choice_for_start(
        &self,
        room_id: u32,
        config: &recording::AttemptConfigSnapshot,
        wait_ms: u64,
    ) -> Result<ffmpeg_recorder::StreamChoice, StartAttemptError> {
        #[cfg(test)]
        {
            let gate = { lock(&self.inner.test_start_gate).clone() };
            if let Some(gate) = gate {
                gate.block();
            }
        }
        let retries = config.quality_retry.min(10);
        let mut choice_result: Result<ffmpeg_recorder::StreamChoice, String> =
            Err("未尝试获取直播流".into());
        for attempt in 0..=retries {
            choice_result = self
                .fetch_play_info_for_start(room_id, config.quality)
                .and_then(|data| {
                    ffmpeg_recorder::parse_stream_choice(
                        &data,
                        config.quality,
                        config.stream_format,
                        config.stream_codec,
                    )
                });
            if choice_result.is_ok() {
                break;
            }
            if attempt < retries {
                thread::sleep(Duration::from_millis(
                    wait_ms.clamp(100, 5000),
                ));
            }
        }
        choice_result.map_err(|err| StartAttemptError::fallback("stream_unavailable", err))
    }

    fn start_engine_attempt(
        &self,
        room_id: u32,
        settings: &Settings,
        config: &recording::AttemptConfigSnapshot,
        route: &AttemptRoute,
        http_fallback: bool,
        guard: &mut StartGuard,
    ) -> Result<(), StartAttemptError> {
        let engine = route.engine;
        let engine_label = managed_engine_label(engine);
        let is_mesio = engine == RecorderEngine::Mesio;
        let is_embedded = engine == RecorderEngine::BililiveFlv;
        if guard.is_cancelled() {
            return Err(StartAttemptError::Cancelled);
        }
        if self.start_concurrency_exceeded(settings) {
            return Err(StartAttemptError::Fatal("已达到并发录制上限".into()));
        }
        if let Some(reason) =
            engine_routing::capability_reason(engine, config.output_format, config.only_audio)
        {
            return Err(StartAttemptError::Fallback(reason));
        }
        // Every engine now supports Size: embedded natively, FFmpeg and mesio
        // through the host FLV-pipe splitter (mesio via `-O stdout`). A room
        // that falls back to FFmpeg therefore keeps Size instead of degrading.
        let segment_mode = config.segment_mode;
        if route.session_id.is_some() && engine != RecorderEngine::Ffmpeg {
            return Err(StartAttemptError::Fatal(
                "只有 FFmpeg 可以接续同一录制会话进行回退".into(),
            ));
        }
        // Load the embedded engine before any network work. A missing asset or
        // loader/ABI failure is a fallback reason for this room; it must never
        // make the shared supervisor fail.
        let embedded_engine = if is_embedded {
            let assets = embedded_engine::resolve()
                .map_err(|err| StartAttemptError::fallback("engine_unavailable", err))?;
            Some(
                embedded_engine::EmbeddedEngine::load(&assets).map_err(|err| {
                    StartAttemptError::fallback(
                        "engine_load_failed",
                        format!(
                            "无法加载内嵌录播姬引擎（{}，{}）：{err}",
                            assets.engine_dir.display(),
                            assets.layout.label()
                        ),
                    )
                })?,
            )
        } else {
            None
        };
        let resolved = tools::resolve(settings);
        // Non-FLV size parts are remuxed by the resolved FFmpeg binary (the
        // mesio streaming path only ever targets FLV, so this is unused there).
        let remux_ffmpeg = resolved.ffmpeg.clone().unwrap_or_default();
        let binary = if is_embedded {
            None
        } else {
            let path = match engine {
                RecorderEngine::Mesio => resolved.mesio(),
                RecorderEngine::Ffmpeg => resolved.ffmpeg(),
                RecorderEngine::BililiveFlv => unreachable!("embedded branch handled above"),
            }
            .map_err(|err| StartAttemptError::fallback("missing_tool", err.clone()))?;
            Some(path.to_path_buf())
        };

        let info = lock(&self.inner.room_cache).get(&room_id).cloned().unwrap_or_default();
        let managed = lock(&self.inner.ffmpeg_rooms).iter().find(|r| r.room_id == room_id).cloned().unwrap_or(FfmpegManagedRoom { room_id, auto_record: false, name: info.uname.clone(), title: info.title.clone(), ..Default::default() });
        let mut choice = match route.prefetched_choice.clone() {
            Some(choice) => choice,
            None => self.fetch_choice_for_start(room_id, config, wait_ms_for(settings))?,
        };
        if let Some(reason) = engine_routing::source_reason(
            engine,
            config.output_format,
            &choice.format,
            config.only_audio,
        ) {
            return Err(StartAttemptError::Fallback(reason));
        }
        if !config.custom_host.trim().is_empty() {
            choice.url = ffmpeg_recorder::apply_custom_host(&choice.url, &config.custom_host);
        }
        if http_fallback {
            if let Some(rest) = choice.url.strip_prefix("https://") {
                choice.url = format!("http://{rest}");
            }
        }
        let output_container = if is_embedded {
            ffmpeg_recorder::OutputContainer::Flv
        } else {
            ffmpeg_recorder::resolve_output_container(&choice, config.output_format)
        };
        let ext = crate::engine::output_extension(engine, config.output_format, &choice.format)
            .map_err(|incompat| StartAttemptError::fallback(incompat.reason.as_str(), incompat.message()))?;
        let ctx = RecordingNameContext {
            room_id,
            owner: if info.uname.trim().is_empty() { managed.name.clone() } else { info.uname.clone() },
            title: if info.title.trim().is_empty() { managed.title.clone() } else { info.title.clone() },
            remarks: managed.name.clone(),
        };
        let configured_base = PathBuf::from(&config.records_dir);
        let records_root = std::path::absolute(&configured_base).unwrap_or(configured_base);
        let candidate = ffmpeg_recorder::recording_output_path(&records_root, &config.name_rule, &ctx, chrono::Local::now(), ext);
        // Time and Size segmentation reserve a collision-free *base*; predicted
        // part paths then carry `_partNNN` (Size parts come from the host
        // splitter and use the same helpers/naming as Time). Off keeps the
        // single-file uniqueness. Embedded always emits PART files, and those
        // names are final.
        let output = if is_mesio {
            if segment_mode != RecorderSegmentMode::Off {
                crate::mesio::unique_segment_output_path(&candidate)
            } else {
                crate::mesio::unique_final_output_path(&candidate)
            }
        } else if is_embedded {
            embedded_engine::unique_output_path(&candidate)
        } else if segment_mode != RecorderSegmentMode::Off {
            ffmpeg_recorder::unique_segment_output_path(&candidate, output_container)
        } else {
            // Single-file FFmpeg output reserves the same-base XML path too (R7).
            crate::fsutil::unique_video_path(&candidate)
        };
        if let Some(parent) = output.parent() {
            ensure_dir(parent).map_err(|err| StartAttemptError::Fatal(format!("无法创建录制子目录：{err}")))?;
        }
        let session_id = route
            .session_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        // Hidden directory for intermediate FLV parts (and remux temps) of a
        // non-FLV Size target. It lives directly under the effective records
        // root, not under the name-rule output parent: the default rule is
        // `{owner}/{year}-...`, so an output-parent location would hide the
        // session inside `<records>/<owner>/.loom-split/` where the root-level
        // startup scan could never see it after a crash. It is per attempt
        // session and removed when the remux worker drains; startup cleanup
        // removes leftovers under the records root and nested legacy layouts.
        let size_intermediate_dir = records_root.join(".loom-split").join(&session_id);
        let size_split = segment_mode == RecorderSegmentMode::Size && !is_embedded;
        let started_at = now();
        let room_name = if info.uname.trim().is_empty() { managed.name.clone() } else { info.uname.clone() };
        let title = if info.title.trim().is_empty() { managed.title.clone() } else { info.title.clone() };

        // All blocking preparation (live confirm, play-info retries, argument
        // building) is done. Re-check intent and capacity immediately before
        // creating the runtime; the reservation is still visible to stop.
        if guard.is_cancelled() {
            return Err(StartAttemptError::Cancelled);
        }
        if self.start_concurrency_exceeded(settings) {
            return Err(StartAttemptError::Fatal("已达到并发录制上限".into()));
        }
        let mut split_stdout: Option<std::process::ChildStdout> = None;
        let (runtime, native_report) = if is_embedded {
            let Some(embedded) = embedded_engine else {
                return Err(StartAttemptError::Fatal("内嵌录播姬引擎未加载".into()));
            };
            let request =
                embedded_engine::RecordingRequest::from_snapshot(&choice, &output, config);
            let (recorder, report) = embedded.start(&request).map_err(|err| {
                StartAttemptError::fallback(
                    "native_start_failed",
                    format!("内嵌录播姬启动失败：{err}"),
                )
            })?;
            (ActiveRuntime::Embedded(recorder), Some(report))
        } else {
            let Some(binary) = binary else {
                return Err(StartAttemptError::Fatal("录制器可执行文件未解析".into()));
            };
            // Size recordings stream FLV to a pipe read by the host splitter
            // (FFmpeg: stdout pipe muxer; mesio: `-O stdout`); Time/Off keep
            // writing their direct files.
            let args = if size_split {
                match engine {
                    RecorderEngine::Ffmpeg => {
                        let split = ffmpeg_recorder::build_size_split_args(
                            &choice,
                            config.only_audio,
                            config.output_format,
                        )
                        .map_err(StartAttemptError::Fatal)?;
                        debug_assert_eq!(split.container, output_container);
                        split.args
                    }
                    RecorderEngine::Mesio => {
                        crate::mesio::record_args_streaming(&choice)
                            .map_err(StartAttemptError::Fatal)?
                    }
                    RecorderEngine::BililiveFlv => {
                        unreachable!("embedded branch handled above")
                    }
                }
            } else {
                match engine {
                    RecorderEngine::Mesio => crate::mesio::record_args_with_options(
                        &choice,
                        &output,
                        config.only_audio,
                        config.output_format,
                        segment_mode,
                        config.segment_minutes,
                    )
                    .map_err(StartAttemptError::Fatal)?,
                    RecorderEngine::Ffmpeg => ffmpeg_recorder::build_record_args_for_request(
                        &choice,
                        &output,
                        config.only_audio,
                        config.output_format,
                        segment_mode,
                        config.segment_minutes,
                    )
                    .map_err(StartAttemptError::Fatal)?,
                    RecorderEngine::BililiveFlv => {
                        unreachable!("embedded branch handled above")
                    }
                }
            };
            let log_dir = self.inner.data_dir.join("logs");
            let _ = fs::create_dir_all(&log_dir);
            let log_path =
                log_dir.join(format!("{}-{room_id}.log", managed_engine_log_prefix(engine)));
            let log = fs::OpenOptions::new().create(true).append(true).open(&log_path)
                .map_err(|err| StartAttemptError::fallback("start_failed", format!("无法创建 {engine_label} 录制日志：{err}")))?;
            let log_err = log.try_clone()
                .map_err(|err| StartAttemptError::fallback("start_failed", format!("无法复制 {engine_label} 日志句柄：{err}")))?;
            let mut cmd = Command::new(binary);
            cmd.args(&args).stdin(Stdio::piped());
            if size_split {
                // Media goes to the splitter; stderr/log stays in the log file.
                cmd.stdout(Stdio::piped());
            } else {
                cmd.stdout(Stdio::from(log));
            }
            cmd.stderr(Stdio::from(log_err));
            crate::process::hide_console(&mut cmd);
            let mut child = cmd.spawn()
                .map_err(|err| StartAttemptError::fallback("spawn_failed", format!("无法启动 {engine_label} 录制进程：{err}")))?;
            if size_split {
                // Taken before the attempt row is created; the reader thread
                // starts only after the row exists (see below).
                split_stdout = child.stdout.take();
                if split_stdout.is_none() {
                    let _ = stop_orphan_runtime(ActiveRuntime::Process(child));
                    return Err(StartAttemptError::Fatal(
                        "无法取得录制进程的 FLV 管道".into(),
                    ));
                }
            }
            (ActiveRuntime::Process(child), None)
        };
        // Segmented runtimes create rows only when a part is known to contain
        // media (size > 0 / hasMedia). Off FFmpeg/mesio keeps the eager
        // single-file row at `output`.
        let initial_media = if is_embedded || segment_mode != RecorderSegmentMode::Off {
            None
        } else {
            Some(output.as_path())
        };
        let begin = if let Some(existing) = route.session_id.as_deref() {
            self.recording_begin_fallback_attempt(
                room_id,
                existing,
                &output,
                initial_media,
                &records_root,
                &room_name,
                &title,
                started_at,
                route.requested_engine,
                route.fallback_reason.clone().unwrap_or_else(|| "fallback".into()),
                Some(config.clone()),
            )
        } else {
            self.recording_begin_ffmpeg_attempt_with_config(
                room_id,
                &session_id,
                &output,
                initial_media,
                &records_root,
                &room_name,
                &title,
                route.trigger,
                started_at,
                engine,
                route.requested_engine,
                route.fallback_reason.clone(),
                Some(config.clone()),
            )
        };
        let (attempt_id, media_id) = match begin {
            Ok(ids) => ids,
            Err(err) => {
                if let Some(stop_error) = stop_orphan_runtime(runtime) {
                    self.inner.note_error(format!(
                        "停止无法登记录制会话的运行时失败：直播间 {room_id}：{stop_error}"
                    ));
                }
                return Err(StartAttemptError::Fatal(format!(
                    "无法创建录制领域会话，已停止录制运行时：{err}"
                )));
            }
        };
        let mut active = FfmpegActive {
                runtime,
                room_id,
                output: output.clone(),
                segment_mode,
                output_container,
                engine,
                requested_engine: route.requested_engine,
                fallback_reason: route.fallback_reason.clone(),
                trigger: route.trigger,
                session_id: session_id.clone(),
                started_at,
                http_fallback,
                started_emitted: false,
                attempt_id,
                media_id,
                records_root,
                config: config.clone(),
                native_report,
                stop_incomplete: false,
                split: None,
        };
        // Start the split pipeline only after the attempt row exists, so every
        // Opened/Closed update the pump applies has a domain attempt/session to
        // attach to. The sink runs on the pump thread (store I/O never on the
        // pipe-reader thread) and applies updates through the same idempotent
        // per-part reconcile path as tick/finalize.
        if let Some(stdout) = split_stdout {
            let target_bytes = config.segment_size_mb.saturating_mul(1024 * 1024);
            let started = (|| -> Result<crate::split_recording::SplitRecording, String> {
                let policy = crate::flv_split::SplitPolicy::new(target_bytes)?;
                let plan = crate::flv_split::SplitPlan::new(
                    output.clone(),
                    output_container,
                    size_intermediate_dir.clone(),
                );
                let backend = self.clone();
                // Base context for the pump; the factory adds the snapshot
                // handle so the pump can read a part's open wall time when it
                // applies that part's close.
                let pump_ctx = active.part_context();
                crate::split_recording::SplitRecording::start(
                    stdout,
                    crate::split_recording::SplitConfig { plan, policy },
                    remux_ffmpeg.clone(),
                    move |snapshot| {
                        let ctx = PartContext {
                            split: Some(snapshot),
                            ..pump_ctx.clone()
                        };
                        let backend = backend.clone();
                        Box::new(move |update| backend.apply_split_update(&ctx, update))
                    },
                )
            })();
            match started {
                Ok(split) => {
                    // Register before the pipeline can become detached: startup
                    // cleanup must see this session directory as in-use from the
                    // moment the reader/remux threads exist.
                    {
                        let mut pipelines = lock(&self.inner.split_pipelines);
                        pipelines.retain(|_, pipeline| !pipeline.snapshot.is_finished());
                        pipelines.insert(
                            session_id.clone(),
                            SplitPipeline {
                                intermediate_dir: size_intermediate_dir.clone(),
                                snapshot: split.snapshot_handle(),
                            },
                        );
                    }
                    active.split = Some(split);
                }
                Err(err) => {
                    let runtime = std::mem::replace(&mut active.runtime, ActiveRuntime::Reaped);
                    let _ = stop_orphan_runtime(runtime);
                    self.recording_finish_ffmpeg_attempt(&active, false, true);
                    return Err(StartAttemptError::Fatal(format!(
                        "无法启动按大小分段：{err}"
                    )));
                }
            }
        }
        self.commit_start(guard, active).map_err(|err| {
            if err.contains("取消") {
                StartAttemptError::Cancelled
            } else {
                StartAttemptError::Fatal(err)
            }
        })
    }

    /// Complete a size-splitter runtime once its pipeline has finished. A
    /// drain-timeout marker is cleared here because the last part is now
    /// final: the normal per-part registration and attempt finish must run.
    fn finish_split_completion(
        &self,
        mut proc: FfmpegActive,
        user_stopped: bool,
        end_session: bool,
        emit_events: bool,
    ) {
        if proc
            .split
            .as_ref()
            .is_some_and(|split| split.is_finished())
        {
            proc.stop_incomplete = false;
        }
        let _ = self.finalize_recording_parts(&proc, emit_events);
        self.recording_finish_ffmpeg_attempt(&proc, user_stopped, end_session);
        // The pipeline is finished and its completion path has run: release
        // the registry entry so long-lived processes do not retain snapshots.
        lock(&self.inner.split_pipelines).remove(&proc.session_id);
        self.inner.bump();
    }

    /// Hand an unfinished size-splitter pipeline (stop/cancel/shutdown drain
    /// timeout) to a background completion thread. That thread owns the
    /// pipeline and waits for its last part to close and remux before running
    /// the ordinary finalize + attempt finish. While it waits, open rows,
    /// the attempt and the session stay non-terminal. If completion still does
    /// not happen within the remux queue bound, the rows are left for startup
    /// recovery instead of being closed/failed from incomplete files.
    fn handoff_split_completion(
        &self,
        proc: FfmpegActive,
        user_stopped: bool,
        end_session: bool,
        emit_events: bool,
    ) {
        let Some(split) = proc.split.as_ref() else {
            self.finish_split_completion(proc, user_stopped, end_session, emit_events);
            return;
        };
        let handle = split.snapshot_handle();
        let room_id = proc.room_id;
        let backend = self.clone();
        let spawned = thread::Builder::new()
            .name(format!("blt-split-complete-{room_id}"))
            .spawn(move || {
                if handle.wait_finished(SPLIT_BACKGROUND_COMPLETION_WAIT) {
                    backend.finish_split_completion(proc, user_stopped, end_session, emit_events);
                } else {
                    backend.inner.note_error(format!(
                        "直播间 {room_id} 的大小分段在后台等待 {} 秒后仍未收尾，保留未完成的录制行/尝试，交由下次启动恢复",
                        SPLIT_BACKGROUND_COMPLETION_WAIT.as_secs()
                    ));
                    // Dropping the runtime detaches the still-unfinished
                    // pipeline; open rows/attempt/session stay non-terminal so
                    // startup recovery (not stale files) resolves them.
                    drop(proc);
                }
            });
        if let Err(err) = spawned {
            self.inner.note_error(format!(
                "无法启动大小分段后台收尾线程：直播间 {room_id}：{err}；保留未完成的录制行/尝试，交由下次启动恢复"
            ));
            // The failed spawn already dropped the closure (and with it the
            // runtime/pipeline). Never fall back to finalizing the attempt from
            // incomplete files.
        }
    }

    fn ffmpeg_stop_active(&self, only: Option<u32>) -> usize {
        let entries: Vec<(u32, FfmpegActive)> = {
            let mut active = lock(&self.inner.ffmpeg_active);
            match only {
                Some(id) => active.remove(&id).into_iter().map(|p| (id, p)).collect(),
                None => active.drain().collect(),
            }
        };
        let count = entries.len();
        let mut ids: Vec<u32> = Vec::with_capacity(count);
        let mut procs: Vec<FfmpegActive> = Vec::with_capacity(count);
        for (id, proc) in entries { ids.push(id); procs.push(proc); }
        for error in stop_active_gracefully(&mut procs, Duration::from_secs(5)) {
            self.inner.note_error(error);
        }
        for (id, mut proc) in ids.into_iter().zip(procs.into_iter()) {
            let part_layout = proc.uses_part_files();
            if proc
                .split
                .as_ref()
                .is_some_and(|split| !split.is_finished())
            {
                // Drain timed out: keep the attempt/session/rows open and let
                // the background completion path finish them once the last
                // part (possibly still remuxing) is actually final.
                self.handoff_split_completion(proc, true, true, true);
                continue;
            }
            if proc.split.is_some() {
                // The pipeline finished between the shared deadline and here;
                // its timeout marker no longer applies.
                proc.stop_incomplete = false;
            }
            let _ = self.finalize_recording_parts(&proc, true);
            self.recording_finish_ffmpeg_attempt(&proc, true, true);
            if proc.stop_incomplete || part_layout {
                continue;
            }
            let duration = (now() - proc.started_at).num_milliseconds().max(0) as f64 / 1000.0;
            let size = fs::metadata(&proc.output).ok().map(|m| m.len());
            self.ffmpeg_emit_event(id, "recording.output.closed", &proc.session_id, &proc.records_root, Some(&proc.output), Some(duration), size);
        }
        count
    }

    fn start_ffmpeg_recorder(&self) -> Result<RecorderCached, String> {
        let _op = lock(&self.inner.recorder_op_lock);
        self.retry_pending_finishes();
        let engine = self.recorder_engine();
        if lock(&self.inner.recorder).cached.running {
            let cached = {
                let mut rec = lock(&self.inner.recorder);
                rec.cached.engine = engine;
                rec.cached.clone()
            };
            return Ok(cached);
        }
        let settings = lock(&self.inner.settings).clone();
        let rooms = lock(&self.inner.ffmpeg_rooms).clone();
        // Recover leftover embedded-writer part files when at least one room
        // actually prefers the embedded engine, whatever the global default is.
        if rooms.iter().any(|room| self.room_engine(&settings, room.room_id) == RecorderEngine::BililiveFlv) {
            self.recover_embedded_parts(&settings);
        }
        // Remove leftover hidden size-split intermediates from a crashed
        // process. Independent of the configured engine; final FLV/TS/MKV/MP4
        // parts are never touched.
        self.recover_split_intermediates(&settings);
        let resolved = tools::resolve(&settings);
        // The supervisor is engine-agnostic: a missing default binary or
        // engine asset is a per-room problem (fallback to FFmpeg if allowed),
        // never a reason to refuse to supervise rooms that override the engine.
        let binary = match engine {
            RecorderEngine::Mesio => resolved.mesio().ok().map(Path::to_path_buf),
            RecorderEngine::Ffmpeg => resolved.ffmpeg().ok().map(Path::to_path_buf),
            RecorderEngine::BililiveFlv => {
                embedded_engine::resolve().ok().map(|assets| assets.engine_dir)
            }
        }
        .unwrap_or_default();
        if settings.auto_start_webhook && lock(&self.inner.webhook).is_none() {
            if let Err(err) = self.start_webhook() { self.inner.note_error(format!("启动 WebHook 失败：{err}")); }
        }
        let engine_generation = self.inner.engine_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let cached = RecorderCached {
            running: true, engine, pid: None,
            binary_path: binary.to_string_lossy().into_owned(),
            version: format!("多引擎录制（默认 {}）", managed_engine_label(engine)),
            error: None, rooms: Vec::new(), last_sync: Some(now()),
        };
        {
            let mut rec = lock(&self.inner.recorder);
            rec.cached = cached.clone();
        }
        self.ffmpeg_update_cached();
        let cached = self.recorder_cached();
        let weak = Arc::downgrade(&self.inner);
        let _ = thread::Builder::new().name("blt-ffmpeg-recorder".into()).spawn(move || {
            loop {
                {
                    let Some(inner) = weak.upgrade() else { return; };
                    if inner.engine_generation.load(Ordering::SeqCst) != engine_generation { return; }
                    let backend = Backend { inner: inner.clone() };
                    let _ = backend.ffmpeg_tick();
                }
                let started = Instant::now();
                // Re-read the interval on every poll so monitor-setting changes
                // apply to the next scheduling decision without restarting the
                // supervisor or interrupting active recordings.
                loop {
                    thread::sleep(Duration::from_millis(240));
                    let Some(inner) = weak.upgrade() else { return; };
                    if inner.engine_generation.load(Ordering::SeqCst) != engine_generation { return; }
                    let backend = Backend { inner: inner.clone() };
                    let interval =
                        Duration::from_secs(backend.effective_recorder_timing().interval_secs.max(5));
                    if started.elapsed() >= interval {
                        break;
                    }
                }
            }
        });
        self.inner.bump();
        Ok(cached)
    }

    fn refresh_ffmpeg_recorder(&self) -> Result<RecorderCached, String> {
        self.retry_pending_finishes();
        self.ffmpeg_reap_finished();
        self.ffmpeg_update_cached();
        Ok(self.recorder_cached())
    }

    pub fn stop_recorder(&self) -> RecorderCached {
        self.stop_recorder_inner(true, true)
    }

    fn stop_recorder_inner(&self, emit_events: bool, stop_danmaku: bool) -> RecorderCached {
        // Install the "supervisor is stopping" gate before waiting for any
        // runtime. A tick that already passed its generation/running checks,
        // or a start that captured the bumped generation, must not begin or
        // commit while the old runtime is draining.
        let _stopping = RecorderStoppingGuard::new(&self.inner.recorder_stopping);
        // Cancel every start/fallback preparation first; shutdown, settings
        // restart and explicit stop must not race one into a late spawn.
        self.cancel_all_starts();
        let generation = self.inner.engine_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = generation;
        *lock(&self.inner.fallback_pre_start) = crate::engine::FallbackTracker::default();
        *lock(&self.inner.fallback_session) = crate::engine::FallbackTracker::default();
        let engine = self.recorder_engine();
        if emit_events {
            let _ = self.ffmpeg_stop_active(None);
        } else {
            let mut entries: Vec<FfmpegActive> = { lock(&self.inner.ffmpeg_active).drain().map(|(_, p)| p).collect() };
            // Closing the window must not hang for 5s per room: one shared
            // deadline for all active runtimes, then kill external children or
            // bound-join embedded sessions.
            for error in stop_active_gracefully(&mut entries, Duration::from_secs(3)) {
                self.inner.note_error(error);
            }
            for mut proc in entries {
                if proc
                    .split
                    .as_ref()
                    .is_some_and(|split| !split.is_finished())
                {
                    // Shutdown must not end the attempt/session from incomplete
                    // files. In a long-lived process (tests) the background
                    // path finalizes once the pipeline finishes; a real process
                    // exit leaves the non-terminal rows for startup recovery.
                    self.handoff_split_completion(proc, true, true, false);
                    continue;
                }
                if proc.split.is_some() {
                    proc.stop_incomplete = false;
                }
                let _ = self.finalize_recording_parts(&proc, false);
                self.recording_finish_ffmpeg_attempt(&proc, true, true);
            }
        }
        let _op = lock(&self.inner.recorder_op_lock);
        let mut rec = lock(&self.inner.recorder);
        rec.cached.running = false;
        rec.cached.pid = None;
        rec.cached.rooms.clear();
        rec.cached.error = None;
        rec.cached.engine = engine;
        let cached = rec.cached.clone();
        drop(rec);
        if stop_danmaku {
            let shutting_down = self.inner.shutting_down.load(Ordering::SeqCst);
            // A size-splitter pipeline left to background completion still owns
            // its last part: keep its session-bound danmaku runtime alive so
            // the final part's XML can seal. The completion path stops that
            // session itself once the pipeline finishes.
            let keep_running: HashSet<String> = lock(&self.inner.split_pipelines)
                .iter()
                .filter(|(_, pipeline)| !pipeline.snapshot.is_finished())
                .map(|(session_id, _)| session_id.clone())
                .collect();
            // Session-bound danmaku runtimes normally stop with their
            // LiveSession in the finish path; this is the safety sweep for a
            // runtime whose LiveSession is being torn down by a supervisor stop.
            crate::danmaku_binding::stop_all_sessions_except(
                &self.inner,
                if shutting_down {
                    recording::DanmakuSessionStopReason::Interrupted
                } else {
                    recording::DanmakuSessionStopReason::Disabled
                },
                &keep_running,
            );
        }
        self.inner.bump();
        cached
    }

    pub fn refresh_recorder(&self) -> Result<RecorderCached, String> {
        self.refresh_ffmpeg_recorder()
    }

    /// Insert a newly added room (or explicit re-add) into the domain store
    /// with its chosen auto-record switch and metadata, persisted with the
    /// mirror. Existing rooms go through `set_room_auto_record`.
    fn recording_upsert_room(
        &self,
        room_id: u32,
        auto_record: bool,
        name: Option<&str>,
        title: Option<&str>,
        cover: Option<&str>,
    ) {
        let persist_error = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return };
            let mut next = store.clone();
            let stamp = now();
            if let Some(room) = next.rooms.iter_mut().find(|room| room.room_id == room_id) {
                room.auto_record = auto_record;
                if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
                    room.name = name.to_string();
                }
                if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                    room.title = title.to_string();
                }
                if let Some(cover) = cover.filter(|cover| !cover.trim().is_empty()) {
                    room.cover = cover.to_string();
                }
                room.updated_at = stamp;
            } else {
                let mut room = recording::Room::new(room_id, auto_record, stamp);
                room.name = name.unwrap_or_default().to_string();
                room.title = title.unwrap_or_default().to_string();
                room.cover = cover.unwrap_or_default().to_string();
                next.rooms.push(room);
            }
            match next.save(&self.inner.data_dir) {
                Ok(()) => {
                    *store = next;
                    None
                }
                Err(err) => Some(err.to_string()),
            }
        };
        if let Some(err) = persist_error {
            self.inner.note_error(format!("保存录制房间池失败：{err}"));
        }
    }

    /// Update only cached display metadata in the domain store. The
    /// auto-record switch is store-authoritative and must not be clobbered by
    /// a name/title refresh or adoption pass.
    fn recording_update_room_metadata(
        &self,
        room_id: u32,
        name: Option<&str>,
        title: Option<&str>,
        cover: Option<&str>,
    ) {
        let persist_error = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return };
            let mut next = store.clone();
            let stamp = now();
            let Some(room) = next.rooms.iter_mut().find(|room| room.room_id == room_id) else {
                return;
            };
            let mut changed = false;
            if let Some(name) = name.filter(|name| !name.trim().is_empty()) {
                if room.name != name {
                    room.name = name.to_string();
                    changed = true;
                }
            }
            if let Some(title) = title.filter(|title| !title.trim().is_empty()) {
                if room.title != title {
                    room.title = title.to_string();
                    changed = true;
                }
            }
            if let Some(cover) = cover.filter(|cover| !cover.trim().is_empty()) {
                if room.cover != cover {
                    room.cover = cover.to_string();
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            room.updated_at = stamp;
            match next.save(&self.inner.data_dir) {
                Ok(()) => {
                    *store = next;
                    None
                }
                Err(err) => Some(err.to_string()),
            }
        };
        if let Some(err) = persist_error {
            self.inner.note_error(format!("保存录制房间池失败：{err}"));
        }
    }

    fn recording_remove_room(&self, room_id: u32) {
        let persist_error = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return };
            let mut next = store.clone();
            let before = next.rooms.len();
            next.rooms.retain(|room| room.room_id != room_id);
            if next.rooms.len() == before {
                return;
            }
            match next.save(&self.inner.data_dir) {
                Ok(()) => {
                    *store = next;
                    None
                }
                Err(err) => Some(err.to_string()),
            }
        };
        if let Some(err) = persist_error {
            self.inner.note_error(format!("保存录制房间池失败：{err}"));
        }
    }

    /// Adopt the managed room pool into the recording-domain store. All
    /// selectable engines share this per-room pool.
    ///
    /// Merge rule: rooms missing from the store are created with the mirror's
    /// `auto_record` switch; existing store rooms only refresh their
    /// name/title. Once loaded, the store is authoritative for `auto_record`,
    /// so a stale mirror, an engine switch or a metadata refresh can never
    /// silently re-enable auto-recording.
    fn recording_adopt_engine_rooms(&self) {
        let rooms = lock(&self.inner.ffmpeg_rooms).clone();
        let persist_error = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return };
            let mut next = store.clone();
            let stamp = now();
            let mut changed = false;
            for mirror in rooms {
                if let Some(room) = next.rooms.iter_mut().find(|room| room.room_id == mirror.room_id) {
                    let mut touched = false;
                    if !mirror.name.trim().is_empty() && room.name != mirror.name {
                        room.name = mirror.name.clone();
                        touched = true;
                    }
                    if !mirror.title.trim().is_empty() && room.title != mirror.title {
                        room.title = mirror.title.clone();
                        touched = true;
                    }
                    if touched {
                        room.updated_at = stamp;
                        changed = true;
                    }
                    // Existing store rooms keep auto_record verbatim.
                    continue;
                }
                let mut room = recording::Room::new(mirror.room_id, mirror.auto_record, stamp);
                room.name = mirror.name;
                room.title = mirror.title;
                room.skip_live = mirror.skip_live;
                next.rooms.push(room);
                changed = true;
            }
            if !changed {
                return;
            }
            match next.save(&self.inner.data_dir) {
                Ok(()) => {
                    *store = next;
                    None
                }
                Err(err) => Some(err.to_string()),
            }
        };
        if let Some(err) = persist_error {
            self.inner.note_error(format!("保存录制房间池失败：{err}"));
        }
    }

    pub fn room_overrides(&self, room_id: u32) -> Option<recording::RoomOverrides> {
        lock(&self.inner.recording_store)
            .as_ref()
            .and_then(|store| store.rooms.iter().find(|room| room.room_id == room_id))
            .map(|room| room.overrides.clone())
    }

    /// Replace one room's override layer. Fields left `None` inherit; the
    /// merged result is validated with the same rules as global settings.
    ///
    /// Content fields (engine, paths, format, segments, naming, retries,
    /// cover, only-audio, danmaku enable and the danmaku capture account
    /// selection) are frozen into the recording session's
    /// `AttemptConfigSnapshot`: they take effect from the next new recording
    /// session, and a fallback / HTTPS retry / retry inside the same session
    /// keeps the session's snapshot. A changed danmaku account also leaves the
    /// credential lease and auth status of the current LiveSession untouched.
    /// Scheduling fields (monitor interval, handle-time window, title keywords)
    /// continue to gate new auto starts as live settings. Danmaku content
    /// options additionally stay frozen on `DanmakuSession`.
    pub fn set_room_overrides(
        &self,
        room_id: u32,
        overrides: recording::RoomOverrides,
    ) -> Result<(), String> {
        let settings = lock(&self.inner.settings).clone();
        let previous_engine = self.room_engine(&settings, room_id);
        let new_override_engine = overrides.engine;
        recording::EffectiveConfig::resolve(&settings, &overrides).map_err(|errors| {
            format!(
                "录制配置无效：{}",
                errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("；")
            )
        })?;
        if let Some(interval) = overrides.monitor_interval_secs {
            let base = recording::EffectiveConfig::resolve(
                &settings,
                &recording::RoomOverrides::default(),
            )
            .map_err(|errors| {
                format!(
                    "全局录制设置无效：{}",
                    errors.iter().map(ToString::to_string).collect::<Vec<_>>().join("；")
                )
            })?;
            if interval < base.monitor_interval_secs.value {
                return Err(format!(
                    "房间检查间隔不能短于全局/平台检查间隔 {} 秒；当前调度器按该最小间隔唤醒，较长的房间间隔会按字段生效。",
                    base.monitor_interval_secs.value
                ));
            }
        }
        let persist_error = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else {
                return Err("录制领域存储未加载，无法保存房间配置".into());
            };
            let mut next = store.clone();
            let Some(room) = next.rooms.iter_mut().find(|room| room.room_id == room_id) else {
                return Err(format!("录制房间池中没有直播间 {room_id}"));
            };
            room.overrides = overrides;
            room.updated_at = now();
            match next.save(&self.inner.data_dir) {
                Ok(()) => {
                    *store = next;
                    None
                }
                Err(err) => Some(err.to_string()),
            }
        };
        if let Some(err) = persist_error {
            return Err(format!("保存房间配置失败：{err}"));
        }
        // The room's config changed: a new fault chain may use its fallback.
        // Fallback/retry allowance remains a live setting, not part of the
        // frozen content snapshot.
        self.clear_pre_start_fallback(room_id);
        let new_engine = new_override_engine.unwrap_or(settings.recorder_engine);
        if new_engine != previous_engine {
            // Engine overrides take effect from the next attempt; active
            // processes are not killed here. Session-bound danmaku capture is
            // resolved once at LiveSession start, so a changed room config
            // applies to the next live session.
            if new_engine == RecorderEngine::BililiveFlv
                && lock(&self.inner.recorder).cached.running
            {
        self.recover_embedded_parts(&settings);
            }
        }
        self.inner.bump();
        Ok(())
    }

    /// Resolve the room's danmaku account selection from the same layers as
    /// `EffectiveConfig`: an explicit room override wins (including explicit
    /// anonymous), otherwise the global selector is inherited. Used only for a
    /// session-start path that has no `AttemptConfigSnapshot` to freeze from.
    fn room_danmaku_account_selection(&self, room_id: u32) -> String {
        let settings = lock(&self.inner.settings).clone();
        let overrides = self.room_overrides(room_id).unwrap_or_default();
        if let Ok(effective) = recording::EffectiveConfig::resolve(&settings, &overrides) {
            return effective.danmaku_account.value;
        }
        // An invalid room configuration must not silently pick another
        // account: resolve only the selection layer (room override wins,
        // otherwise global). An explicit invalid id still reaches the lease,
        // which fails closed to degraded without reading a file.
        match &overrides.danmaku_account {
            Some(recording::DanmakuAccountSelection::Anonymous) => String::new(),
            Some(recording::DanmakuAccountSelection::Account(account_id)) => {
                account_id.trim().to_string()
            }
            None => settings.recorder_danmaku_account_id.trim().to_string(),
        }
    }

    /// Resolve and read the explicit danmaku account lease for a `LiveSession`
    /// that is about to start, from the frozen selection of that session.
    ///
    /// `selected_account_id` is the session's resolved selection (empty =
    /// anonymous), taken from its `AttemptConfigSnapshot` when one exists or
    /// from the room's effective selection at that moment otherwise. Live
    /// settings are not re-read here: mid-session changes of the global or room
    /// selection apply to the next new LiveSession only.
    ///
    /// Runs on the worker before the recording-store lock is taken and outside
    /// every UI/snapshot path. It locks the account metadata only long enough
    /// to copy the accounts, then does at most one local read-only file read
    /// (no network, no caching). An empty selection returns anonymous without
    /// touching the provider. The returned lease owns the only in-memory cookie
    /// copy; the persisted row receives only its non-secret
    /// `DanmakuAuthSnapshot`.
    fn danmaku_credential_lease(
        &self,
        selected_account_id: &str,
    ) -> crate::recording_credentials::DanmakuCredentialLease {
        use crate::recording_credentials::{
            BiliupAccountFileProvider, DanmakuCredentialLease, RecordingCredentialProvider,
            resolve_danmaku_credential_lease,
        };
        let selected = selected_account_id.trim();
        if selected.is_empty() {
            return DanmakuCredentialLease::anonymous();
        }
        let accounts = lock(&self.inner.accounts).accounts.clone();
        let provider = BiliupAccountFileProvider::from_env().ok();
        let provider: Option<&dyn RecordingCredentialProvider> =
            provider.as_ref().map(|provider| provider as &dyn RecordingCredentialProvider);
        resolve_danmaku_credential_lease(selected, &accounts, provider)
    }

    /// Start a recording-domain attempt for a freshly spawned FFmpeg process.
    /// The legacy supervisor still owns scheduling/events; these entities give
    /// sessions, attempts and media a durable, validated representation.
    #[allow(clippy::too_many_arguments)]
    fn recording_begin_ffmpeg_attempt_with_config(
        &self,
        room_id: u32,
        session_id: &str,
        _output: &Path,
        initial_media: Option<&Path>,
        records_root: &Path,
        room_name: &str,
        title: &str,
        trigger: recording::AttemptTrigger,
        started_at: chrono::DateTime<chrono::Utc>,
        engine: RecorderEngine,
        requested_engine: RecorderEngine,
        fallback_reason: Option<String>,
        config: Option<recording::AttemptConfigSnapshot>,
    ) -> Result<(String, String), String> {
        // Session-bound danmaku capture options are frozen at LiveSession start
        // (R11/R12): resolve the room's effective enable flag and the global
        // content switches now, before any row is committed.
        let danmaku_content = crate::danmaku_binding::capture_options_for_room(&self.inner, room_id);
        // The capture account is frozen with the same session start: prefer the
        // caller's snapshot (the value stored on the attempt), and only for a
        // caller without a snapshot resolve the room's effective selection at
        // this moment. Never fall back from an explicit room selection to the
        // global account.
        let danmaku_account_id = match &config {
            Some(snapshot) => snapshot.danmaku_account.trim().to_string(),
            None => self.room_danmaku_account_selection(room_id),
        };
        // Explicit opt-in credential lease: resolved once per LiveSession,
        // before the recording-store lock, and only when capture is enabled.
        // Empty selection (the default) is anonymous and never reads a file.
        let danmaku_lease = if danmaku_content.is_some() && !danmaku_account_id.is_empty() {
            self.danmaku_credential_lease(&danmaku_account_id)
        } else {
            crate::recording_credentials::DanmakuCredentialLease::anonymous()
        };
        let mut guard = lock(&self.inner.recording_store);
        let Some(store) = guard.as_mut() else {
            // The domain store is an additive durability layer. If it could
            // not be loaded, keep the legacy FFmpeg recorder available rather
            // than turning one corrupt store into a recording outage.
            return Ok((String::new(), String::new()));
        };
        if store
            .sessions
            .iter()
            .any(|session| session.room_id == room_id && !session.state.is_terminal())
        {
            return Err(format!("直播间 {room_id} 已有未结束的录制会话"));
        }
        let mut next = store.clone();
        let attempt_id = uuid::Uuid::new_v4().to_string();
        let media_id = initial_media
            .map(|_| uuid::Uuid::new_v4().to_string())
            .unwrap_or_default();
        let seq = next
            .attempts
            .iter()
            .filter(|attempt| attempt.room_id == room_id)
            .count()
            .saturating_add(1) as u32;
        let mut session = recording::LiveSession::start(session_id.to_string(), room_id, started_at);
        session.room_name = room_name.to_string();
        session.title = title.to_string();
        let danmaku_session_id = danmaku_content.map(|content| {
            let id = uuid::Uuid::new_v4().to_string();
            let mut row = recording::DanmakuSession::new(
                id.clone(),
                session_id,
                room_id,
                content,
                started_at,
            );
            // Persist only the non-secret session-start snapshot (mode, account
            // id/label, fixed degraded reason). The cookie stays in the lease.
            row.apply_auth_snapshot(danmaku_lease.auth());
            next.danmaku_sessions.push(row);
            session.danmaku_session = Some(id.clone());
            id
        });
        let mut attempt = recording::RecordingAttempt::new(
            attempt_id.clone(),
            session_id,
            room_id,
            seq,
            trigger,
            recording::EngineKind::from(engine),
            started_at,
        );
        attempt.requested_engine = Some(recording::EngineKind::from(requested_engine));
        attempt.fallback_reason = fallback_reason;
        attempt.config = config;
        attempt.mark_running(started_at).map_err(|err| err.to_string())?;
        let mut media = None;
        if let Some(path) = initial_media {
            let relative = path
                .strip_prefix(records_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            media = Some(recording::MediaFile::new(
                media_id.clone(),
                session_id,
                recording::MediaFileOwner::attempt(attempt_id.clone()),
                recording::MediaFileKind::Video,
                path.to_string_lossy().into_owned(),
                relative,
                started_at,
            ));
        }
        session.attempts.push(attempt_id.clone());
        if media.is_some() {
            session.media_files.push(media_id.clone());
            attempt.media_files.push(media_id.clone());
        }
        next.sessions.push(session);
        next.attempts.push(attempt);
        if let Some(media) = media {
            next.media_files.push(media);
        }
        next.prune_finished_sessions(recording::store::FINISHED_SESSION_HISTORY_LIMIT);
        next.save(&self.inner.data_dir).map_err(|err| err.to_string())?;
        *store = next;
        drop(guard);
        if let (Some(content), Some(danmaku_session_id)) = (danmaku_content, danmaku_session_id) {
            crate::danmaku_binding::start_session(
                &self.inner,
                session_id,
                &danmaku_session_id,
                room_id,
                content,
                danmaku_lease,
            );
        }
        // H4: Off/single-file attempts own an eager video media row from the
        // start. Bind its XML at attempt start too, so a room that goes offline,
        // a user stop or a quick engine exit within the first supervisor tick
        // still gets the same-base XML (or a visibly Failed binding for a
        // zero-byte/never-created file). Segmented attempts have no eager row
        // here; their parts bind when observed.
        if !media_id.is_empty() {
            crate::danmaku_binding::open_binding_for_video(
                &self.inner,
                &media_id,
                None,
                recording::DanmakuAnchorQuality::Observed,
            );
        }
        Ok((attempt_id, media_id))
    }

    /// Test helper preserving the pre-snapshot call shape. The attempt is
    /// recorded without a configuration snapshot (old-record behavior).
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn recording_begin_ffmpeg_attempt(
        &self,
        room_id: u32,
        session_id: &str,
        output: &Path,
        initial_media: Option<&Path>,
        records_root: &Path,
        room_name: &str,
        title: &str,
        trigger: recording::AttemptTrigger,
        started_at: chrono::DateTime<chrono::Utc>,
        engine: RecorderEngine,
        requested_engine: RecorderEngine,
        fallback_reason: Option<String>,
    ) -> Result<(String, String), String> {
        self.recording_begin_ffmpeg_attempt_with_config(
            room_id,
            session_id,
            output,
            initial_media,
            records_root,
            room_name,
            title,
            trigger,
            started_at,
            engine,
            requested_engine,
            fallback_reason,
            None,
        )
    }

    /// Begin the one-time FFmpeg fallback attempt inside the existing
    /// LiveSession. The failed preferred attempt stays terminal in history.
    #[allow(clippy::too_many_arguments)]
    fn recording_begin_fallback_attempt(
        &self,
        room_id: u32,
        session_id: &str,
        _output: &Path,
        initial_media: Option<&Path>,
        records_root: &Path,
        room_name: &str,
        title: &str,
        started_at: chrono::DateTime<chrono::Utc>,
        requested_engine: RecorderEngine,
        fallback_reason: String,
        config: Option<recording::AttemptConfigSnapshot>,
    ) -> Result<(String, String), String> {
        let mut guard = lock(&self.inner.recording_store);
        let Some(store) = guard.as_mut() else {
            return Ok((String::new(), String::new()));
        };
        let mut next = store.clone();
        let Some(session_idx) = next
            .sessions
            .iter()
            .position(|session| session.id == session_id && session.room_id == room_id)
        else {
            return Err(format!("直播间 {room_id} 的录制会话 {session_id} 不存在"));
        };
        if next.sessions[session_idx].state.is_terminal() {
            return Err(format!("直播间 {room_id} 的录制会话已结束，不能继续回退"));
        }
        if next.attempts.iter().any(|attempt| attempt.session_id == session_id && !attempt.state.is_terminal()) {
            return Err(format!("直播间 {room_id} 仍有未结束的录制尝试"));
        }
        if next.attempts.iter().any(|attempt| attempt.session_id == session_id && attempt.fallback_reason.is_some()) {
            return Err(format!("直播间 {room_id} 的本次录制会话已使用过 FFmpeg 回退"));
        }
        let attempt_id = uuid::Uuid::new_v4().to_string();
        let media_id = initial_media
            .map(|_| uuid::Uuid::new_v4().to_string())
            .unwrap_or_default();
        let seq = next
            .attempts
            .iter()
            .filter(|attempt| attempt.room_id == room_id)
            .count()
            .saturating_add(1) as u32;
        let mut attempt = recording::RecordingAttempt::new(
            attempt_id.clone(),
            session_id,
            room_id,
            seq,
            recording::AttemptTrigger::Fallback,
            recording::EngineKind::Ffmpeg,
            started_at,
        );
        attempt.requested_engine = Some(recording::EngineKind::from(requested_engine));
        attempt.fallback_reason = Some(fallback_reason);
        attempt.config = config;
        attempt.mark_running(started_at).map_err(|err| err.to_string())?;
        let mut media = None;
        if let Some(path) = initial_media {
            let relative = path
                .strip_prefix(records_root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            media = Some(recording::MediaFile::new(
                media_id.clone(),
                session_id,
                recording::MediaFileOwner::attempt(attempt_id.clone()),
                recording::MediaFileKind::Video,
                path.to_string_lossy().into_owned(),
                relative,
                started_at,
            ));
        }
        {
            let session = &mut next.sessions[session_idx];
            if session.room_name.trim().is_empty() {
                session.room_name = room_name.to_string();
            }
            if session.title.trim().is_empty() {
                session.title = title.to_string();
            }
            session.attempts.push(attempt_id.clone());
            if media.is_some() {
                session.media_files.push(media_id.clone());
                attempt.media_files.push(media_id.clone());
            }
            session.updated_at = started_at;
        }
        next.attempts.push(attempt);
        if let Some(media) = media {
            next.media_files.push(media);
        }
        next.prune_finished_sessions(recording::store::FINISHED_SESSION_HISTORY_LIMIT);
        next.save(&self.inner.data_dir).map_err(|err| err.to_string())?;
        *store = next;
        drop(guard);
        if !media_id.is_empty() {
            // Same as a primary Off attempt: bind the eager single-file row at
            // attempt start so the fallback continuation cannot finish without
            // its XML.
            crate::danmaku_binding::open_binding_for_video(
                &self.inner,
                &media_id,
                None,
                recording::DanmakuAnchorQuality::Observed,
            );
        }
        Ok((attempt_id, media_id))
    }

    /// Record a failed start when no runtime attempt row could be created (for
    /// example the FFmpeg binary is missing too). With an explicit
    /// `session_id` the row is appended to that local chain and the session is
    /// ended. Without one, a fresh isolated session is created: a pre-start
    /// failure must never attach to an arbitrary open session (for example an
    /// external BililiveRecorder WebHook session for the same room).
    #[allow(clippy::too_many_arguments)]
    fn recording_record_failed_attempt(
        &self,
        room_id: u32,
        session_id: Option<&str>,
        engine: RecorderEngine,
        requested_engine: RecorderEngine,
        trigger: recording::AttemptTrigger,
        fallback_reason: Option<String>,
        message: &str,
        config: Option<recording::AttemptConfigSnapshot>,
    ) {
        let stamp = now();
        let info = lock(&self.inner.room_cache).get(&room_id).cloned();
        let managed = lock(&self.inner.ffmpeg_rooms)
            .iter()
            .find(|room| room.room_id == room_id)
            .cloned();
        let room_name = info
            .as_ref()
            .map(|info| info.uname.trim().to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| managed.as_ref().map(|room| room.name.trim().to_string()).filter(|name| !name.is_empty()))
            .unwrap_or_else(|| format!("直播间 {room_id}"));
        let title = info
            .as_ref()
            .map(|info| info.title.trim().to_string())
            .filter(|title| !title.is_empty())
            .or_else(|| managed.as_ref().map(|room| room.title.trim().to_string()).filter(|title| !title.is_empty()))
            .unwrap_or_default();
        // M3: an Ended LiveSession must have its DanmakuSession stopped and its
        // bindings terminal. Stop the session-bound runtime (which closes any
        // pending bindings and marks the DanmakuSession Stopped) BEFORE the
        // transaction that ends the LiveSession. Only do this when this call is
        // actually going to record+end the session (same preconditions as below).
        if let Some(id) = session_id {
            let should_stop = {
                let guard = lock(&self.inner.recording_store);
                guard.as_ref().is_some_and(|store| {
                    let Some(session) = store
                        .sessions
                        .iter()
                        .find(|session| session.id == id && session.room_id == room_id)
                    else {
                        return false;
                    };
                    !session.state.is_terminal()
                        && session.danmaku_session.is_some()
                        && !store.attempts.iter().any(|attempt| {
                            attempt.session_id == id && attempt.fallback_reason.is_some()
                        })
                        && !store.attempts.iter().any(|attempt| {
                            attempt.session_id == id && !attempt.state.is_terminal()
                        })
                })
            };
            if should_stop {
                crate::danmaku_binding::stop_session(
                    &self.inner,
                    id,
                    recording::DanmakuSessionStopReason::SessionEnded,
                );
            }
        }
        let mut guard = lock(&self.inner.recording_store);
        let Some(store) = guard.as_mut() else { return };
        let mut next = store.clone();
        let session_idx = match session_id {
            Some(id) => {
                let Some(index) = next
                    .sessions
                    .iter()
                    .position(|session| session.id == id && session.room_id == room_id)
                else {
                    return;
                };
                if next.sessions[index].state.is_terminal() {
                    return;
                }
                index
            }
            None => {
                let mut session = recording::LiveSession::start(
                    uuid::Uuid::new_v4().to_string(),
                    room_id,
                    stamp,
                );
                session.room_name = room_name;
                session.title = title;
                next.sessions.push(session);
                next.sessions.len() - 1
            }
        };
        let sid = next.sessions[session_idx].id.clone();
        // Never add a second fallback evidence row to the same session, and
        // never attach a failed start to a session that still has a live attempt.
        if next
            .attempts
            .iter()
            .any(|attempt| attempt.session_id == sid && attempt.fallback_reason.is_some())
        {
            return;
        }
        if next
            .attempts
            .iter()
            .any(|attempt| attempt.session_id == sid && !attempt.state.is_terminal())
        {
            return;
        }
        let attempt_id = uuid::Uuid::new_v4().to_string();
        let seq = next
            .attempts
            .iter()
            .filter(|attempt| attempt.room_id == room_id)
            .count()
            .saturating_add(1) as u32;
        let mut attempt = recording::RecordingAttempt::new(
            attempt_id.clone(),
            sid.clone(),
            room_id,
            seq,
            trigger,
            recording::EngineKind::from(engine),
            stamp,
        );
        attempt.requested_engine = Some(recording::EngineKind::from(requested_engine));
        attempt.fallback_reason = fallback_reason;
        attempt.config = config;
        if let Err(err) = attempt.fail(
            recording::AttemptEndCause::StartFailed,
            recording::AttemptError::new(message, false),
            stamp,
        ) {
            self.inner.note_error(format!("记录回退启动失败尝试失败：{err}"));
            return;
        }
        next.sessions[session_idx].attempts.push(attempt_id);
        next.attempts.push(attempt);
        if !next.sessions[session_idx].state.is_terminal() {
            let _ = next.sessions[session_idx].end(recording::LiveEndReason::Interrupted, stamp);
        }
        next.prune_finished_sessions(recording::store::FINISHED_SESSION_HISTORY_LIMIT);
        if let Err(err) = next.save(&self.inner.data_dir) {
            self.inner.note_error(format!("保存回退启动失败尝试失败：{err}"));
            return;
        }
        *store = next;
        drop(guard);
        lock(&self.inner.fallback_session).finish(&sid);
        self.inner.bump();
    }

    /// End a local session that was left open for a fallback attempt which was
    /// cancelled before it could create its own attempt row (stop/remove/
    /// shutdown during fallback preparation). No fabricated attempt is added.
    fn recording_end_open_session(&self, room_id: u32, session_id: &str) {
        let stamp = now();
        // M3: stop the session-bound danmaku runtime before the LiveSession is
        // saved as Ended so the persisted state satisfies the session-level
        // invariant (Ended LiveSession => Stopped DanmakuSession + terminal
        // bindings).
        let should_stop = {
            let guard = lock(&self.inner.recording_store);
            guard.as_ref().is_some_and(|store| {
                store
                    .sessions
                    .iter()
                    .find(|session| session.id == session_id && session.room_id == room_id)
                    .is_some_and(|session| {
                        !session.state.is_terminal() && session.danmaku_session.is_some()
                    })
            })
        };
        if should_stop {
            crate::danmaku_binding::stop_session(
                &self.inner,
                session_id,
                recording::DanmakuSessionStopReason::SessionEnded,
            );
        }
        let mut guard = lock(&self.inner.recording_store);
        if let Some(store) = guard.as_mut() {
            let mut next = store.clone();
            let mut changed = false;
            if let Some(session) = next
                .sessions
                .iter_mut()
                .find(|session| session.id == session_id && session.room_id == room_id)
            {
                if !session.state.is_terminal() {
                    match session.end(recording::LiveEndReason::Interrupted, stamp) {
                        Ok(()) => {
                            changed = true;
                        }
                        Err(err) => self
                            .inner
                            .note_error(format!("取消回退时无法结束录制会话：{err}")),
                    }
                }
            }
            if changed {
                if let Err(err) = next.save(&self.inner.data_dir) {
                    self.inner
                        .note_error(format!("保存取消回退后的录制会话失败：{err}"));
                } else {
                    *store = next;
                }
            }
        }
        drop(guard);
        lock(&self.inner.fallback_session).finish(session_id);
        self.inner.bump();
    }

    fn recording_mark_ffmpeg_writing(&self, media_id: &str) {
        let error = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return };
            let mut next = store.clone();
            let Some(media) = next.media_files.iter_mut().find(|media| media.id == media_id) else {
                return;
            };
            if media.state != recording::MediaFileState::Opening {
                return;
            }
            if let Err(err) = media.mark_writing() {
                Some(format!("更新录制媒体状态失败：{err}"))
            } else if let Err(err) = next.save(&self.inner.data_dir) {
                Some(format!("保存录制媒体状态失败：{err}"))
            } else {
                *store = next;
                None
            }
        };
        match error {
            Some(err) => self.inner.note_error(err),
            None => {
                // Single-file (Off) rule: the first observed bytes are the
                // segment's open. Open its danmaku binding now so rows before
                // this point are flushed at offset 0 and later rows keep their
                // true receive offset. Segmented attempts have an empty media
                // id here and bind per part in `reconcile_recording_parts`.
                crate::danmaku_binding::open_binding_for_video(
                    &self.inner,
                    media_id,
                    None,
                    recording::DanmakuAnchorQuality::Observed,
                );
            }
        }
    }

    /// Finish the domain entities for an exited/stopped managed process. File
    /// size decides between a completed attempt and a no-media failure.
    /// `end_session` is false only when the caller is about to start an FFmpeg
    /// fallback attempt in the same LiveSession.
    ///
    /// Returns `true` when the attempt (and session, when `end_session`) is
    /// terminal in the persisted store. Returns `false` when the finish could
    /// not complete (for example a terminal XML record is still waiting for a
    /// store write): the attempt is then queued in `pending_finishes` and
    /// retried by the supervisor tick / refresh / start, so it can never wedge
    /// un-finalizable after the runtime left `ffmpeg_active`. Serialized with
    /// supervisor reconcile via `finish_lock`.
    fn recording_finish_ffmpeg_attempt(&self, proc: &FfmpegActive, user_stopped: bool, end_session: bool) -> bool {
        if proc.attempt_id.is_empty() {
            return true;
        }
        let target = PendingFinish {
            room_id: proc.room_id,
            attempt_id: proc.attempt_id.clone(),
            session_id: proc.session_id.clone(),
            user_stopped,
            end_session,
        };
        let ok = {
            let _finish = lock(&self.inner.finish_lock);
            self.finish_attempt_inner(&target)
        };
        if ok {
            lock(&self.inner.pending_finishes)
                .retain(|pending| pending.attempt_id != target.attempt_id);
        } else {
            self.queue_pending_finish(target);
        }
        ok
    }

    /// Retry every queued finish once. Called by the supervisor tick and by
    /// refresh/start; bounded by `MAX_PENDING_FINISHES`.
    fn retry_pending_finishes(&self) {
        let pending = lock(&self.inner.pending_finishes).clone();
        for target in pending {
            let ok = {
                let _finish = lock(&self.inner.finish_lock);
                self.finish_attempt_inner(&target)
            };
            if ok {
                lock(&self.inner.pending_finishes)
                    .retain(|pending| pending.attempt_id != target.attempt_id);
            }
        }
    }

    fn queue_pending_finish(&self, target: PendingFinish) {
        let dropped = {
            let mut pending = lock(&self.inner.pending_finishes);
            if let Some(slot) = pending
                .iter_mut()
                .find(|pending| pending.attempt_id == target.attempt_id)
            {
                *slot = target;
                return;
            }
            let dropped = if pending.len() >= MAX_PENDING_FINISHES {
                Some(pending.remove(0))
            } else {
                None
            };
            pending.push(target);
            dropped
        };
        if let Some(dropped) = dropped {
            self.inner.note_error(format!(
                "待重试的录制收尾队列已满（{MAX_PENDING_FINISHES}），丢弃最早的尝试 {} 的收尾；请检查录制存储写入",
                dropped.attempt_id
            ));
        }
    }

    /// A finish that was queued with `end_session=false` (fallback hand-off)
    /// but whose fallback could not start must end the session once the retry
    /// succeeds; otherwise the open session would block all future attempts.
    fn mark_pending_finish_end_session(&self, attempt_id: &str) {
        if let Some(pending) = lock(&self.inner.pending_finishes)
            .iter_mut()
            .find(|pending| pending.attempt_id == attempt_id)
        {
            pending.end_session = true;
        }
    }

    fn finish_attempt_inner(&self, target: &PendingFinish) -> bool {
        if target.end_session {
            lock(&self.inner.fallback_session).finish(&target.session_id);
            // A pre-start fallback chain ends with the session it started. If
            // that session ends while the room is still live (for example the
            // fallback process exits after producing some media), the next
            // fresh auto attempt is a new fault chain and must not be denied
            // its one fallback because the old room-keyed allowance leaked.
            lock(&self.inner.fallback_pre_start).finish(&format!("room:{}", target.room_id));
        }
        let stamp = now();
        let interrupted = self.inner.shutting_down.load(Ordering::SeqCst);
        let mut problems: Vec<String> = Vec::new();
        let owner = recording::MediaFileOwner::attempt(target.attempt_id.clone());
        // Phase 1: close/fail this attempt's non-terminal *video* media rows
        // from the files that actually exist. Rows whose file is empty/missing
        // fail and never count as valid output. XML (Danmaku) media rows are
        // owned by the binding lifecycle below, not by filesystem probing.
        let closed_videos: Vec<(String, bool)>;
        {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return true };
            let mut next = store.clone();
            for media in next.media_files.iter_mut().filter(|media| {
                media.owner == owner && media.kind == recording::MediaFileKind::Video
            }) {
                if !media.state.is_terminal() {
                    let size = fs::metadata(&media.path)
                        .ok()
                        .filter(|meta| meta.is_file())
                        .map(|meta| meta.len())
                        .unwrap_or(0);
                    if size > 0 {
                        if matches!(
                            media.state,
                            recording::MediaFileState::Opening | recording::MediaFileState::Writing
                        ) {
                            if let Err(err) = media.begin_finalizing() {
                                problems.push(format!("媒体文件无法进入校验阶段：{err}"));
                                continue;
                            }
                        }
                        if media.state == recording::MediaFileState::Finalizing {
                            let duration =
                                (stamp - media.opened_at).num_milliseconds().max(0) as f64 / 1000.0;
                            if let Err(err) = media.close(stamp, size, Some(duration)) {
                                problems.push(format!("媒体文件无法关闭：{err}"));
                            }
                        }
                    } else if let Err(err) = media.fail(stamp, "录制引擎退出时没有生成有效文件") {
                        problems.push(format!("空媒体文件无法标记失败：{err}"));
                    }
                }
            }
            let owned_ids: Vec<String> = next
                .media_files
                .iter()
                .filter(|media| media.owner == owner)
                .map(|media| media.id.clone())
                .collect();
            if let Some(attempt) = next.attempts.iter_mut().find(|attempt| attempt.id == target.attempt_id) {
                for id in owned_ids {
                    if !attempt.media_files.contains(&id) {
                        attempt.media_files.push(id);
                    }
                }
            }
            closed_videos = next
                .media_files
                .iter()
                .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
                .map(|media| {
                    (
                        media.id.clone(),
                        media.state == recording::MediaFileState::Closed && media.size_bytes > 0,
                    )
                })
                .collect();
            if let Err(err) = next.save(&self.inner.data_dir) {
                problems.push(format!("保存录制媒体收尾状态失败：{err}"));
            } else {
                *store = next;
            }
        }
        if !problems.is_empty() {
            self.inner.note_error(format!(
                "更新录制会话 {} 失败：{}",
                target.session_id,
                problems.join("；")
            ));
            return false;
        }
        // Phase 2: completion barrier (R6). Close every accepted video
        // segment's XML binding and wait for its terminal record (Sealed or
        // visibly Failed) before the attempt/session may be finalized complete.
        // Video FileClosed events were already emitted by the caller/reconcile.
        for (video_media_id, accepted) in &closed_videos {
            if *accepted {
                // H4 backfill: a Closed non-empty video row without a binding
                // (for example a single-file attempt finalized before its first
                // tick observed `started_now`) gets its binding here, anchored
                // to the file's creation time / first observation (never the
                // attempt start), and is sealed before the attempt can complete.
                crate::danmaku_binding::open_binding_for_video(
                    &self.inner,
                    video_media_id,
                    None,
                    recording::DanmakuAnchorQuality::Observed,
                );
            }
            crate::danmaku_binding::close_binding_for_video(&self.inner, video_media_id, *accepted);
        }
        crate::danmaku_binding::flush_pending_records(&self.inner);
        // Phase 3: a LiveSession that ends stops its danmaku transport/actor
        // after all segment closes, and checkpoints the DanmakuSession row.
        if target.end_session {
            let reason = if interrupted {
                recording::DanmakuSessionStopReason::Interrupted
            } else {
                recording::DanmakuSessionStopReason::SessionEnded
            };
            crate::danmaku_binding::stop_session(&self.inner, &target.session_id, reason);
        }
        // Terminal XML records drained by the stop path (or still pending) get
        // another apply attempt; anything left non-terminal means the store
        // rejected the save. Do not complete the attempt in that case: queue a
        // retry instead of failing validation forever after the proc is gone.
        crate::danmaku_binding::flush_pending_records(&self.inner);
        // H4 backfill for a retried finish whose runtime is already gone: a
        // Closed non-empty video with no binding can no longer be given one by
        // the actor (open_binding_for_video needs a live runtime), so the
        // attempt would fail `completed_video_without_danmaku_binding` forever
        // with a healthy store. Persist the durable terminal (Failed) binding
        // plus its same-base Failed `.xml` media row, never fabricating a file.
        // Never do this while the session still has a live runtime: that
        // runtime may still seal a real binding normally.
        if !lock(&self.inner.danmaku_runtimes).contains_key(&target.session_id) {
            let missing_videos: Vec<String> = {
                let guard = lock(&self.inner.recording_store);
                guard
                    .as_ref()
                    .map(|store| {
                        store
                            .media_files
                            .iter()
                            .filter(|media| {
                                media.owner == owner
                                    && media.kind == recording::MediaFileKind::Video
                                    && media.state == recording::MediaFileState::Closed
                                    && media.size_bytes > 0
                                    && !store
                                        .danmaku_bindings
                                        .iter()
                                        .any(|binding| binding.video_media_id == media.id)
                            })
                            .map(|media| media.id.clone())
                            .collect()
                    })
                    .unwrap_or_default()
            };
            if !missing_videos.is_empty() {
                let mut guard = lock(&self.inner.recording_store);
                if let Some(store) = guard.as_mut() {
                    let mut next = store.clone();
                    let mut changed = false;
                    for video_media_id in &missing_videos {
                        changed |= next.backfill_failed_binding_for_video(
                            video_media_id,
                            stamp,
                            "收尾时视频缺少弹幕绑定且录制运行环境已结束，已补记失败（未生成 XML）",
                        );
                    }
                    if changed {
                        if let Err(err) = next.save(&self.inner.data_dir) {
                            self.inner.note_error(format!(
                                "保存弹幕绑定补记失败（尝试 {}）：{err}",
                                target.attempt_id
                            ));
                        } else {
                            *store = next;
                        }
                    }
                }
            }
        }
        let unresolved: Vec<String> = {
            let guard = lock(&self.inner.recording_store);
            guard
                .as_ref()
                .map(|store| {
                    store
                        .danmaku_bindings
                        .iter()
                        .filter(|binding| {
                            binding.attempt_id == target.attempt_id && !binding.state.is_terminal()
                        })
                        .map(|binding| binding.id.clone())
                        .collect()
                })
                .unwrap_or_default()
        };
        // Defensive: a binding with no live runtime and no pending terminal
        // record can never become terminal by itself (for example a record that
        // was dropped by an older build). Fail it visibly instead of retrying
        // forever; a pending record is never overwritten.
        for binding_id in &unresolved {
            let session_has_runtime = {
                let guard = lock(&self.inner.recording_store);
                guard.as_ref().and_then(|store| {
                    store
                        .danmaku_bindings
                        .iter()
                        .find(|binding| &binding.id == binding_id)
                        .map(|binding| binding.session_id.clone())
                })
            };
            if session_has_runtime
                .as_deref()
                .is_some_and(|session_id| {
                    lock(&self.inner.danmaku_runtimes).contains_key(session_id)
                })
            {
                continue;
            }
            crate::danmaku_binding::fail_stalled_binding(
                &self.inner,
                binding_id,
                "恢复收尾时弹幕绑定没有终结记录，按失败处理",
            );
        }
        let still_unresolved = {
            let guard = lock(&self.inner.recording_store);
            guard.as_ref().is_some_and(|store| {
                store.danmaku_bindings.iter().any(|binding| {
                    binding.attempt_id == target.attempt_id && !binding.state.is_terminal()
                })
            })
        };
        if still_unresolved {
            self.inner.note_error(format!(
                "录制尝试 {} 的弹幕终结记录尚未保存，收尾将在存储恢复后重试",
                target.attempt_id
            ));
            return false;
        }
        // Phase 4: finalize attempt + session state using the persisted media.
        let mut guard = lock(&self.inner.recording_store);
        let Some(store) = guard.as_mut() else { return true };
        let mut next = store.clone();
        let valid_count = next
            .media_files
            .iter()
            .filter(|media| {
                media.owner == owner
                    && media.kind == recording::MediaFileKind::Video
                    && media.state == recording::MediaFileState::Closed
                    && media.size_bytes > 0
            })
            .count();
        if let Some(attempt) = next.attempts.iter_mut().find(|attempt| attempt.id == target.attempt_id) {
            let cause = if interrupted {
                recording::AttemptEndCause::Interrupted
            } else if target.user_stopped {
                recording::AttemptEndCause::UserStopped
            } else if valid_count > 0 {
                recording::AttemptEndCause::EngineExited
            } else {
                recording::AttemptEndCause::NoMedia
            };
            let mut run = || -> Result<(), recording::TransitionError> {
                if target.user_stopped && attempt.state == recording::AttemptState::Running {
                    attempt.request_stop()?;
                }
                if matches!(
                    attempt.state,
                    recording::AttemptState::Running | recording::AttemptState::Stopping
                ) {
                    attempt.begin_finalizing(cause, stamp)?;
                }
                if attempt.state == recording::AttemptState::Finalizing {
                    if valid_count > 0 {
                        attempt.complete(valid_count, stamp)?;
                    } else {
                        attempt.fail(
                            cause,
                            recording::AttemptError::new("录制引擎退出时没有生成有效文件", false),
                            stamp,
                        )?;
                    }
                }
                Ok(())
            };
            if let Err(err) = run() {
                problems.push(format!("录制尝试状态无法结束：{err}"));
            }
        } else {
            problems.push("找不到本次尝试记录".into());
        }
        if let Some(session) = next.sessions.iter_mut().find(|session| session.id == target.session_id) {
            if target.end_session {
                if !session.state.is_terminal() {
                    let reason = if interrupted {
                        recording::LiveEndReason::Interrupted
                    } else if target.user_stopped {
                        recording::LiveEndReason::UserStopped
                    } else if valid_count > 0 {
                        recording::LiveEndReason::Offline
                    } else {
                        recording::LiveEndReason::Interrupted
                    };
                    if let Err(err) = session.end(reason, stamp) {
                        problems.push(format!("录制会话无法结束：{err}"));
                    }
                }
            } else if !session.state.is_terminal() {
                // Keep the session live for the fallback attempt in the same chain.
                session.updated_at = stamp;
            }
        } else {
            problems.push("找不到本次录制会话记录".into());
        }
        if problems.is_empty() {
            next.prune_finished_sessions(recording::store::FINISHED_SESSION_HISTORY_LIMIT);
            match next.save(&self.inner.data_dir) {
                Ok(()) => *store = next,
                Err(err) => problems.push(format!("保存录制实体失败：{err}")),
            }
        }
        drop(guard);
        if !problems.is_empty() {
            self.inner.note_error(format!(
                "更新录制会话 {} 失败：{}",
                target.session_id,
                problems.join("；")
            ));
            return false;
        }
        true
    }

    /// Persist expiry of external BililiveRecorder WebHook sessions stuck in
    /// `Ending` after the grace period for late FileClosed events. This runs
    /// regardless of which local recording engine is selected.
    fn recording_expire_external_sessions(&self) -> Result<usize, String> {
        let stamp = now();
        let count = {
            let mut guard = lock(&self.inner.recording_store);
            let Some(store) = guard.as_mut() else { return Ok(0) };
            let mut candidate = store.clone();
            let count = recording::bililive::expire_ending_sessions(
                &mut candidate,
                stamp,
                chrono::Duration::from_std(BILILIVE_END_GRACE)
                    .unwrap_or_else(|_| chrono::Duration::seconds(120)),
            )?;
            if count > 0 {
                candidate.prune_finished_sessions(recording::store::FINISHED_SESSION_HISTORY_LIMIT);
                candidate
                    .save(&self.inner.data_dir)
                    .map_err(|err| format!("保存收尾后的外部录播姬会话失败：{err}"))?;
                *store = candidate;
            }
            count
        };
        if count > 0 {
            self.inner.bump();
        }
        Ok(count)
    }
    fn ffmpeg_add_room(&self, reference: &str, auto_record: bool) -> Result<RecorderRoom, String> {
        let requested_id = parse_room_reference(reference)?;
        let info = self.fetch_room_info_for_add(requested_id).ok();
        // Resolve the canonical room id. A legacy room stored under the typed
        // short id is re-keyed first (unless an active runtime/reservation owns
        // it, in which case the existing short-id row is reused as-is). A
        // brand-new short-id add is stored under its canonical id, and a short
        // id that resolves to an existing canonical room reuses that room.
        let mut room_id = requested_id;
        if let Some(info) = &info {
            let canonical = if info.room_id != 0 { info.room_id } else { requested_id };
            if canonical != requested_id {
                let had_legacy_row = self.room_row_exists(requested_id);
                let rekeyed = if had_legacy_row {
                    let _monitor = lock(&self.inner.monitor_transition_lock);
                    self.rekey_room_locked(requested_id, canonical).unwrap_or_else(|err| {
                        self.inner.note_error(format!(
                            "直播间 {requested_id} 迁移到正式房间号 {canonical} 失败：{err}"
                        ));
                        false
                    })
                } else {
                    false
                };
                room_id = if had_legacy_row && !rekeyed { requested_id } else { canonical };
            }
        }
        if let Some(info) = &info {
            lock(&self.inner.room_cache).insert(room_id, info.clone());
        }
        let existed = {
            let mut rooms = lock(&self.inner.ffmpeg_rooms);
            if let Some(existing) = rooms.iter_mut().find(|r| r.room_id == room_id) {
                if let Some(info) = &info {
                    if !info.uname.trim().is_empty() { existing.name = info.uname.clone(); }
                    if !info.title.trim().is_empty() { existing.title = info.title.clone(); }
                }
                let _ = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms);
                true
            } else {
                rooms.push(FfmpegManagedRoom {
                    room_id, auto_record,
                    name: info.as_ref().map(|i| i.uname.clone()).unwrap_or_default(),
                    title: info.as_ref().map(|i| i.title.clone()).unwrap_or_default(),
                    skip_live: None,
                });
                let _ = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms);
                false
            }
        };
        if existed {
            // Re-adding an existing room applies the dialog's auto-record
            // choice through the same central switch used by the card switch.
            self.recording_update_room_metadata(
                room_id,
                info.as_ref().map(|info| info.uname.as_str()),
                info.as_ref().map(|info| info.title.as_str()),
                info.as_ref().map(|info| info.cover.as_str()),
            );
            self.set_room_auto_record(room_id, auto_record)?;
            // Keep the just-fetched metadata as the display baseline. Turning
            // auto-record on still requires a fresh successful poll before the
            // room can auto-start.
            if let Some(info) = &info {
                lock(&self.inner.room_cache).insert(room_id, info.clone());
            }
        } else {
            self.recording_upsert_room(
                room_id,
                auto_record,
                info.as_ref().map(|info| info.uname.as_str()),
                info.as_ref().map(|info| info.title.as_str()),
                info.as_ref().map(|info| info.cover.as_str()),
            );
        }
        self.clear_pre_start_fallback(room_id);
        let settings = lock(&self.inner.settings).clone();
        if lock(&self.inner.recorder).cached.running {
            if self.room_engine(&settings, room_id) == RecorderEngine::BililiveFlv {
        self.recover_embedded_parts(&settings);
            }
            let _ = self.ffmpeg_tick();
        } else {
            let rooms = lock(&self.inner.ffmpeg_rooms).clone();
            let cache = lock(&self.inner.room_cache).clone();
            let stored_covers: std::collections::HashMap<u32, String> = lock(&self.inner.recording_store)
                .as_ref()
                .map(|store| store.rooms.iter().map(|room| (room.room_id, room.cover.clone())).collect())
                .unwrap_or_default();
            let views: Vec<RecorderRoom> = rooms.iter().map(|room| {
                let info = cache.get(&room.room_id);
                let engine = self.room_engine(&settings, room.room_id);
                let auto_record = self.room_auto_record(room.room_id);
                let mut view = RecorderRoom {
                    id: format!("{}-{}", managed_engine_prefix(engine), room.room_id), room_id: room.room_id,
                    short_id: info.map(|i| i.short_id).unwrap_or(0), uid: info.map(|i| i.uid).unwrap_or(0),
                    group_id: None,
                    name: info.map(|i| i.uname.clone()).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| room.name.clone()),
                    title: info.map(|i| i.title.clone()).filter(|s| !s.trim().is_empty()).unwrap_or_else(|| room.title.clone()),
                    cover: info.map(|i| i.cover.clone()).filter(|s| !s.trim().is_empty())
                        .or_else(|| stored_covers.get(&room.room_id).cloned())
                        .unwrap_or_default(),
                    parent_area_name: None, area_name: None, is_streaming: false,
                    is_recording: false, auto_record,
                };
                recording::project_recorder_room(
                    &mut view,
                    auto_record,
                    info.map(|i| i.live_status).unwrap_or(0),
                );
                view
            }).collect();
            let mut rec = lock(&self.inner.recorder);
            rec.cached.rooms = views;
        }
        self.inner.bump();
        self.recorder_cached().rooms.into_iter().find(|r| r.room_id == room_id).ok_or_else(|| format!("录制引擎未返回直播间 {room_id}"))
    }

    fn ffmpeg_remove_room(&self, room_id: u32) -> Result<(), String> {
        // Visible to any start/fallback preparation before the blocking room
        // removal below; its final commit revalidates room membership.
        self.cancel_start(room_id);
        let removed = {
            let mut rooms = lock(&self.inner.ffmpeg_rooms);
            let before = rooms.len();
            rooms.retain(|r| r.room_id != room_id);
            let removed = rooms.len() != before;
            if removed { let _ = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms); }
            removed
        };
        if !removed { return Err(format!("录制池中没有直播间 {room_id}")); }
        self.clear_pre_start_fallback(room_id);
        self.recording_remove_room(room_id);
        let _ = self.ffmpeg_stop_active(Some(room_id));
        lock(&self.inner.ffmpeg_manual_stop).remove(&room_id);
        lock(&self.inner.room_cache).remove(&room_id);
        lock(&self.inner.room_last_poll).remove(&room_id);
        self.ffmpeg_update_cached();
        self.inner.bump();
        Ok(())
    }

    pub fn add_room(&self, reference: &str, auto_record: bool) -> Result<RecorderRoom, String> {
        self.ffmpeg_add_room(reference, auto_record)
    }

    pub fn remove_room(&self, room_id: u32) -> Result<(), String> {
        self.ffmpeg_remove_room(room_id)
    }

    /// Set the authoritative per-room auto-record switch. Persists the store
    /// and mirror in the same mutation and bumps the revision. Turning it off
    /// cancels pending automatic starts, but never stops an active recording;
    /// the polling cache (including the room's cover) is kept so the card does
    /// not lose its metadata. Turning it on clears the stop barrier and any
    /// current-live skip marker, and arms a fresh-poll gate so the cached
    /// observation cannot auto-start before a successful poll arrives.
    pub fn set_room_auto_record(&self, room_id: u32, auto_record: bool) -> Result<(), String> {
        if !lock(&self.inner.ffmpeg_rooms).iter().any(|r| r.room_id == room_id) {
            return Err(format!("录制池中没有直播间 {room_id}"));
        }
        let _monitor = lock(&self.inner.monitor_transition_lock);
        let previous = self.room_auto_record(room_id);
        if previous != auto_record {
            lock(&self.inner.room_last_poll).remove(&room_id);
        }
        self.persist_room_auto_record_locked(room_id, auto_record)?;
        if auto_record {
            self.clear_pre_start_fallback(room_id);
        }
        self.ffmpeg_update_cached();
        self.refresh_stopped_room_view(room_id);
        self.inner.bump();
        Ok(())
    }

    pub fn refresh_room(&self, room_id: u32) -> Result<(), String> {
        let generation_before_fetch = self.monitor_generation(room_id);
        let info = self.fetch_room_info_for_add(room_id)?;
        // A short-id refresh may reveal the canonical room id of a legacy room.
        // Re-key it (unless an active runtime owns it) and apply the fresh
        // metadata under the canonical id.
        let room_id = {
            let _monitor = lock(&self.inner.monitor_transition_lock);
            let (room_id, rekeyed) = if info.room_id != 0 && info.room_id != room_id && self.room_row_exists(room_id) {
                match self.rekey_room_locked(room_id, info.room_id) {
                    Ok(true) => (info.room_id, true),
                    Ok(false) => (room_id, false),
                    Err(err) => {
                        self.inner.note_error(format!(
                            "直播间 {room_id} 迁移到正式房间号 {} 失败：{err}",
                            info.room_id
                        ));
                        (room_id, false)
                    }
                }
            } else if info.room_id != 0 && info.room_id != room_id {
                (info.room_id, false)
            } else {
                (room_id, false)
            };
            lock(&self.inner.room_cache).insert(room_id, info.clone());
            // A manual refresh is a successful poll too: it satisfies the
            // fresh-poll gate armed by turning auto-record on, as long as no
            // monitor switch mutated the room while the fetch was in flight.
            if !rekeyed && self.monitor_generation(room_id) == generation_before_fetch {
                lock(&self.inner.auto_start_pending_poll).remove(&room_id);
            }
            room_id
        };
        if lock(&self.inner.ffmpeg_rooms).iter().any(|room| room.room_id == room_id) {
            self.recording_update_room_metadata(
                room_id,
                (!info.uname.trim().is_empty()).then_some(info.uname.as_str()),
                (!info.title.trim().is_empty()).then_some(info.title.as_str()),
                (!info.cover.trim().is_empty()).then_some(info.cover.as_str()),
            );
        }
        self.ffmpeg_update_cached();
        self.inner.bump();
        Ok(())
    }

    pub fn start_room_recording(&self, room_id: u32) -> Result<(), String> {
        if !lock(&self.inner.ffmpeg_rooms).iter().any(|r| r.room_id == room_id) {
            return Err(format!("录制池中没有直播间 {room_id}"));
        }
        // A manual start is a fresh user intent: allow one fallback again.
        self.clear_pre_start_fallback(room_id);
        self.ffmpeg_start_recording(room_id, recording::AttemptTrigger::Manual)
    }

    /// Cut the active embedded recording at the next safe point. The engine
    /// closes the current part and opens the next one; the supervisor's normal
    /// part reconciliation emits both parts as their own media rows/events.
    /// FFmpeg and mesio have no live cut command in this product.
    pub fn cut_recording(&self, room_id: u32) -> Result<(), String> {
        let active = lock(&self.inner.ffmpeg_active);
        let Some(proc) = active.get(&room_id) else {
            return Err(format!("直播间 {room_id} 当前没有在录制"));
        };
        if !crate::engine::capabilities(proc.engine).manual_cut {
            return Err(format!(
                "{} 不支持在录制中手动切割；只有内嵌录播姬引擎支持此操作",
                managed_engine_label(proc.engine)
            ));
        }
        let ActiveRuntime::Embedded(recorder) = &proc.runtime else {
            return Err("当前录制运行时不支持手动切割".into());
        };
        if recorder.is_finished() {
            return Err("录制已经结束，无法手动切割".into());
        }
        recorder.cut();
        Ok(())
    }

    pub fn stop_room_recording(&self, room_id: u32) -> Result<(), String> {
        // A start or fallback may be in flight with no active runtime yet. Its
        // reservation is the room's visible slot; cancel it and remember the
        // manual stop so no late commit/spawn can succeed.
        //
        // Install the manual-stop barrier BEFORE waiting for the active runtime
        // to exit. ffmpeg_stop_active may block for seconds while an embedded
        // session drains; without this ordering the background tick could pass
        // its "not manually stopped" check and start a fresh recording during
        // the wait, defeating the user's stop.
        let had_manual_stop = lock(&self.inner.ffmpeg_manual_stop).contains_key(&room_id);
        lock(&self.inner.ffmpeg_manual_stop).insert(room_id, ());
        let cancelled_pending = self.cancel_start(room_id);
        let monitor_generation_before_stop = self.monitor_generation(room_id);
        let auto_record_before_stop = self.room_auto_record(room_id);
        #[cfg(test)]
        if let Some(gate) = lock(&self.inner.test_stop_gate).clone() {
            gate.block();
        }
        let stopped_active = self.ffmpeg_stop_active(Some(room_id));
        if stopped_active == 0 && !cancelled_pending {
            if !had_manual_stop {
                lock(&self.inner.ffmpeg_manual_stop).remove(&room_id);
            }
            return Err(format!("直播间 {room_id} 当前没有在录制"));
        }
        // Stopping never changes the persisted auto-record switch. With
        // auto-record on, persist a marker that skips only this live so the
        // supervisor cannot immediately auto-start the same live again; with
        // auto-record off the stop is purely manual and clears any old marker.
        // Both writes are conditional on the generation observed before the
        // blocking stop: if the user changed the switch meanwhile, that newer
        // intent wins and no stale marker is written. The in-memory stop
        // barrier stays installed until a manual start, a newer live, or a
        // confirmed offline poll clears it.
        let skip_error = {
            let _monitor = lock(&self.inner.monitor_transition_lock);
            if self.monitor_generation(room_id) != monitor_generation_before_stop {
                self.inner.note_error(format!(
                    "直播间 {room_id} 已停止录制；期间自动录制开关已变化，未写入本场跳过状态"
                ));
                None
            } else if auto_record_before_stop && self.room_auto_record(room_id) {
                let live_started_at = lock(&self.inner.room_cache)
                    .get(&room_id)
                    .and_then(|info| info.live_started_at);
                let marker = recording::SkippedLive {
                    live_started_at,
                    skipped_at: now(),
                };
                self.persist_room_skip_live(room_id, Some(marker)).err()
            } else {
                self.persist_room_skip_live(room_id, None).err()
            }
        };
        self.clear_pre_start_fallback(room_id);
        self.ffmpeg_update_cached();
        self.inner.bump();
        if let Some(err) = skip_error {
            return Err(format!(
                "直播间 {room_id} 已停止录制，但保存本场跳过状态失败：{err}"
            ));
        }
        Ok(())
    }

    /// Refresh recorder state and public Bilibili room metadata for every
    /// monitored room. Designed for a background worker, not the render thread.
    pub fn sync_live(&self) -> Result<String, String> {
        let _sync_guard = lock(&self.inner.live_sync_lock);
        self.ffmpeg_tick()?;
        let cached = self.recorder_cached();
        if !cached.running { return Ok("录制引擎尚未就绪".into()); }
        return if let Some(err) = cached.error { Err(err) } else { Ok(format!("已检查 {} 个直播间", cached.rooms.len())) };
    }

    fn notify_live_start(&self, rooms: &[LiveRoomInfo], settings: &Settings) {
        let legacy = settings.notify_webhook_url.trim().to_string();
        let channels = settings.notification_channels.clone();
        for info in rooms {
            let display = if info.uname.trim().is_empty() {
                format!("直播间 {}", info.room_id)
            } else {
                info.uname.trim().to_string()
            };
            let title = format!("{display} 开播了");
            let body = if info.title.trim().is_empty() {
                format!("https://live.bilibili.com/{}", info.room_id)
            } else {
                format!("{}\nhttps://live.bilibili.com/{}", info.title.trim(), info.room_id)
            };
            self.inner.push_notification(&title, &body, "info");
            let has_targets = !legacy.is_empty() || channels.iter().any(|c| c.enabled);
            if has_targets {
                let legacy = legacy.clone();
                let channels = channels.clone();
                let inner = self.inner.clone();
                let title_for_thread = title.clone();
                thread::spawn(move || {
                    if let Err(err) = notifications::send_all(&legacy, &channels, &title, &body) {
                        inner.push_notification("开播通知未送达", &format!("{title_for_thread}：{err}"), "warning");
                        inner.bump();
                    }
                });
            }
        }
    }

    fn notify_recording_event(&self, event: &crate::models::WebhookEvent, settings: &Settings) {
        let room_id = event.room_id;
        let cached = room_id.and_then(|id| lock(&self.inner.room_cache).get(&id).cloned());
        let owner = if !event.room_name.trim().is_empty() {
            event.room_name.trim().to_string()
        } else if let Some(info) = cached.as_ref().filter(|i| !i.uname.trim().is_empty()) {
            info.uname.trim().to_string()
        } else if let Some(id) = room_id {
            format!("直播间 {id}")
        } else {
            "直播录制".to_string()
        };
        let title_text = if !event.title.trim().is_empty() {
            event.title.trim().to_string()
        } else {
            cached.as_ref().map(|i| i.title.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_default()
        };
        let (title, action) = match event.event_type.as_str() {
            "SessionStarted" => (format!("{owner} 开始录制"), "录制已开始"),
            _ => (format!("{owner} 录制文件已完成"), "录制文件已关闭"),
        };
        let mut body = action.to_string();
        if !title_text.is_empty() { body.push_str(&format!("\n直播标题：{title_text}")); }
        if let Some(path) = event.relative_path.as_deref().filter(|s| !s.trim().is_empty()) { body.push_str(&format!("\n文件：{path}")); }
        if let Some(size) = event.file_size { body.push_str(&format!("\n大小：{size} 字节")); }
        self.inner.push_notification(&title, &body, "info");
        let legacy = settings.notify_webhook_url.trim().to_string();
        let channels = settings.notification_channels.clone();
        if !legacy.is_empty() || channels.iter().any(|c| c.enabled) {
            let inner = self.inner.clone();
            thread::spawn(move || {
                if let Err(err) = notifications::send_all(&legacy, &channels, &title, &body) {
                    inner.push_notification("录制通知未送达", &format!("{title}：{err}"), "warning");
                    inner.bump();
                }
            });
        }
    }

    fn notify_new_subscription_items(&self, name: &str, items: &[crate::subscription::ArchiveItem], settings: &Settings) {
        if items.is_empty() {
            return;
        }
        let (title, body) = subscription_notification_text(name, items);
        self.inner.push_notification(&title, &body, "info");
        let legacy = settings.notify_webhook_url.trim().to_string();
        let channels = settings.notification_channels.clone();
        if !legacy.is_empty() || channels.iter().any(|c| c.enabled) {
            let inner = self.inner.clone();
            let title_for_thread = title.clone();
            thread::spawn(move || {
                if let Err(err) = notifications::send_all(&legacy, &channels, &title, &body) {
                    inner.push_notification("订阅新稿通知未送达", &format!("{title_for_thread}：{err}"), "warning");
                    inner.bump();
                }
            });
        }
    }

    // ----- automation rules and inbox -----

    pub fn save_rule(&self, mut rule: AutomationRule) -> Result<AutomationRule, String> {
        if let RuleAction::Upload { account, account_id, .. } = &mut rule.action {
            self.inner.normalize_account_ref(account_id, account, false)?;
        }
        validate_rule(&rule)?;
        if rule.name.trim().is_empty() {
            rule.name = "未命名规则".into();
        }
        let mut store = lock(&self.inner.automation);
        if rule.id.trim().is_empty() {
            rule.id = uuid::Uuid::new_v4().to_string();
            rule.created_at = now();
            store.rules.push(rule.clone());
        } else if let Some(existing) = store.rules.iter_mut().find(|r| r.id == rule.id) {
            rule.created_at = existing.created_at;
            *existing = rule.clone();
        } else {
            store.rules.push(rule.clone());
        }
        self.inner.persist_automation(&store)?;
        drop(store);
        self.inner.bump();
        Ok(rule)
    }

    pub fn delete_rule(&self, id: &str) -> Result<(), String> {
        let mut store = lock(&self.inner.automation);
        let before = store.rules.len();
        store.rules.retain(|r| r.id != id);
        if store.rules.len() == before {
            return Err("规则不存在".into());
        }
        self.inner.persist_automation(&store)?;
        drop(store);
        self.inner.bump();
        Ok(())
    }

    pub fn set_rule_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        let mut store = lock(&self.inner.automation);
        let Some(rule) = store.rules.iter_mut().find(|r| r.id == id) else {
            return Err("规则不存在".into());
        };
        rule.enabled = enabled;
        self.inner.persist_automation(&store)?;
        drop(store);
        self.inner.bump();
        Ok(())
    }

    pub fn mark_notifications_read(&self) {
        let mut inbox = lock(&self.inner.inbox);
        for item in &mut inbox.items {
            item.read = true;
        }
        self.inner.persist_inbox(&inbox);
        drop(inbox);
        self.inner.bump();
    }

    pub fn clear_read_notifications(&self) {
        let mut inbox = lock(&self.inner.inbox);
        inbox.items.retain(|n| !n.read);
        inbox.items.truncate(200);
        self.inner.persist_inbox(&inbox);
        drop(inbox);
        self.inner.bump();
    }

    pub fn clear_automation_runs(&self) {
        let mut store = lock(&self.inner.automation);
        store.runs.clear();
        let _ = self.inner.persist_automation(&store);
        drop(store);
        self.inner.bump();
    }

    // ----- biliup helpers -----

    fn persist_accounts(&self, store: &AccountStore) -> Result<(), String> {
        write_json(&accounts_path(&self.inner.data_dir), store)
            .map_err(|e| format!("保存账户元数据失败：{e}"))
    }

    /// Refresh the redacted managed-account list from biliup. No credentials
    /// are copied into this application; only display metadata and stable IDs
    /// are persisted.
    pub fn refresh_accounts(&self) -> Result<Vec<Account>, String> {
        let refreshed = self.inner.refresh_accounts_from_provider()?;
        let was_blocked = self.inner.legacy_account_block.load(Ordering::SeqCst);
        let (blocked, warnings) = self.migrate_legacy_account_references(None);
        self.inner.legacy_account_block.store(blocked, Ordering::SeqCst);
        if blocked {
            self.inner.queue_paused.store(true, Ordering::SeqCst);
        } else if was_blocked {
            // A refresh resolves startup-blocked legacy work. It must not undo
            // a pause that the user requested independently.
            self.inner.queue_paused.store(false, Ordering::SeqCst);
            self.inner.schedule();
        }
        if !warnings.is_empty() {
            self.inner.note_error(format!("B 站账户升级迁移未完成：{}", warnings.join(" | ")));
        }
        self.inner.bump();
        Ok(refreshed)
    }

    /// Upgrade legacy account references before any queued work starts.
    /// Older records had no account id and used the provider's default when
    /// both account fields were empty. Those records must be migrated to the
    /// legacy default or blocked; they must never turn into explicit anonymous
    /// downloads. New explicit anonymous records carry `anonymous` as their id.
    ///
    /// Returns whether queued work is still blocked and human-readable
    /// warnings. Disabled upload rules/subscriptions stay disabled after an
    /// unresolved upgrade so they cannot consume events while unusable.
    fn migrate_legacy_account_references(&self, provider_error: Option<&str>) -> (bool, Vec<String>) {
        use crate::models::{UploadSpec, DownloadSpec};

        let provider_default = self.inner.legacy_provider_default_account_key();
        let rule_default = self.inner.legacy_rule_default_account_key();
        let account_store_empty = lock(&self.inner.accounts).accounts.is_empty();
        let mut warnings: Vec<String> = Vec::new();
        let mut blocked = false;

        let migrate_spec = |spec: &mut TaskSpec, warnings: &mut Vec<String>, blocked: &mut bool| -> bool {
            let (id_field, key_field) = match spec {
                TaskSpec::Upload(UploadSpec { account_id, account, .. })
                | TaskSpec::Download(DownloadSpec { account_id, account, .. }) => (account_id, account),
                _ => return false,
            };
            if !id_field.trim().is_empty() {
                return false;
            }
            let legacy_blank = key_field.trim().is_empty();
            if legacy_blank {
                if let Some(key) = &provider_default {
                    *key_field = key.clone();
                }
            }
            if legacy_blank && key_field.trim().is_empty() {
                *blocked = true;
                warnings.push(format!(
                    "旧任务未指定账户，且无法确定旧版默认账户{}",
                    provider_error.map(|e| format!("（{e}）")).unwrap_or_default()
                ));
                return false;
            }
            let before = (id_field.clone(), key_field.clone());
            match self.inner.normalize_task_account(spec) {
                Ok(()) => {
                    let (new_id, new_key) = match spec {
                        TaskSpec::Upload(s) => (&s.account_id, &s.account),
                        TaskSpec::Download(s) => (&s.account_id, &s.account),
                        _ => unreachable!(),
                    };
                    (new_id, new_key) != (&before.0, &before.1)
                }
                Err(err) => {
                    // An empty account id must be upgraded before this task can
                    // run. Otherwise an alias-only legacy task could bind to a
                    // replacement account after the pre-run refresh.
                    *blocked = true;
                    warnings.push(format!(
                        "旧任务账户迁移失败：{err}{}",
                        if account_store_empty && provider_error.is_some() {
                            "（账户列表读取失败）"
                        } else {
                            ""
                        }
                    ));
                    false
                }
            }
        };

        let tasks_changed = {
            let mut state = lock(&self.inner.tasks);
            let mut changed = false;
            for task in state.tasks.iter_mut().filter(|task| task.status == TaskStatus::Queued) {
                if migrate_spec(&mut task.spec, &mut warnings, &mut blocked) {
                    changed = true;
                }
                if let Some(next) = task.follow_up.as_deref_mut() {
                    if migrate_spec(next, &mut warnings, &mut blocked) {
                        changed = true;
                    }
                }
            }
            if changed {
                self.inner.persist_tasks(&state.tasks);
            }
            changed
        };
        let _ = tasks_changed;

        let automation_changed = {
            let mut store = lock(&self.inner.automation);
            let mut changed = false;
            for rule in store.rules.iter_mut() {
                let RuleAction::Upload { account, account_id, .. } = &mut rule.action else {
                    continue;
                };
                let before = (account_id.clone(), account.clone());
                if account_id.trim().is_empty() && account.trim().is_empty() {
                    if let Some(key) = &rule_default {
                        *account = key.clone();
                    }
                }
                if account_id.trim().is_empty() || account.trim().is_empty() {
                    if let Some(key) = &rule_default {
                        if account.trim().is_empty() {
                            *account = key.clone();
                        }
                    }
                }
                if account_id.trim().is_empty() && account.trim().is_empty() {
                    if rule.enabled {
                        rule.enabled = false;
                        warnings.push(format!(
                            "规则「{}」没有旧版默认账户，已停用；请编辑规则重新选择上传账户",
                            rule.name
                        ));
                        changed = true;
                    }
                    continue;
                }
                match self.inner.normalize_account_ref(account_id, account, false) {
                    Ok(()) => {
                        if (account_id.clone(), account.clone()) != before {
                            changed = true;
                        }
                    }
                    Err(err) => {
                        if rule.enabled {
                            rule.enabled = false;
                            warnings.push(format!("规则「{}」的上传账户无法解析，已停用：{err}", rule.name));
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let _ = self.inner.persist_automation(&store);
            }
            changed
        };
        let _ = automation_changed;

        let subscriptions_changed = {
            let mut store = lock(&self.inner.subscriptions);
            let mut changed = false;
            for sub in store.subscriptions.iter_mut() {
                let legacy_blank = sub.account.trim().is_empty();
                if legacy_blank && sub.account_id.trim().is_empty() {
                    if let Some(key) = &provider_default {
                        sub.account = key.clone();
                    }
                }
                if legacy_blank
                    && sub.account_id.trim().is_empty()
                    && sub.account.trim().is_empty()
                {
                    if sub.enabled {
                        sub.enabled = false;
                        sub.last_error = Some("升级迁移：旧订阅未指定账户，请编辑订阅重新选择下载账户".into());
                        warnings.push(format!(
                            "订阅「{}」未指定旧版默认账户，已暂停；请编辑订阅重新选择下载账户",
                            sub.name
                        ));
                        changed = true;
                    }
                    continue;
                }
                let before = (sub.account_id.clone(), sub.account.clone());
                match self.inner.normalize_account_ref(&mut sub.account_id, &mut sub.account, true) {
                    Ok(()) => {
                        if (sub.account_id.clone(), sub.account.clone()) != before {
                            changed = true;
                        }
                    }
                    Err(err) => {
                        if sub.enabled {
                            sub.enabled = false;
                            sub.last_error = Some(format!("升级迁移：下载账户无法解析：{err}"));
                            warnings.push(format!("订阅「{}」的下载账户无法解析，已暂停：{err}", sub.name));
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                let _ = self.persist_subscriptions(&store);
            }
            changed
        };
        let _ = subscriptions_changed;
        (blocked, warnings)
    }

    /// Open biliup's interactive QR login in a separate console for a named
    /// account. biliup 1.5.1 has no machine-readable login session API, so the
    /// caller returns to the account page and refreshes after the console ends.
    pub fn launch_account_login(&self, account: &str) -> Result<String, String> {
        let account = biliup::validate_account_name(account)?;
        let _account_op = lock(&self.inner.accounts_op_lock);
        if lock(&self.inner.accounts)
            .accounts
            .iter()
            .any(|existing| existing.backend_key == account)
        {
            return Err(format!("账户别名 {account} 已存在，请换一个别名。"));
        }
        if lock(&self.inner.pending_account_logins).contains(&account) {
            return Err(format!("账户别名 {account} 的登录终端尚未关闭，请先完成或关闭它，再刷新账户。"));
        }
        let binary = self.resolved_tools().biliup()?.to_path_buf();
        let mut child = tools::launch_login_console(&binary, &account)?;
        lock(&self.inner.pending_account_logins).insert(account.clone());
        let inner = self.inner.clone();
        let pending_name = account.clone();
        thread::Builder::new()
            .name("blt-account-login-wait".into())
            .spawn(move || {
                let _ = child.wait();
                lock(&inner.pending_account_logins).remove(&pending_name);
                inner.bump();
            })
            .map_err(|err| format!("无法跟踪登录终端状态：{err}"))?;
        Ok(account)
    }

    /// Delete one account through biliup, then remove its application metadata.
    pub fn delete_account(&self, id: &str) -> Result<(), String> {
        let _account_op = lock(&self.inner.accounts_op_lock);
        let account = lock(&self.inner.accounts)
            .accounts
            .iter()
            .find(|account| account.id == id)
            .cloned()
            .ok_or_else(|| "账户不存在或已被删除".to_string())?;
        let binary = self.resolved_tools().biliup()?.to_path_buf();
        biliup::logout_account(&binary, &account.backend_key)?;
        let mut next = lock(&self.inner.accounts).clone();
        next.accounts.retain(|item| item.id != id);
        // The provider logout already succeeded. Never keep advertising the
        // old account as usable just because writing our metadata mirror
        // failed; queued tasks must stop resolving to credentials that no
        // longer exist.
        *lock(&self.inner.accounts) = next.clone();
        self.inner.bump();
        if let Err(err) = self.persist_accounts(&next) {
            return Err(format!(
                "B 站凭据已从 biliup 移除，但保存本地账户列表失败：{err}。请刷新账户页确认结果。"
            ));
        }
        Ok(())
    }

    pub fn preflight_upload(&self, spec: &UploadSpec) -> Result<String, String> {
        let mut resolved = spec.clone();
        self.inner
            .normalize_account_ref(&mut resolved.account_id, &mut resolved.account, false)?;
        let binary = self.resolved_tools().biliup()?.to_path_buf();
        crate::tasks::preflight_upload(&binary, &resolved)
    }

    /// Send a test notification to the saved legacy webhook (if any) and the
    /// supplied draft channels. Returns how many destinations were attempted.
    pub fn test_notifications(&self, legacy_webhook: &str, channels: &[NotificationChannel]) -> Result<usize, String> {
        let count = notifications::send_all(
            legacy_webhook,
            channels,
            "BiliLiveLoom 测试通知",
            "如果你看到这条消息，说明通知渠道配置可用。",
        )?;
        if count == 0 {
            Err("没有启用任何通知渠道；请添加并启用一个渠道，或填写旧版出站 WebHook URL".into())
        } else {
            Ok(count)
        }
    }

    /// Render a single preview frame to a PNG under the app data directory via
    /// the same DanmakuFactory/FFmpeg/libass path as final burn-in. Never writes
    /// or replaces the output video.
    pub fn render_preview(&self, spec: &PreviewSpec) -> Result<String, String> {
        let settings = lock(&self.inner.settings).clone();
        crate::preview::render_preview(&self.inner.data_dir, &settings, spec)
    }

    // ----- Bilibili series/season subscriptions -----

    fn persist_subscriptions(&self, store: &SubscriptionStore) -> Result<(), String> {
        match write_json(&subscriptions_path(&self.inner.data_dir), store) {
            Ok(()) => Ok(()),
            Err(err) => {
                let message = format!("保存订阅失败：{err}");
                *lock(&self.inner.state_error) = Some(message.clone());
                Err(message)
            }
        }
    }

    /// Validate a Bilibili series/season URL against its public metadata and
    /// persist a subscription. The first `check_subscription` records only a
    /// baseline; later scans enqueue new BVIDs as biliup download tasks.
    pub fn add_subscription(
        &self,
        url: &str,
        quality: &str,
        download_dir: &str,
        account_id: &str,
    ) -> Result<Subscription, String> {
        let (kind, mid, sub_id) = crate::subscription::parse_subscription_url(url)?;
        let mut account_id = account_id.trim().to_string();
        let mut account = String::new();
        self.inner.normalize_account_ref(&mut account_id, &mut account, true)?;
        let quality = quality.trim().to_ascii_lowercase();
        if !["best", "highest", "4k", "1080p", "720p", "480p", "360p", "audio"].contains(&quality.as_str()) {
            return Err("订阅清晰度只支持 best、4k、1080p、720p、480p、360p 或 audio".into());
        }
        let name = crate::subscription::fetch_subscription_metadata(&kind, mid, sub_id)?;
        let settings = lock(&self.inner.settings).clone();
        let base = if download_dir.trim().is_empty() {
            settings.downloads_dir.clone()
        } else {
            download_dir.trim().to_string()
        };
        ensure_dir(Path::new(&base)).map_err(|e| format!("无法创建订阅下载目录 {base}：{e}"))?;
        let mut store = lock(&self.inner.subscriptions);
        if store.subscriptions.iter().any(|s| s.kind == kind && s.mid == mid && s.sub_id == sub_id) {
            return Err("已经订阅过这个合集/系列".into());
        }
        let sub = Subscription {
            id: uuid::Uuid::new_v4().to_string(),
            name,
            url: url.trim().to_string(),
            kind,
            mid,
            sub_id,
            quality: if quality == "highest" { "best".into() } else { quality },
            account,
            account_id,
            download_dir: base,
            enabled: true,
            baseline_done: false,
            seen: Vec::new(),
            last_checked: None,
            last_error: None,
            last_found: 0,
            created_at: now(),
        };
        store.subscriptions.push(sub.clone());
        let _ = self.persist_subscriptions(&store);
        drop(store);
        self.inner.bump();
        Ok(sub)
    }

    pub fn remove_subscription(&self, id: &str) -> Result<(), String> {
        let mut store = lock(&self.inner.subscriptions);
        let before = store.subscriptions.len();
        store.subscriptions.retain(|s| s.id != id);
        if store.subscriptions.len() == before {
            return Err("订阅不存在".into());
        }
        let _ = self.persist_subscriptions(&store);
        drop(store);
        self.inner.bump();
        Ok(())
    }

    pub fn set_subscription_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        let mut store = lock(&self.inner.subscriptions);
        let sub = store
            .subscriptions
            .iter_mut()
            .find(|s| s.id == id)
            .ok_or_else(|| "订阅不存在".to_string())?;
        sub.enabled = enabled;
        let _ = self.persist_subscriptions(&store);
        drop(store);
        self.inner.bump();
        Ok(())
    }

    pub fn set_subscription_options(
        &self,
        id: &str,
        quality: &str,
        download_dir: &str,
        account_id: &str,
    ) -> Result<(), String> {
        let quality = quality.trim().to_ascii_lowercase();
        let mut account_id = account_id.trim().to_string();
        let mut account = String::new();
        self.inner.normalize_account_ref(&mut account_id, &mut account, true)?;
        if !["best", "highest", "4k", "1080p", "720p", "480p", "360p", "audio"].contains(&quality.as_str()) {
            return Err("订阅清晰度不受支持".into());
        }
        if download_dir.trim().is_empty() {
            return Err("订阅下载目录不能为空".into());
        }
        let mut store = lock(&self.inner.subscriptions);
        if !store.subscriptions.iter().any(|s| s.id == id) {
            return Err("订阅不存在".into());
        }
        // Validate the target exists before creating a directory on disk.
        ensure_dir(Path::new(download_dir.trim()))
            .map_err(|e| format!("无法创建下载目录 {download_dir}：{e}"))?;
        let Some(index) = store.subscriptions.iter().position(|s| s.id == id) else {
            return Err("订阅不存在".into());
        };
        let old_quality = store.subscriptions[index].quality.clone();
        let old_dir = store.subscriptions[index].download_dir.clone();
        let old_account = store.subscriptions[index].account.clone();
        let old_account_id = store.subscriptions[index].account_id.clone();
        store.subscriptions[index].quality = if quality == "highest" { "best".into() } else { quality };
        store.subscriptions[index].download_dir = download_dir.trim().to_string();
        store.subscriptions[index].account = account;
        store.subscriptions[index].account_id = account_id;
        if let Err(err) = self.persist_subscriptions(&store) {
            // Disk write failed: do not leave the in-memory subscription
            // diverged from what the user was told was saved.
            store.subscriptions[index].quality = old_quality;
            store.subscriptions[index].download_dir = old_dir;
            store.subscriptions[index].account = old_account;
            store.subscriptions[index].account_id = old_account_id;
            return Err(err);
        }
        drop(store);
        self.inner.bump();
        Ok(())
    }

    /// Scan one subscription. Baseline scans record the existing BVIDs and do
    /// not download anything. A scan error is persisted on the subscription and
    /// returned as `Ok(SubscriptionCheck { error: Some(..), .. })`; only a
    /// missing/deleted subscription is an `Err`.
    pub fn check_subscription(&self, id: &str) -> Result<SubscriptionCheck, String> {
        let initial = lock(&self.inner.subscriptions)
            .subscriptions
            .iter()
            .find(|s| s.id == id)
            .cloned()
            .ok_or_else(|| "订阅不存在".to_string())?;
        let gates = lock(&self.inner.settings).execution.clone();
        if gates.automation_paused || gates.subscription_auto_paused {
            return Ok(SubscriptionCheck {
                subscription_id: id.to_string(),
                name: initial.name,
                baseline: false,
                listed: 0,
                new_ids: Vec::new(),
                queued_task_ids: Vec::new(),
                error: Some("当前重构阶段已暂停订阅自动处理与自动化动作；订阅与基线数据保留。".into()),
            });
        }
        let account_bound = !(initial.account_id == ANONYMOUS_ACCOUNT_ID
            && initial.account.trim().is_empty());
        if account_bound {
            if let Err(err) = self.inner.refresh_accounts_from_provider() {
                let message = format!("无法验证下载账户身份：{err}");
                let mut store = lock(&self.inner.subscriptions);
                if let Some(sub) = store.subscriptions.iter_mut().find(|s| s.id == id) {
                    sub.last_checked = Some(now());
                    sub.last_error = Some(message.clone());
                    let _ = self.persist_subscriptions(&store);
                }
                drop(store);
                self.inner.bump();
                return Ok(SubscriptionCheck {
                    subscription_id: id.to_string(),
                    name: initial.name,
                    baseline: false,
                    listed: 0,
                    new_ids: Vec::new(),
                    queued_task_ids: Vec::new(),
                    error: Some(message),
                });
            }
        }
        let fetched = crate::subscription::fetch_subscription_archives(
            &initial.kind,
            initial.mid,
            initial.sub_id,
        );
        let archives = match fetched {
            Ok(items) => items,
            Err(err) => {
                let mut store = lock(&self.inner.subscriptions);
                if let Some(sub) = store.subscriptions.iter_mut().find(|s| s.id == id) {
                    sub.last_checked = Some(now());
                    sub.last_error = Some(err.clone());
                    sub.last_found = 0;
                    let _ = self.persist_subscriptions(&store);
                }
                drop(store);
                self.inner.bump();
                return Ok(SubscriptionCheck {
                    subscription_id: id.to_string(),
                    name: initial.name,
                    baseline: false,
                    listed: 0,
                    new_ids: Vec::new(),
                    queued_task_ids: Vec::new(),
                    error: Some(err),
                });
            }
        };

        // Serialise the apply phase against concurrent checks and deletes. The
        // network request above deliberately happens without the lock.
        let mut store = lock(&self.inner.subscriptions);
        let Some(current) = store.subscriptions.iter().find(|s| s.id == id).cloned() else {
            return Err("订阅在检查期间被删除".into());
        };
        if initial.enabled && !current.enabled {
            // The user paused this subscription while its network request was
            // in flight. Do not queue downloads (and do not advance `seen`, so
            // the next check after re-enabling can still pick up these items).
            drop(store);
            return Ok(SubscriptionCheck {
                subscription_id: id.to_string(),
                name: current.name,
                baseline: false,
                listed: 0,
                new_ids: Vec::new(),
                queued_task_ids: Vec::new(),
                error: Some("订阅在检查期间已暂停，本次结果未入队；重新启用后会再次检查。".into()),
            });
        }
        let plan = crate::subscription::plan_archives(&current.seen, current.baseline_done, &archives);
        let mut queued_task_ids: Vec<String> = Vec::new();
        let mut queued_bvids: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();
        let mut resolved_account_id = current.account_id.clone();
        let mut resolved_account = current.account.clone();
        let account_ready = if current.account_id.trim().is_empty() {
            errors.push("订阅未绑定稳定账户 ID；请编辑订阅重新选择下载账户".into());
            false
        } else {
            match self.inner.normalize_account_ref(
                &mut resolved_account_id,
                &mut resolved_account,
                true,
            ) {
            Ok(()) => {
                if resolved_account_id != current.account_id || resolved_account != current.account {
                    if let Some(sub) = store.subscriptions.iter_mut().find(|s| s.id == id) {
                        sub.account_id = resolved_account_id.clone();
                        sub.account = resolved_account.clone();
                    }
                }
                true
            }
                Err(err) => {
                    errors.push(err);
                    false
                }
            }
        };
        if account_ready && !plan.baseline && !plan.new_items.is_empty() {
            let root_target = Path::new(&current.download_dir).join(crate::subscription::safe_folder_name(&current.name));
            match ensure_dir(&root_target) {
                Err(err) => errors.push(format!("无法创建下载目录 {}：{err}", root_target.display())),
                Ok(()) => {
                    for item in &plan.new_items {
                        // One directory per BVID: concurrent download tasks never
                        // share an output directory, so "new files in this dir"
                        // cannot claim another task's in-progress output.
                        let target = root_target.join(&item.bvid);
                        if let Err(err) = ensure_dir(&target) {
                            errors.push(format!("无法创建下载目录 {}：{err}", target.display()));
                            continue;
                        }
                        let spec = TaskSpec::Download(DownloadSpec {
                            url: format!("https://www.bilibili.com/video/{}", item.bvid),
                            output_dir: target.to_string_lossy().into_owned(),
                            account: resolved_account.clone(),
                            account_id: resolved_account_id.clone(),
                            quality: current.quality.clone(),
                            all_pages: true,
                            audio_only: current.quality == "audio",
                            cover_only: false,
                            subtitle_only: false,
                            subtitle_lang: String::new(),
                            pages: String::new(),
                        });
                        let origin = format!("订阅 · {}", current.name);
                        match self.inner.add_task_spec_with_origin(spec, true, Some(origin)) {
                            Ok(task) => {
                                queued_task_ids.push(task.id);
                                queued_bvids.push(item.bvid.clone());
                            }
                            Err(err) => errors.push(format!("{} {}：{err}", item.bvid, item.title)),
                        }
                    }
                }
            }
        }
        // Only mark successfully queued new items as seen, so a failed enqueue
        // (or a crash between enqueue and save) is retried by the next scan.
        let mut seen_next: Vec<String> = current.seen.clone();
        let mut seen_set: std::collections::HashSet<String> = seen_next.iter().cloned().collect();
        for archive in &archives {
            let handled = plan.baseline || queued_bvids.contains(&archive.bvid) || current.seen.contains(&archive.bvid);
            if handled && seen_set.insert(archive.bvid.clone()) {
                seen_next.push(archive.bvid.clone());
            }
        }
        let error_text = if errors.is_empty() { None } else { Some(errors.join("\n")) };
        if let Some(sub) = store.subscriptions.iter_mut().find(|s| s.id == id) {
            sub.baseline_done = true;
            sub.seen = seen_next;
            sub.last_checked = Some(now());
            sub.last_error = error_text.clone();
            sub.last_found = queued_task_ids.len();
        }
        if !queued_task_ids.is_empty() {
            let origin = format!("订阅 · {}", current.name);
            let mut tasks_state = lock(&self.inner.tasks);
            for task in tasks_state.tasks.iter_mut() {
                if queued_task_ids.contains(&task.id) {
                    task.origin = Some(origin.clone());
                }
            }
            self.inner.persist_tasks(&tasks_state.tasks);
        }
        let _ = self.persist_subscriptions(&store);
        drop(store);
        if !queued_bvids.is_empty() {
            let settings = lock(&self.inner.settings).clone();
            if settings.notify_subscription_new {
                // Only items that were actually queued are announced; failed
                // enqueues stay unseen and are retried on the next scan.
                let queued_items: Vec<crate::subscription::ArchiveItem> = plan
                    .new_items
                    .iter()
                    .filter(|item| queued_bvids.contains(&item.bvid))
                    .cloned()
                    .collect();
                self.notify_new_subscription_items(&current.name, &queued_items, &settings);
            }
        }
        self.inner.bump();
        Ok(SubscriptionCheck {
            subscription_id: id.to_string(),
            name: current.name,
            baseline: plan.baseline,
            listed: plan.listed,
            new_ids: queued_bvids,
            queued_task_ids,
            error: error_text,
        })
    }

    /// Check enabled subscriptions that are due under
    /// `settings.subscription_check_minutes` (or every enabled one with `force`).
    pub fn check_due_subscriptions(&self, force: bool) -> Vec<SubscriptionCheck> {
        // Never hold `settings` while acquiring `subscriptions`: the check
        // apply path holds `subscriptions` and enqueues tasks, whose scheduler
        // locks `settings`. Both locks must always be acquired in one order or
        // a concurrent single-check + check-all could deadlock the app.
        let (minutes, check_paused) = {
            let settings = lock(&self.inner.settings);
            (
                settings.subscription_check_minutes,
                settings.execution.subscription_auto_paused || settings.execution.automation_paused,
            )
        };
        if check_paused {
            return Vec::new();
        }
        let subs: Vec<Subscription> = {
            let store = lock(&self.inner.subscriptions);
            store.subscriptions.iter().filter(|s| s.enabled).cloned().collect()
        };
        let now = now();
        let mut out = Vec::new();
        for sub in subs {
            if !force && !crate::subscription::is_due(&sub, minutes, now) {
                continue;
            }
            match self.check_subscription(&sub.id) {
                Ok(check) => out.push(check),
                Err(err) => out.push(SubscriptionCheck {
                    subscription_id: sub.id.clone(),
                    name: sub.name.clone(),
                    baseline: false,
                    listed: 0,
                    new_ids: Vec::new(),
                    queued_task_ids: Vec::new(),
                    error: Some(err),
                }),
            }
        }
        out
    }

    // ----- app lifecycle -----

    pub fn shutdown(&self) {
        // Prevent an in-flight auto-start from reviving the recorder while we
        // are tearing down.
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        // Signal running tasks first so child processes can be terminated while
        // the runtime and taskkill are still available. Wait briefly for workers
        // to mark themselves cancelled and clean partial outputs.
        let tokens: Vec<CancelToken> = lock(&self.inner.running).values().cloned().collect();
        for token in &tokens {
            token.cancel();
        }
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(1200) && !lock(&self.inner.running).is_empty() {
            thread::sleep(Duration::from_millis(40));
        }
        let _ = self.stop_recorder_inner(false, true);
        let _ = self.stop_webhook();
    }
}

/// Rooms that were known in the previous poll (not first-seen) and changed
/// from not-live to live. First observation is deliberately a baseline so
/// starting the app while a stream is already live does not spam a "start".
fn live_start_transitions(
    previous: &HashMap<u32, LiveRoomInfo>,
    current: &HashMap<u32, LiveRoomInfo>,
) -> Vec<LiveRoomInfo> {
    let mut out: Vec<LiveRoomInfo> = current
        .iter()
        .filter_map(|(room_id, info)| {
            let before = previous.get(room_id)?;
            (before.live_status != 1 && info.live_status == 1).then(|| info.clone())
        })
        .collect();
    out.sort_by_key(|info| info.room_id);
    out
}

/// Notification title/body for successfully queued new subscription uploads.
/// Listing is capped so a very large batch cannot make an unbounded message.
fn subscription_notification_text(name: &str, items: &[crate::subscription::ArchiveItem]) -> (String, String) {
    let title = format!("订阅更新 · {name} · {} 个新稿已加入下载", items.len());
    let mut body = String::new();
    for (i, item) in items.iter().take(8).enumerate() {
        if i > 0 {
            body.push('\n');
        }
        let item_title = item.title.trim();
        if item_title.is_empty() {
            body.push_str(&format!("{}. {}", i + 1, item.bvid));
        } else {
            body.push_str(&format!("{}. {}（{}）", i + 1, item_title, item.bvid));
        }
    }
    if items.len() > 8 {
        body.push_str(&format!("\n…另有 {} 个新稿", items.len() - 8));
    }
    (title, body)
}

/// Append one startup diagnostic to the (possibly already populated) note.
fn append_startup_note(slot: &mut Option<String>, note: String) {
    match slot {
        Some(existing) => {
            existing.push_str(" | ");
            existing.push_str(&note);
        }
        None => *slot = Some(note),
    }
}

/// Queue/notification counts plus recording figures derived exclusively from
/// the domain store (sessions, active = non-ended, and video-only bytes and
/// duration). `RecorderCached` is engine runtime state only and never
/// contributes to recording history or statistics.
fn compute_stats(
    tasks: &[TaskSnapshot],
    recording: &recording::RecordingStore,
    inbox: &InboxStore,
) -> DashboardStats {
    let mut stats = DashboardStats::default();
    for task in tasks {
        match task.status {
            TaskStatus::Queued => stats.queued += 1,
            TaskStatus::Running => stats.running += 1,
            TaskStatus::Failed => stats.failed += 1,
            TaskStatus::Succeeded => stats.completed += 1,
            TaskStatus::Cancelled => {}
        }
    }
    let recording_stats = recording::history::dashboard_recording_stats(recording);
    stats.recordings = recording_stats.recordings;
    stats.active_recordings = recording_stats.active_recordings;
    stats.recorded_bytes = recording_stats.recorded_bytes;
    stats.recordings_duration = recording_stats.recordings_duration;
    stats.unread_notifications = inbox.items.iter().filter(|n| !n.read).count();
    stats
}

pub fn validate_rule(rule: &AutomationRule) -> Result<(), String> {
    if rule.name.chars().count() > 60 {
        return Err("规则名称不能超过 60 个字符".into());
    }
    if rule.title_contains.chars().count() > 100 {
        return Err("标题关键词不能超过 100 个字符".into());
    }
    match &rule.action {
        RuleAction::Transcode { encode } => encode.validate()?,
        RuleAction::Burn { danmaku, encode } => {
            danmaku.validate()?;
            encode.validate()?;
        }
        RuleAction::Sync { destination, .. } => {
            if destination.trim().is_empty() {
                return Err("同步动作需要填写目标目录".into());
            }
        }
        RuleAction::Upload {
            title_template,
            tid,
            copyright,
            source,
            account,
            account_id,
            ..
        } => {
            if title_template.chars().count() > 120 {
                return Err("上传标题模板过长".into());
            }
            if *tid == 0 {
                return Err("上传分区不能为 0".into());
            }
            if *copyright != 1 && *copyright != 2 {
                return Err("上传类型只能是自制或转载".into());
            }
            if *copyright == 2 && source.trim().is_empty() {
                return Err("转载上传规则需填写来源".into());
            }
            if account_id.trim().is_empty() {
                if account.trim().is_empty() {
                    return Err("上传动作需要选择 B 站账户".into());
                }
                return Err("上传规则未绑定稳定账户 ID，请重新选择账户".into());
            }
            if account_id.trim() == ANONYMOUS_ACCOUNT_ID {
                return Err("上传动作不能使用匿名下载账户".into());
            }
            if account.trim().is_empty() {
                return Err("上传动作需要选择 B 站账户".into());
            }
        }
        RuleAction::Notify { title_template, body_template } => {
            if title_template.trim().is_empty() && body_template.trim().is_empty() {
                return Err("通知的标题和正文模板不能同时为空".into());
            }
        }
    }
    Ok(())
}

/// Result of pushing one normalized WebHook event through the shared
/// per-event pipeline (blacklist checks happen before this, duplicates and
/// blacklisted records are reported instead of treated as errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WebhookIngestOutcome {
    Accepted,
    Duplicate,
    Blacklisted,
}

impl Inner {
    pub(crate) fn recording_room_overrides(&self, room_id: u32) -> recording::RoomOverrides {
        lock(&self.recording_store)
            .as_ref()
            .and_then(|store| store.rooms.iter().find(|room| room.room_id == room_id))
            .map(|room| room.overrides.clone())
            .unwrap_or_default()
    }

    /// Re-read the provider's redacted account list and update the stable-id
    /// map. Called before account-bound work so an out-of-band login that
    /// replaced a same-name account cannot be used with cached identities.
    pub(crate) fn refresh_accounts_from_provider(&self) -> Result<Vec<Account>, String> {
        let _account_op = lock(&self.accounts_op_lock);
        let binary = tools::resolve(&lock(&self.settings)).biliup()?.to_path_buf();
        let listing = biliup::list_accounts(&binary)?;
        let next = {
            let store = lock(&self.accounts);
            accounts::merge_listed_accounts(
                &store.accounts,
                &listing.items,
                listing.legacy_default_cookie,
                chrono::Utc::now(),
            )
        };
        write_json(&accounts_path(&self.data_dir), &next)
            .map_err(|err| format!("保存账户元数据失败：{err}"))?;
        let accounts = next.accounts.clone();
        *lock(&self.accounts) = next;
        self.bump();
        Ok(accounts)
    }

    /// Provider default used by pre-account-center downloads, downloads tasks
    /// and subscriptions: biliup's active named account. An explicit
    /// settings value was *not* the download default in older releases.
    fn legacy_provider_default_account_key(&self) -> Option<String> {
        let store = lock(&self.accounts);
        store
            .accounts
            .iter()
            .find(|account| account.provider == AccountProvider::Biliup && account.active)
            .map(|account| account.backend_key.clone())
    }

    /// Upload rules used settings.biliup_account first and the provider active
    /// account when it was blank.
    fn legacy_rule_default_account_key(&self) -> Option<String> {
        let explicit = lock(&self.settings).biliup_account.trim().to_string();
        if !explicit.is_empty() {
            return Some(explicit);
        }
        self.legacy_provider_default_account_key()
    }

    pub(crate) fn bump(&self) {
        self.revision.fetch_add(1, Ordering::SeqCst);
        let notifier = lock(&self.notifier).clone();
        if let Some(notify) = notifier {
            notify();
        }
    }

    /// Resolve a stable account-id reference to the provider's backend key.
    /// Legacy records without an id resolve by backend key and can be upgraded
    /// by `normalize_account_ref`. A mismatched pair is corruption, not an
    /// invitation to guess which one was intended.
    fn resolve_account(&self, account_id: &str, backend_key: &str) -> Result<String, String> {
        let account_id = account_id.trim();
        let backend_key = backend_key.trim();
        let store = lock(&self.accounts);
        let item = store.accounts.iter().find(|item| {
            item.provider == AccountProvider::Biliup
                && if account_id.is_empty() {
                    !backend_key.is_empty() && item.backend_key == backend_key
                } else {
                    item.id == account_id
                }
        });
        let Some(item) = item else {
            return Err(if account_id.is_empty() {
                format!("找不到 B 站账户 {backend_key}；请先在账户页刷新账户列表或重新登录。")
            } else {
                "找不到该 B 站账户；它可能已被删除，请在任务中重新选择账户。".into()
            });
        };
        if !account_id.is_empty() && !backend_key.is_empty() && item.backend_key != backend_key {
            return Err("B 站账户引用不一致，请在任务中重新选择账户。".into());
        }
        if !item.is_usable() {
            return Err(format!(
                "B 站账户 {} 当前不可用（{}），请在账户页刷新或重新登录。",
                item.display_name(),
                if item.status.is_empty() { "状态未知" } else { item.status.as_str() }
            ));
        }
        Ok(item.backend_key.clone())
    }

    /// Validate, upgrade and canonicalize an account reference in place.
    /// `account` is always replaced with the resolved provider key so workers
    /// never pass an id or a stale key to biliup.
    fn normalize_account_ref(
        &self,
        account_id: &mut String,
        account: &mut String,
        allow_anonymous: bool,
    ) -> Result<(), String> {
        let id = account_id.trim();
        let key = account.trim();
        if id == ANONYMOUS_ACCOUNT_ID {
            if !key.is_empty() {
                return Err("匿名下载引用不能同时指定 B 站账户。".into());
            }
            if allow_anonymous {
                account_id.clear();
                account_id.push_str(ANONYMOUS_ACCOUNT_ID);
                return Ok(());
            }
            return Err("该操作必须选择 B 站账户，不能使用匿名下载。".into());
        }
        if id.is_empty() && key.is_empty() {
            return Err("旧记录未指定 B 站账户；请重新选择账户（或明确选择匿名下载）。".into());
        }
        let key = self.resolve_account(account_id, account)?;
        if account_id.trim().is_empty() {
            let store = lock(&self.accounts);
            *account_id = store
                .accounts
                .iter()
                .find(|item| item.provider == AccountProvider::Biliup && item.backend_key == key)
                .map(|item| item.id.clone())
                .unwrap_or_default();
        }
        *account_id = account_id.trim().to_string();
        *account = key;
        Ok(())
    }

    fn normalize_task_account(&self, spec: &mut TaskSpec) -> Result<(), String> {
        match spec {
            TaskSpec::Upload(spec) => {
                self.normalize_account_ref(&mut spec.account_id, &mut spec.account, false)
            }
            TaskSpec::Download(spec) => {
                // Empty is an explicit anonymous download. The worker isolates
                // biliup's config directory for it, so it cannot fall back to
                // the provider's active or default account.
                self.normalize_account_ref(&mut spec.account_id, &mut spec.account, true)
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn validate_task_account(&self, spec: &TaskSpec) -> Result<(), String> {
        match spec {
            TaskSpec::Upload(spec) => {
                if spec.account_id.trim().is_empty() {
                    return Err("上传任务未绑定稳定账户 ID；请在任务中重新选择账户。".into());
                }
                let key = self.resolve_account(&spec.account_id, &spec.account)?;
                if spec.account.trim() != key {
                    return Err("B 站账户引用不完整，请在任务中重新选择账户。".into());
                }
                Ok(())
            }
            TaskSpec::Download(spec) => {
                // Empty is an explicit anonymous download. The worker isolates
                // biliup's config directory for it, so it cannot fall back to
                // the provider's active or default account.
                if spec.account_id.trim() == ANONYMOUS_ACCOUNT_ID
                    && spec.account.trim().is_empty()
                {
                    Ok(())
                } else if spec.account_id.trim().is_empty() {
                    Err("下载任务未绑定稳定账户 ID；请重新选择账户或明确选择匿名下载。".into())
                } else {
                    let key = self.resolve_account(&spec.account_id, &spec.account)?;
                    if spec.account.trim() != key {
                        return Err("B 站账户引用不完整，请在任务中重新选择账户。".into());
                    }
                    Ok(())
                }
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn note_error(&self, message: String) {
        *lock(&self.state_error) = Some(message);
        self.bump();
    }

    fn persist_tasks(&self, tasks: &[TaskSnapshot]) {
        if let Err(err) = write_json(&tasks_path(&self.data_dir), &TasksFile { tasks: tasks.to_vec() }) {
            *lock(&self.state_error) = Some(format!("保存任务状态失败：{err}"));
        }
    }

    fn persist_presets(&self, presets: &PresetStore) -> Result<(), String> {
        write_json(&presets_path(&self.data_dir), presets).map_err(|e| format!("保存预设失败：{e}"))
    }

    fn persist_automation(&self, store: &AutomationStore) -> Result<(), String> {
        write_json(&automation_path(&self.data_dir), store).map_err(|e| format!("保存自动化规则失败：{e}"))
    }

    fn persist_inbox(&self, inbox: &InboxStore) {
        if let Err(err) = write_json(&inbox_path(&self.data_dir), inbox) {
            *lock(&self.state_error) = Some(format!("保存通知失败：{err}"));
        }
    }

    // ----- task queue -----

    pub(crate) fn add_task_spec(self: &Arc<Self>, spec: TaskSpec, automated: bool) -> Result<TaskSnapshot, String> {
        self.add_task_spec_with_origin(spec, automated, None)
    }

    /// Add a task whose source must survive scheduling (used for subscription
    /// tasks so the subscription gate can be enforced independently of the
    /// generic automation gate).
    pub(crate) fn add_task_spec_with_origin(
        self: &Arc<Self>,
        spec: TaskSpec,
        automated: bool,
        origin: Option<String>,
    ) -> Result<TaskSnapshot, String> {
        self.add_task_spec_with_follow_up_origin(spec, automated, None, origin)
    }

    pub(crate) fn add_task_spec_with_follow_up(
        self: &Arc<Self>,
        spec: TaskSpec,
        automated: bool,
        follow_up: Option<TaskSpec>,
    ) -> Result<TaskSnapshot, String> {
        self.add_task_spec_with_follow_up_origin(spec, automated, follow_up, None)
    }

    fn add_task_spec_with_follow_up_origin(
        self: &Arc<Self>,
        mut spec: TaskSpec,
        automated: bool,
        mut follow_up: Option<TaskSpec>,
        origin: Option<String>,
    ) -> Result<TaskSnapshot, String> {
        let gates = lock(&self.settings).execution.clone();
        let mut skipped_paused_upload_follow_up = false;
        if gates.upload_paused && matches!(&spec, TaskSpec::Upload(_)) {
            return Err("当前重构阶段已暂停 B 站投稿上传，任务未加入队列；已保存的模板与队列仍保留。".into());
        }
        if gates.upload_paused && follow_up.as_ref().is_some_and(|next| matches!(next, TaskSpec::Upload(_))) {
            // Keep the primary task workable; the paused upload step is simply
            // not attached. The UI also disables "auto upload" while paused.
            follow_up = None;
            skipped_paused_upload_follow_up = true;
        }
        if gates.automation_paused && automated {
            return Err("当前重构阶段已暂停自动化动作执行，任务未加入队列；规则与历史仍保留。".into());
        }
        self.normalize_task_account(&mut spec)?;
        validate_spec(&spec)?;
        validate_io_targets(&spec)?;
        if let Some(next) = &mut follow_up {
            self.normalize_task_account(next)?;
            validate_spec(next)?;
            validate_io_targets(next)?;
        }
        let mut snapshot = TaskSnapshot::new(spec, automated);
        snapshot.origin = origin;
        snapshot.follow_up = follow_up.map(Box::new);
        if skipped_paused_upload_follow_up {
            snapshot.logs.push("[后续任务] B 站投稿上传当前已暂停，自动上传步骤未附加。".into());
        }
        {
            let mut state = lock(&self.tasks);
            // Keep history bounded: drop the oldest terminal tasks when over the cap.
            while state.tasks.len() >= 300 {
                if let Some(pos) = state.tasks.iter().position(|t| t.status.is_terminal()) {
                    state.tasks.remove(pos);
                } else {
                    return Err("任务队列已满（300 个进行中/排队任务），请先处理现有任务".into());
                }
            }
            state.tasks.push(snapshot.clone());
            self.persist_tasks(&state.tasks);
        }
        self.bump();
        self.schedule();
        Ok(snapshot)
    }

    pub(crate) fn schedule(self: &Arc<Self>) {
        let _guard = lock(&self.schedule_lock);
        loop {
            if self.queue_paused.load(Ordering::SeqCst) {
                break;
            }
            let max = lock(&self.settings).max_concurrent.clamp(1, 16);
            let gates = lock(&self.settings).execution.clone();
            let mut blocked_stage_changed = false;
            let chosen = {
                let mut state = lock(&self.tasks);
                if lock(&self.running).len() >= max {
                    None
                } else {
                    let mut picked_index = None;
                    let mut stage_changed = false;
                    for (index, task) in state.tasks.iter_mut().enumerate() {
                        if task.status != TaskStatus::Queued {
                            continue;
                        }
                        if let Some(reason) = task_execution_blocked(&gates, task) {
                            let label = format!("{reason}，等待恢复或用户处理");
                            if task.stage != label {
                                task.stage = label;
                                stage_changed = true;
                            }
                            continue;
                        }
                        picked_index = Some(index);
                        break;
                    }
                    if stage_changed {
                        self.persist_tasks(&state.tasks);
                        blocked_stage_changed = true;
                    }
                    picked_index.map(|idx| {
                        let task = &mut state.tasks[idx];
                        task.status = TaskStatus::Running;
                        task.started_at = Some(now());
                        task.stage = "准备中".into();
                        task.progress = 0.0;
                        let picked = (task.id.clone(), task.spec.clone());
                        self.persist_tasks(&state.tasks);
                        picked
                    })
                }
            };
            if blocked_stage_changed {
                self.bump();
            }
            let Some((id, spec)) = chosen else { break };
            let token = CancelToken::new();
            lock(&self.running).insert(id.clone(), token.clone());
            self.bump();
            let inner = self.clone();
            let worker_id = id.clone();
            let worker_spec = spec.clone();
            let worker_token = token.clone();
            let thread_name = format!("blt-task-{}", &id[..id.len().min(8)]);
            let spawned = thread::Builder::new().name(thread_name).spawn(move || {
                let result = run_task(&inner, &worker_id, &worker_spec, &worker_token);
                finish_task(&inner, &worker_id, result, &worker_token);
            });
            if let Err(err) = spawned {
                let result = TaskRunResult::failed(format!("无法启动任务线程：{err}"));
                finish_task(self, &id, result, &token);
            }
        }
    }

    pub(crate) fn progress_task(&self, id: &str, fraction: f64, stage: &str) {
        let mut should_bump = false;
        {
            let mut state = lock(&self.tasks);
            let Some(task) = state.tasks.iter_mut().find(|t| t.id == id) else { return };
            if task.status != TaskStatus::Running {
                return;
            }
            let old = task.progress;
            let new = if fraction.is_finite() { fraction.clamp(0.0, 1.0) } else { old };
            let stage_changed = task.stage != stage;
            task.progress = new.max(old.min(1.0));
            if stage_changed {
                task.stage = stage.to_string();
            }
            let bucket_changed = ((old * 20.0).floor() as i32) != ((new * 20.0).floor() as i32);
            if stage_changed || bucket_changed {
                self.persist_tasks(&state.tasks);
                should_bump = true;
            }
        }
        if should_bump {
            self.bump();
        }
    }

    pub(crate) fn log_task(&self, id: &str, line: &str) {
        let cleaned = clean_log_line(line);
        if cleaned.is_empty() {
            return;
        }
        {
            let mut state = lock(&self.tasks);
            let Some(task) = state.tasks.iter_mut().find(|t| t.id == id) else { return };
            if task.logs.len() >= 160 {
                task.logs.drain(0..20);
            }
            task.logs.push(cleaned);
        }
        self.bump();
    }

    fn cancel_task(&self, id: &str) -> Result<(), String> {
        let mut queued_cancelled = false;
        let token = {
            let mut state = lock(&self.tasks);
            let task = state
                .tasks
                .iter_mut()
                .find(|t| t.id == id)
                .ok_or_else(|| "任务不存在".to_string())?;
            match task.status {
                TaskStatus::Queued => {
                    task.status = TaskStatus::Cancelled;
                    task.stage = "已取消".into();
                    task.finished_at = Some(now());
                    task.logs.push("[应用] 任务在排队时被取消".into());
                    self.persist_tasks(&state.tasks);
                    queued_cancelled = true;
                    None
                }
                TaskStatus::Running => {
                    task.stage = "正在取消…".into();
                    lock(&self.running).get(id).cloned()
                }
                _ => return Err("任务已经结束，无法取消".into()),
            }
        };
        if let Some(token) = token {
            token.cancel();
        }
        if queued_cancelled {
            self.bump();
        }
        Ok(())
    }

    fn retry_task(self: &Arc<Self>, id: &str) -> Result<TaskSnapshot, String> {
        let (spec, automated, follow_up, origin) = {
            let state = lock(&self.tasks);
            let task = state.tasks.iter().find(|t| t.id == id).ok_or_else(|| "任务不存在".to_string())?;
            if !task.status.is_terminal() {
                return Err("只能重新运行已结束的任务".into());
            }
            (task.spec.clone(), task.automated, task.follow_up.as_deref().cloned(), task.origin.clone())
        };
        // Retrying a task keeps its "on success" follow-up; otherwise a failed
        // burn-in with auto-upload would silently lose its upload step.
        self.add_task_spec_with_follow_up_origin(spec, automated, follow_up, origin)
    }

    fn remove_task(&self, id: &str) -> Result<(), String> {
        let mut state = lock(&self.tasks);
        let Some(pos) = state.tasks.iter().position(|t| t.id == id) else {
            return Err("任务不存在".into());
        };
        if !state.tasks[pos].status.is_terminal() {
            return Err("进行中或排队中的任务不能移除，请先取消".into());
        }
        state.tasks.remove(pos);
        self.persist_tasks(&state.tasks);
        drop(state);
        self.bump();
        Ok(())
    }

    fn move_queued_task(&self, id: &str, up: bool) -> Result<(), String> {
        let mut state = lock(&self.tasks);
        let Some(pos) = state.tasks.iter().position(|t| t.id == id) else {
            return Err("任务不存在".into());
        };
        if state.tasks[pos].status != TaskStatus::Queued {
            return Err("只能调整排队中的任务顺序".into());
        }
        let other = if up {
            state.tasks[..pos].iter().rposition(|t| t.status == TaskStatus::Queued)
        } else {
            state.tasks[pos + 1..]
                .iter()
                .position(|t| t.status == TaskStatus::Queued)
                .map(|i| pos + 1 + i)
        };
        let Some(other) = other else { return Ok(()) };
        state.tasks.swap(pos, other);
        self.persist_tasks(&state.tasks);
        drop(state);
        self.bump();
        Ok(())
    }

    fn clear_finished_tasks(&self) -> Result<usize, String> {
        let mut state = lock(&self.tasks);
        let before = state.tasks.len();
        state.tasks.retain(|t| !t.status.is_terminal());
        let removed = before - state.tasks.len();
        self.persist_tasks(&state.tasks);
        drop(state);
        self.bump();
        Ok(removed)
    }

    // ----- WebHook ingestion -----

    fn ingest_webhook(self: &Arc<Self>, path: &str, payload: serde_json::Value) -> Result<String, String> {
        let settings = lock(&self.settings).clone();
        let records_dir = PathBuf::from(&settings.records_dir);
        let internal_root = (path == "/webhook/internal-ffmpeg")
            .then(|| {
                payload
                    .get("_loomRecordsRoot")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .flatten();
        // A request is normalized into the events it implies. BililiveRecorder,
        // custom, blrec and internal FFmpeg payloads describe one event; DDTV
        // and oneLiveRec only report completed files, so their adapters
        // synthesize a FileOpening + FileClosed pair.
        let batch = if path == CUSTOM_WEBHOOK_PATH {
            WebhookBatch::one(normalize_custom_webhook(payload, &records_dir)?)
        } else if path == BLREC_WEBHOOK_PATH {
            // Do not make public Bili API calls here: ingestion runs on the
            // single WebHook thread and must not block other providers behind
            // a slow/offline metadata lookup. Optional title/uname fields in
            // the payload are preserved; otherwise they stay empty.
            WebhookBatch::one(normalize_blrec_webhook(payload, &records_dir)?)
        } else if path == DDTV_WEBHOOK_PATH {
            normalize_ddtv_webhook(payload, &records_dir)?
        } else if path == ONELIVEREC_WEBHOOK_PATH {
            // Neither completion adapter runs ffprobe, tag metadata lookups,
            // network calls or the reference implementation's long sleeps here.
            normalize_oneliverec_webhook(payload, &records_dir)?
        } else {
            WebhookBatch::one(normalize_webhook(payload)?)
        };
        if batch.events.is_empty() {
            // A valid provider payload that intentionally yields no event
            // (e.g. DDTV StartRecording before a media file exists) is still a
            // 200 with an explicit explanation, never a fabricated file.
            return Ok(batch.notice.unwrap_or_else(|| "事件已接收，但未生成可入库的录制事件".into()));
        }
        let source = crate::webhook::ingest_source(path).unwrap_or(EventSource::External);
        let single = batch.events.len() == 1;
        let mut accepted_kinds: Vec<String> = Vec::new();
        let mut duplicate_kinds: Vec<String> = Vec::new();
        let mut blacklisted_kinds: Vec<String> = Vec::new();
        let (mut accepted, mut duplicates, mut blacklisted) = (0usize, 0usize, 0usize);
        for mut event in batch.events {
            if path == "/webhook/internal-ffmpeg" {
                event.records_root = internal_root.clone();
            }
            let label = event.event_type.clone();
            match self.ingest_normalized_webhook(source, event, &settings, &records_dir) {
                Ok(WebhookIngestOutcome::Accepted) => {
                    accepted += 1;
                    accepted_kinds.push(label);
                }
                Ok(WebhookIngestOutcome::Duplicate) => {
                    duplicates += 1;
                    duplicate_kinds.push(label);
                }
                Ok(WebhookIngestOutcome::Blacklisted) => {
                    blacklisted += 1;
                    blacklisted_kinds.push(label);
                }
                Err(err) => {
                    // Normalization/validation happens before anything is
                    // ingested, so this only triggers if a later pipeline step
                    // becomes fallible. Report what actually stuck in the
                    // ledger; already-accepted events are not rolled back.
                    return Err(format!(
                        "WebHook 事件入库中断（{label}）：已接收 {accepted} 个、重复忽略 {duplicates} 个、黑名单忽略 {blacklisted} 个；失败原因：{err}"
                    ));
                }
            }
        }
        if single {
            // Preserve the exact historical replies for single-event providers.
            if accepted == 1 {
                return Ok("事件已接收".into());
            }
            return Ok(if duplicates == 1 {
                "重复事件，已幂等忽略".to_string()
            } else {
                "命中 WebHook 黑名单，已忽略".to_string()
            });
        }
        let summary = if accepted > 0 {
            let mut message = format!("已接收 {accepted} 个事件（{}）", accepted_kinds.join("、"));
            if duplicates > 0 {
                message.push_str(&format!(
                    "；{duplicates} 个重复事件已幂等忽略（{}）",
                    duplicate_kinds.join("、")
                ));
            }
            if blacklisted > 0 {
                message.push_str(&format!(
                    "；{blacklisted} 个事件命中黑名单已忽略（{}）",
                    blacklisted_kinds.join("、")
                ));
            }
            message
        } else if duplicates > 0 {
            let mut message = format!(
                "重复事件，已幂等忽略（{duplicates} 个：{}）",
                duplicate_kinds.join("、")
            );
            if blacklisted > 0 {
                message.push_str(&format!(
                    "；{blacklisted} 个事件命中黑名单已忽略（{}）",
                    blacklisted_kinds.join("、")
                ));
            }
            message
        } else {
            format!("命中 WebHook 黑名单，已忽略（{blacklisted} 个：{}）", blacklisted_kinds.join("、"))
        };
        Ok(summary)
    }

    /// Push one normalized event through the shared per-event pipeline in
    /// order: blacklist -> idempotency ledger (early seen check) ->
    /// BililiveRecorder domain mapping -> idempotency ledger (locked re-check +
    /// insert + prune + persist) -> recorder notifications -> revision bump ->
    /// EventHub publish.
    ///
    /// The durable ledger keeps metadata only (`source`, `id`, `received_at`,
    /// `event_type`, `room_id`); the full event (including its `raw` payload)
    /// stays in memory for subscribers and is never written by this pipeline.
    /// A ledger persist error is a backend warning: the event is still
    /// accepted in memory and published. A failed BililiveRecorder domain
    /// mapping/save is different: the recording domain is the only history
    /// store for that provider, so the error is returned BEFORE the event is
    /// marked seen. The provider's retry is then processed normally instead of
    /// being swallowed as a duplicate; mapping is idempotent, so a retry after
    /// a failed save cannot duplicate rows. The other providers (DDTV,
    /// oneLiveRec, blrec, custom) never touch the domain store and are
    /// unaffected.
    ///
    /// Automation is an EventHub subscriber (`run_rules_for_event`) and keeps
    /// its own `automation_paused` gate, so DDTV/oneLiveRec events follow the
    /// same gates as blrec/custom events. Each event of a synthesized pair is
    /// processed separately, so each one has its own idempotency check and
    /// publish.
    fn ingest_normalized_webhook(
        self: &Arc<Self>,
        source: EventSource,
        event: WebhookEvent,
        settings: &Settings,
        records_dir: &Path,
    ) -> Result<WebhookIngestOutcome, String> {
        if webhook_room_blacklisted(&settings.webhook_blacklist, event.room_id) {
            return Ok(WebhookIngestOutcome::Blacklisted);
        }
        let source_name = source.as_str();
        if lock(&self.webhook_ledger).is_seen_at(source_name, &event.id, now()) {
            return Ok(WebhookIngestOutcome::Duplicate);
        }
        // External BililiveRecorder is self-scheduling and reports progress
        // through its WebHook endpoints. Always route those events into the
        // unified recording store, regardless of which local recording engine
        // is selected or whether it is running. FFmpeg attempts are recorded by
        // the supervisor directly and must never be fed through this adapter.
        // DDTV/oneLiveRec/blrec/custom stay out of the recorder domain store:
        // it only accepts workspace-relative paths and BililiveRecorder
        // session semantics; those providers use the idempotency ledger +
        // EventHub (and their files never appear in History).
        let bililive_event = source == EventSource::BililiveRecorder;
        if bililive_event {
            let backend = Backend { inner: self.clone() };
            if let Err(err) = backend.recording_expire_external_sessions() {
                self.note_error(err);
            }
            let (changed, domain_error) = {
                let mut guard = lock(&self.recording_store);
                match guard.as_mut() {
                    None => (false, None),
                    Some(store) => {
                        let mut candidate = store.clone();
                        match recording::bililive::apply_live_event_with_records_dir(
                            &mut candidate,
                            &event,
                            now(),
                            Some(records_dir),
                        ) {
                            Ok(outcome) if outcome.changed() => {
                                candidate.prune_finished_sessions(
                                    recording::store::FINISHED_SESSION_HISTORY_LIMIT,
                                );
                                match candidate.save(&self.data_dir) {
                                    Ok(()) => {
                                        *store = candidate;
                                        (true, None)
                                    }
                                    Err(err) => (false, Some(format!("保存录播姬录制领域记录失败：{err}"))),
                                }
                            }
                            Ok(_) => (false, None),
                            Err(err) => (false, Some(format!("录播姬事件映射到录制领域失败：{err}"))),
                        }
                    }
                }
            };
            if changed {
                self.bump();
            }
            if let Some(err) = domain_error {
                // Do not mark this event seen in the idempotency ledger and do
                // not publish it: the recording domain is the only history for
                // BililiveRecorder, so silently accepting would lose the
                // recording forever once the provider stops retrying. Returning
                // the error lets the provider retry; the mapping above is
                // idempotent. (Zero domain changes without a store is not an
                // error: degraded mode keeps the provider working.)
                self.bump();
                return Err(err);
            }
        }
        // Re-check and record acceptance under one lock: the WebHook thread and
        // in-process FFmpeg event emitters can race on the same id. The whole
        // ledger is persisted while the lock is held so a slower writer can
        // never replace a newer snapshot with an older one. Ledger I/O errors
        // never fail or drop the event; the in-memory ledger still dedupes
        // until the next successful save.
        let ledger_persist_error = {
            let mut ledger = lock(&self.webhook_ledger);
            if !ledger.insert(source_name, &event, now()) {
                return Ok(WebhookIngestOutcome::Duplicate);
            }
            ledger
                .save(&self.data_dir)
                .err()
                .map(|err| format!("保存 WebHook 幂等账本失败：{err}"))
        };
        if let Some(err) = ledger_persist_error {
            self.note_error(err);
        }
        let recorder_source = matches!(
            source,
            EventSource::BililiveRecorder | EventSource::FfmpegInternal
        );
        if recorder_source && settings.recorder_notify_start && event.event_type == "SessionStarted" {
            Backend { inner: self.clone() }.notify_recording_event(&event, settings);
        }
        if recorder_source && settings.recorder_notify_end && event.event_type == "FileClosed" {
            Backend { inner: self.clone() }.notify_recording_event(&event, settings);
        }
        self.bump();
        let publish = self.event_hub.publish(&LoomEvent::Recording(RecordingEvent {
            source,
            event: event.clone(),
        }));
        if publish.failed > 0 {
            let detail = publish
                .failures
                .first()
                .map(|message| format!("；首个异常：{message}"))
                .unwrap_or_default();
            self.note_error(format!(
                "事件 {}（{}）分发时有 {} 个订阅者异常（成功 {} / {}），请查看任务与自动化状态{detail}",
                event.id, event.event_type, publish.failed, publish.delivered, publish.attempted,
            ));
        }
        Ok(WebhookIngestOutcome::Accepted)
    }

    fn run_rules_for_event(self: &Arc<Self>, event: &WebhookEvent) {
        if lock(&self.settings).execution.automation_paused {
            // Events stay recorded and WebHooks stay connected; only rule
            // actions/notifications are paused in this stage.
            return;
        }
        let rules = lock(&self.automation).rules.clone();
        if rules.is_empty() {
            return;
        }
        let settings = lock(&self.settings).clone();
        let records_dir = PathBuf::from(&settings.records_dir);
        for rule in rules {
            if !rule_matches(&rule, event) {
                continue;
            }
            let key = format!("{}:{}", rule.id, event.id);
            let first_time = {
                let mut store = lock(&self.automation);
                if store.processed.iter().any(|k| k == &key) {
                    false
                } else {
                    store.processed.push(key.clone());
                    if store.processed.len() > 3000 {
                        let cut = store.processed.len() - 3000;
                        store.processed.drain(0..cut);
                    }
                    let _ = self.persist_automation(&store);
                    true
                }
            };
            if !first_time {
                continue;
            }
            // Keep the claim released if any part of planning/execution
            // panics; the EventHub still reports the failure, but the event is
            // not silently marked as handled.
            let mut claim = AutomationClaim {
                inner: self,
                key: key.clone(),
                committed: false,
            };
            let (status, message, task_id) = match plan_action(&rule, event, &settings, &records_dir) {
                Ok(RuleEffect::Task(spec)) => match self.add_task_spec(spec, true) {
                    Ok(task) => ("success".to_string(), format!("已创建任务：{}", task.title), Some(task.id)),
                    Err(err) => ("failed".to_string(), format!("无法创建任务：{err}"), None),
                },
                Ok(RuleEffect::Notify { title, body }) => {
                    let notification = Notification {
                        id: uuid::Uuid::new_v4().to_string(),
                        title: title.clone(),
                        body: body.clone(),
                        tone: "info".into(),
                        created_at: now(),
                        read: false,
                    };
                    let mut inbox = lock(&self.inbox);
                    inbox.items.push(notification);
                    if inbox.items.len() > 200 {
                        let cut = inbox.items.len() - 200;
                        inbox.items.drain(0..cut);
                    }
                    self.persist_inbox(&inbox);
                    drop(inbox);
                    let legacy = settings.notify_webhook_url.trim().to_string();
                    let channels = settings.notification_channels.clone();
                    let has_targets = !legacy.is_empty() || channels.iter().any(|c| c.enabled);
                    if has_targets {
                        // External delivery can be slow or time out; keep the
                        // WebHook ingestion thread responsive. Failure remains
                        // visible as an inbox warning with the rule title.
                        let inner = self.clone();
                        let title_for_thread = title.clone();
                        thread::spawn(move || {
                            if let Err(err) = notifications::send_all(&legacy, &channels, &title_for_thread, &body) {
                                inner.push_notification(
                                    "自动化通知未送达",
                                    &format!("{title_for_thread}：{err}"),
                                    "warning",
                                );
                                inner.bump();
                            }
                        });
                        ("success".to_string(), format!("通知已写入收件箱：{title}（外部渠道后台发送）"), None)
                    } else {
                        ("success".to_string(), format!("通知已写入收件箱：{title}"), None)
                    }
                }
                Err(err) => ("failed".to_string(), err, None),
            };
            {
                let mut store = lock(&self.automation);
                store.runs.push(RuleRun {
                    id: uuid::Uuid::new_v4().to_string(),
                    rule_id: rule.id.clone(),
                    rule_name: rule.name.clone(),
                    event_id: event.id.clone(),
                    status,
                    message,
                    task_id,
                    created_at: now(),
                });
                if store.runs.len() > 500 {
                    let cut = store.runs.len() - 500;
                    store.runs.drain(0..cut);
                }
                let _ = self.persist_automation(&store);
            }
            claim.committed = true;
            self.bump();
        }
    }

    fn push_notification(&self, title: &str, body: &str, tone: &str) {
        let item = Notification {
            id: uuid::Uuid::new_v4().to_string(),
            title: title.into(),
            body: body.into(),
            tone: tone.into(),
            created_at: now(),
            read: false,
        };
        let mut inbox = lock(&self.inbox);
        inbox.items.push(item);
        if inbox.items.len() > 200 {
            let cut = inbox.items.len() - 200;
            inbox.items.drain(0..cut);
        }
        self.persist_inbox(&inbox);
    }
}

/// Lightweight timer independent of the desktop page/recorder poll cadence.
/// It only settles external BililiveRecorder WebHook sessions left in `Ending`
/// after the grace period for missing FileClosed events, regardless of the
/// selected local engine, then exits promptly on shutdown.
fn spawn_recording_maintenance(weak: std::sync::Weak<Inner>) {
    spawn_recording_maintenance_with_interval(weak, RECORDING_MAINTENANCE_INTERVAL);
}

fn spawn_recording_maintenance_with_interval(
    weak: std::sync::Weak<Inner>,
    interval: Duration,
) {
    let step = interval.min(Duration::from_secs(1)).max(Duration::from_millis(1));
    let _ = thread::Builder::new()
        .name("blt-recording-maintenance".into())
        .spawn(move || loop {
            let Some(inner) = weak.upgrade() else { return };
            if inner.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            {
                let backend = Backend { inner: inner.clone() };
                if let Err(err) = backend.recording_expire_external_sessions() {
                    inner.note_error(err);
                }
            }
            drop(inner);
            let mut slept = Duration::ZERO;
            while slept < interval {
                thread::sleep(step);
                slept += step;
                let Some(inner) = weak.upgrade() else { return };
                if inner.shutting_down.load(Ordering::SeqCst) {
                    return;
                }
            }
        });
}

fn finish_task(inner: &Arc<Inner>, id: &str, result: TaskRunResult, _token: &CancelToken) {
    let finished = {
        let mut state = lock(&inner.tasks);
        let Some(task) = state.tasks.iter_mut().find(|t| t.id == id) else {
            lock(&inner.running).remove(id);
            return;
        };
        if task.status != TaskStatus::Running {
            // Cancelled before it started or already recovered.
            lock(&inner.running).remove(id);
            return;
        }
        task.status = result.status;
        task.finished_at = Some(now());
        task.outputs = result.outputs;
        task.error = result.error.clone();
        task.stage = result.stage.clone();
        if result.status == TaskStatus::Succeeded {
            task.progress = 1.0;
        }
        let final_line = match result.status {
            TaskStatus::Succeeded => format!("[完成] {}", result.stage),
            TaskStatus::Failed => format!("[失败] {}", result.error.clone().unwrap_or_else(|| "未知错误".into())),
            TaskStatus::Cancelled => "[已取消] 任务被用户取消".into(),
            _ => String::new(),
        };
        if task.logs.len() >= 160 {
            task.logs.drain(0..20);
        }
        task.logs.push(final_line);
        let info = (
            task.title.clone(),
            result.status,
            result.error.clone(),
            result.notify,
            task.spec.kind(),
            task.follow_up.clone(),
            task.automated,
        );
        inner.persist_tasks(&state.tasks);
        info
    };
    lock(&inner.running).remove(id);
    inner.bump();

    if finished.3 {
        let (title, status, error, _, kind, _, _) = &finished;
        let settings = lock(&inner.settings).clone();
        let result_selected = match status {
            TaskStatus::Succeeded => settings.notify_task_success,
            TaskStatus::Failed => settings.notify_task_failure,
            TaskStatus::Cancelled => settings.notify_task_cancelled,
            _ => false,
        };
        if settings.notify_task_finished && result_selected && settings.notify_task_kinds.contains(kind) {
            let (nt, body, tone) = match status {
                TaskStatus::Succeeded => ("任务完成".to_string(), title.clone(), "success"),
                TaskStatus::Failed => (
                    "任务失败".to_string(),
                    format!("{title}\n{}", error.clone().unwrap_or_default()),
                    "danger",
                ),
                TaskStatus::Cancelled => ("任务已取消".to_string(), title.clone(), "warning"),
                _ => ("任务状态更新".to_string(), title.clone(), "info"),
            };
            inner.push_notification(&nt, &body, tone);
            let has_target = !settings.notify_webhook_url.trim().is_empty()
                || settings.notification_channels.iter().any(|c| c.enabled);
            if has_target {
                let legacy = settings.notify_webhook_url.trim().to_string();
                let channels = settings.notification_channels.clone();
                let inner_notify = inner.clone();
                // This must be the real task title from `finished`, not the
                // generic notification headline ("任务完成"/"任务失败").
                let task_title = title.clone();
                thread::spawn(move || {
                    // Failures never fail the task, but they must not be silent:
                    // record a warning in the inbox so an unreachable remote
                    // channel is visible without blocking the finished task.
                    if let Err(err) = notifications::send_all(&legacy, &channels, &nt, &body) {
                        inner_notify.push_notification(
                            "外部通知未全部送达",
                            &format!("任务「{task_title}」的结束通知：{err}"),
                            "warning",
                        );
                        inner_notify.bump();
                    }
                });
            }
        }
    }
    if finished.1 == TaskStatus::Succeeded {
        if let Some(next) = finished.5.clone() {
            // The follow-up inherits whether its parent was automation-created;
            // manual burn→upload chains must not be refused merely because
            // generic automation actions are paused (upload has its own gate).
            match inner.add_task_spec(*next, finished.6) {
                Ok(task) => {
                    inner.log_task(id, &format!("[后续任务] 已自动创建：{}", task.title));
                    let state = lock(&inner.tasks);
                    inner.persist_tasks(&state.tasks);
                }
                Err(err) => {
                    inner.log_task(id, &format!("[后续任务] 创建失败：{err}"));
                    let state = lock(&inner.tasks);
                    inner.persist_tasks(&state.tasks);
                }
            }
        }
    }
    inner.schedule();
}

/// Remove ANSI control sequences and collapse overly long tool output.
pub fn clean_log_line(line: &str) -> String {
    let mut out = String::new();
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                while let Some(c) = chars.next() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        if ch == '\r' {
            continue;
        }
        if ch == '\t' {
            out.push_str("  ");
        } else if !ch.is_control() {
            out.push(ch);
        }
    }
    let trimmed = out.trim().to_string();
    if trimmed.chars().count() > 500 {
        let mut short: String = trimmed.chars().take(497).collect();
        short.push_str("...");
        short
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> (Backend, PathBuf) {
        let dir = std::env::temp_dir().join(format!("blt-backend-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let b = Backend::open(&dir).unwrap();
        // Disable auto webhook so tests never bind a shared default port unless asked.
        let mut s = lock(&b.inner.settings).clone();
        s.auto_start_webhook = false;
        // Existing tests exercise the upload/automation/subscription paths;
        // explicit gate tests opt back into the paused defaults.
        s.execution = crate::models::ExecutionGates {
            upload_paused: false,
            automation_paused: false,
            subscription_auto_paused: false,
        };
        b.save_settings(s).unwrap();
        // save_settings may keep server running if it was auto-started; stop it.
        b.stop_webhook();
        (b, dir)
    }

    /// Collect every `RecordingEvent` published through the EventHub. This is
    /// the runtime successor of the removed persisted `live.events` list: the
    /// full event (including `raw`) exists in memory for subscribers, while the
    /// durable ledger keeps only metadata.
    fn capture_events(b: &Backend) -> Arc<Mutex<Vec<crate::events::RecordingEvent>>> {
        let sink: Arc<Mutex<Vec<crate::events::RecordingEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let target = sink.clone();
        b.inner.event_hub.subscribe(move |event| {
            let LoomEvent::Recording(record) = event else {
                return;
            };
            target.lock().unwrap().push(record.clone());
        });
        sink
    }

    fn add_test_account(b: &Backend, name: &str) {
        lock(&b.inner.accounts).accounts.push(Account {
            id: format!("test-{name}"),
            platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup,
            backend_key: name.into(),
            uid: Some(1),
            nickname: name.into(),
            avatar: String::new(),
            status: "valid".into(),
            expires_at: None,
            expires_at_iso: None,
            active: false,
            has_access_token: true,
            last_synced_at: None,
        });
    }

    /// Register a usable biliup-backed Bilibili account with a known UID.
    fn add_danmaku_account(
        b: &Backend,
        id: &str,
        backend_key: &str,
        uid: u64,
        nickname: &str,
    ) {
        lock(&b.inner.accounts).accounts.push(Account {
            id: id.into(),
            platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup,
            backend_key: backend_key.into(),
            uid: Some(uid),
            nickname: nickname.into(),
            avatar: String::new(),
            status: "valid".into(),
            expires_at: None,
            expires_at_iso: None,
            active: false,
            has_access_token: true,
            last_synced_at: None,
        });
    }

    /// Write a throwaway biliup managed-account credential file under
    /// `<config>/accounts/<backend_key>.json` (fixture cookies only).
    fn write_danmaku_account_file(
        config_dir: &Path,
        backend_key: &str,
        uid: u64,
        sessdata: &str,
    ) {
        let accounts = config_dir.join("accounts");
        std::fs::create_dir_all(&accounts).unwrap();
        std::fs::write(
            accounts.join(format!("{backend_key}.json")),
            format!(
                r#"{{
                  "cookie_info": {{"cookies": [
                    {{"name":"SESSDATA","value":"{sessdata}"}},
                    {{"name":"DedeUserID","value":"{uid}"}},
                    {{"name":"bili_jct","value":"FIXTURE_DM_JCT"}}
                  ]}},
                  "sso": [],
                  "token_info": {{"access_token":"FIXTURE_DM_ACCESS","refresh_token":"FIXTURE_DM_REFRESH","mid":{uid}}}
                }}"#
            ),
        )
        .unwrap();
    }

    /// Scoped `BILIUP_CONFIG_DIR` override for the danmaku credential tests.
    /// Restores the previous value on drop. Tests that use it hold
    /// `BILIUP_CONFIG_DIR_ENV_LOCK` for the whole environment window, because
    /// the variable is process-global and the tests run in parallel by default.
    static BILIUP_CONFIG_DIR_ENV_LOCK: Mutex<()> = Mutex::new(());

    struct BiliupConfigDirGuard {
        previous: Option<std::ffi::OsString>,
    }

    impl BiliupConfigDirGuard {
        fn set(path: &Path) -> Self {
            let previous = std::env::var_os("BILIUP_CONFIG_DIR");
            // SAFETY: `BILIUP_CONFIG_DIR` is process-global. Only this test
            // module mutates it; every such test holds
            // BILIUP_CONFIG_DIR_ENV_LOCK for the whole window, and the guard
            // restores the original value on drop.
            unsafe { std::env::set_var("BILIUP_CONFIG_DIR", path) };
            Self { previous }
        }
    }

    impl Drop for BiliupConfigDirGuard {
        fn drop(&mut self) {
            // SAFETY: restores the value saved by `set`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("BILIUP_CONFIG_DIR", value),
                    None => std::env::remove_var("BILIUP_CONFIG_DIR"),
                }
            }
        }
    }

    /// Harmless real Windows executable used as a fake recorder binary in
    /// tests that only need a successful spawn; `where.exe` exits immediately
    /// with an error for our recorder arguments and produces no media.
    fn fake_recorder_binary() -> PathBuf {
        let system_root = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
        let system32 = system_root.join("System32");
        let where_exe = system32.join("where.exe");
        if where_exe.is_file() {
            return where_exe;
        }
        std::env::var_os("COMSPEC")
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .unwrap_or_else(|| system32.join("cmd.exe"))
    }

    fn fake_play_info() -> Value {
        json!({
            "playurl_info": {
                "playurl": {
                    "stream": [{
                        "protocol_name": "http_stream",
                        "format": [{
                            "format_name": "flv",
                            "codec": [{
                                "codec_name": "avc",
                                "current_qn": 10000,
                                "base_url": "/live/fake.flv",
                                "url_info": [{"host": "http://127.0.0.1:1", "extra": ""}]
                            }]
                        }]
                    }]
                }
            }
        })
    }

    fn install_play_info_seam(b: &Backend) {
        *lock(&b.inner.test_play_info) = Some(fake_play_info());
    }

    fn install_play_info_seam_codec(b: &Backend, codec: &str) {
        let mut info = fake_play_info();
        info["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"][0]["codec_name"] =
            json!(codec);
        *lock(&b.inner.test_play_info) = Some(info);
    }

    /// Add a live managed room to a backend's pool and, optionally, give it an
    /// explicit engine override (the global default otherwise applies).
    fn add_live_room(b: &Backend, room_id: u32, engine: Option<RecorderEngine>, auto_record: bool) {
        lock(&b.inner.ffmpeg_rooms).push(FfmpegManagedRoom {
            room_id,
            auto_record,
            name: "主播".into(),
            title: "标题".into(),
            ..Default::default()
        });
        let _ = write_json(
            &ffmpeg_rooms_path(&b.inner.data_dir),
            &lock(&b.inner.ffmpeg_rooms).clone(),
        );
        b.recording_adopt_engine_rooms();
        if let Some(engine) = engine {
            let mut overrides = b.room_overrides(room_id).unwrap_or_default();
            overrides.engine = Some(engine);
            b.set_room_overrides(room_id, overrides).unwrap();
        }
        let mut info = LiveRoomInfo::default();
        info.room_id = room_id;
        info.live_status = 1;
        info.uname = "主播".into();
        info.title = "标题".into();
        lock(&b.inner.room_cache).insert(room_id, info);
    }

    /// Wait until the fake recorder child for `room_id` has exited, so
    /// `ffmpeg_reap_finished` observes a finished process deterministically.
    fn wait_until_child_exited(b: &Backend, room_id: u32) {
        for _ in 0..300 {
            let exited = {
                let mut active = lock(&b.inner.ffmpeg_active);
                active
                    .get_mut(&room_id)
                    .is_some_and(|proc| match &mut proc.runtime {
                        ActiveRuntime::Process(child) => {
                            matches!(child.try_wait(), Ok(Some(_)))
                        }
                        ActiveRuntime::Embedded(recorder) => recorder.is_finished(),
                        ActiveRuntime::Reaped => true,
                    })
            };
            if exited {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("fake recorder child for room {room_id} did not exit");
    }

    /// Wait until the host size splitter attached to `room_id` has applied all
    /// updates (including the fatal error of a recorder that produced no FLV).
    fn wait_until_split_finished(b: &Backend, room_id: u32) {
        for _ in 0..500 {
            let finished = lock(&b.inner.ffmpeg_active)
                .get(&room_id)
                .and_then(|proc| proc.split.as_ref())
                .is_some_and(|split| split.is_finished());
            if finished {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("size splitter for room {room_id} did not finish");
    }

    fn upload_for(account_id: &str, account: &str) -> TaskSpec {
        TaskSpec::Upload(UploadSpec {
            files: vec!["C:/recordings/sample.mp4".into()],
            title: "账户引用测试".into(),
            desc: String::new(),
            tags: "录播".into(),
            tid: 171,
            copyright: 1,
            source: String::new(),
            cover: String::new(),
            account_id: account_id.into(),
            account: account.into(),
            submit: "app".into(),
            dynamic: String::new(),
            no_reprint: false,
            only_self: false,
            dtime: 0,
            append_to: String::new(),
            append_only: false,
            line: String::new(),
            limit: 3,
        })
    }

    fn download_for(account_id: &str, account: &str) -> TaskSpec {
        TaskSpec::Download(DownloadSpec {
            url: "https://www.bilibili.com/video/BV1GJ411x7h7".into(),
            output_dir: "C:/recordings".into(),
            account_id: account_id.into(),
            account: account.into(),
            quality: "best".into(),
            all_pages: false,
            audio_only: false,
            cover_only: false,
            subtitle_only: false,
            subtitle_lang: String::new(),
            pages: String::new(),
        })
    }

    #[test]
    fn account_metadata_is_loaded_into_snapshot_without_credentials() {
        let dir = std::env::temp_dir().join(format!("blt-accounts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        write_json(&settings_path(&dir), &settings).unwrap();
        let store = AccountStore {
            accounts: vec![Account {
                id: "stable-account-id".into(),
                platform: AccountPlatform::Bilibili,
                provider: AccountProvider::Biliup,
                backend_key: "main".into(),
                uid: Some(123),
                nickname: "测试账号".into(),
                avatar: String::new(),
                status: "valid".into(),
                expires_at: Some(1_900_000_000),
                expires_at_iso: Some("2030-01-01T00:00:00Z".into()),
                active: true,
                has_access_token: true,
                last_synced_at: None,
            }],
            legacy_default_cookie: false,
        };
        write_json(&accounts_path(&dir), &store).unwrap();
        let backend = Backend::open(&dir).unwrap();
        let snap = backend.snapshot();
        assert_eq!(snap.accounts.accounts.len(), 1);
        assert_eq!(snap.accounts.accounts[0].id, "stable-account-id");
        assert_eq!(snap.accounts.accounts[0].uid, Some(123));
        let raw = fs::read_to_string(accounts_path(&dir)).unwrap();
        assert!(!raw.contains("SESSDATA"));
        assert!(!raw.contains("bili_jct"));
        assert!(!raw.contains("refresh_token"));
        drop(backend);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_ids_are_canonical_and_legacy_keys_are_upgraded_on_admission() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        b.set_queue_paused(true);
        let task = b.add_task(upload_for("test-main", "")).unwrap();
        let TaskSpec::Upload(stored) = &task.spec else { panic!("upload expected") };
        assert_eq!(stored.account_id, "test-main");
        assert_eq!(stored.account, "main", "the worker must receive the provider key");
        let task = b.add_task(download_for("test-main", "")).unwrap();
        let TaskSpec::Download(stored) = &task.spec else { panic!("download expected") };
        assert_eq!((stored.account_id.as_str(), stored.account.as_str()), ("test-main", "main"));

        let legacy = b.add_task(upload_for("", "main")).unwrap();
        let TaskSpec::Upload(stored) = &legacy.spec else { panic!("upload expected") };
        assert_eq!(stored.account_id, "test-main");
        assert_eq!(stored.account, "main");
        let mismatch = b.add_task(upload_for("test-main", "other")).unwrap_err();
        assert!(mismatch.contains("不一致"), "{mismatch}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleted_and_recreated_same_name_account_does_not_capture_old_tasks() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        b.set_queue_paused(true);
        let old = b.add_task(upload_for("test-main", "main")).unwrap();
        *lock(&b.inner.accounts) = AccountStore::default();
        add_test_account(&b, "main");
        {
            let mut store = lock(&b.inner.accounts);
            store.accounts[0].id = "replacement-id".into();
        }
        let err = b.inner.validate_task_account(&old.spec).unwrap_err();
        assert!(err.contains("已被删除") || err.contains("找不到该"), "{err}");
        assert!(b.add_task(upload_for("test-main", "main")).is_err());
        let current = b
            .add_task(upload_for("replacement-id", "main"))
            .expect("new account reference works");
        let TaskSpec::Upload(stored) = &current.spec else { panic!("upload expected") };
        assert_eq!(stored.account_id, "replacement-id");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_requires_account_but_download_keeps_explicit_anonymous_mode() {
        let (b, dir) = backend();
        b.set_queue_paused(true);
        let err = b.add_task(upload_for("", "")).unwrap_err();
        assert!(err.contains("未指定"), "{err}");
        let unresolved = b.add_task(download_for("", "")).unwrap_err();
        assert!(unresolved.contains("旧记录") || unresolved.contains("未指定"), "{unresolved}");
        let anonymous = b
            .add_task(download_for(ANONYMOUS_ACCOUNT_ID, ""))
            .expect("explicit anonymous download");
        let TaskSpec::Download(stored) = &anonymous.spec else { panic!("download expected") };
        assert_eq!(stored.account_id, ANONYMOUS_ACCOUNT_ID);
        assert!(stored.account.is_empty());
        assert!(b.add_task(download_for("missing-id", "")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rule_upload_uses_account_id_and_persists_the_resolved_provider_key() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        let rule = AutomationRule {
            id: String::new(), name: "账户规则".into(), enabled: true, event_type: "FileClosed".into(),
            room_id: None, title_contains: String::new(), created_at: now(),
            action: RuleAction::Upload {
                title_template: "{title}".into(), tid: 171, tags: "录播".into(), copyright: 1,
                source: String::new(), account: String::new(), account_id: "test-main".into(),
            },
        };
        let saved = b.save_rule(rule).unwrap();
        let RuleAction::Upload { account, account_id, .. } = saved.action else { panic!("upload rule") };
        assert_eq!((account_id.as_str(), account.as_str()), ("test-main", "main"));
        assert!(b.save_rule(AutomationRule {
            id: String::new(), name: "缺少账户".into(), enabled: true, event_type: "FileClosed".into(),
            room_id: None, title_contains: String::new(), created_at: now(),
            action: RuleAction::Upload {
                title_template: "{title}".into(), tid: 171, tags: "录播".into(), copyright: 1,
                source: String::new(), account: String::new(), account_id: String::new(),
            },
        }).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_provider_failures_preserve_metadata_and_missing_biliup_is_reported() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        let mut settings = b.snapshot().settings;
        settings.biliup_path = dir.join("missing-biliup.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        let err = b.refresh_accounts().unwrap_err();
        assert!(err.contains("biliup") || err.contains("找不到"), "{err}");
        assert_eq!(b.snapshot().accounts.accounts.len(), 1);
        let err = b.delete_account("test-main").unwrap_err();
        assert!(err.contains("biliup") || err.contains("找不到"), "{err}");
        assert_eq!(b.snapshot().accounts.accounts.len(), 1);
        assert!(!b.launch_account_login("main").is_ok());
        assert_eq!(b.snapshot().accounts.accounts.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_account_references_upgrade_to_defaults_before_scheduling() {
        let dir = std::env::temp_dir().join(format!("blt-legacy-accounts-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        settings.biliup_account = "main".into();
        write_json(&settings_path(&dir), &settings).unwrap();
        let store = AccountStore {
            accounts: vec![Account {
                id: "stable-main".into(), platform: AccountPlatform::Bilibili,
                provider: AccountProvider::Biliup, backend_key: "main".into(), uid: Some(42),
                nickname: "主播".into(), avatar: String::new(), status: "valid".into(),
                expires_at: None, expires_at_iso: None, active: true, has_access_token: true,
                last_synced_at: None,
            }],
            legacy_default_cookie: false,
        };
        write_json(&accounts_path(&dir), &store).unwrap();
        let mut download = download_for("", "");
        if let TaskSpec::Download(spec) = &mut download { spec.url.clear(); }
        let tasks = vec![
            TaskSnapshot::new(upload_for("", ""), false),
            TaskSnapshot::new(download, false),
        ];
        write_json(&tasks_path(&dir), &TasksFile { tasks }).unwrap();
        let subscriptions = SubscriptionStore {
            subscriptions: vec![Subscription {
                id: "legacy-sub".into(), name: "旧订阅".into(),
                url: "https://space.bilibili.com/1/lists/2?type=series".into(),
                kind: "series".into(), mid: 1, sub_id: 2, quality: "best".into(),
                account: String::new(), account_id: String::new(),
                download_dir: dir.to_string_lossy().into(), enabled: true, baseline_done: true,
                seen: vec!["BVold".into()], last_checked: None, last_error: None, last_found: 0,
                created_at: now(),
            }],
        };
        write_json(&subscriptions_path(&dir), &subscriptions).unwrap();
        let automation = AutomationStore {
            rules: vec![AutomationRule {
                id: "legacy-rule".into(), name: "旧上传规则".into(), enabled: true,
                event_type: "FileClosed".into(), room_id: None, title_contains: String::new(),
                action: RuleAction::Upload {
                    title_template: "{title}".into(), tid: 171, tags: "录播".into(),
                    copyright: 1, source: String::new(), account: String::new(),
                    account_id: String::new(),
                },
                created_at: now(),
            }],
            runs: Vec::new(), processed: Vec::new(),
        };
        write_json(&automation_path(&dir), &automation).unwrap();
        let b = Backend::open(&dir).unwrap();
        assert!(!b.queue_paused(), "migratable legacy work must not stay blocked");
        let snap = b.snapshot();
        for task in &snap.tasks[..2] {
            match &task.spec {
                TaskSpec::Upload(spec) => {
                    assert_eq!((spec.account_id.as_str(), spec.account.as_str()), ("stable-main", "main"));
                }
                TaskSpec::Download(spec) => {
                    assert_eq!((spec.account_id.as_str(), spec.account.as_str()), ("stable-main", "main"));
                }
                _ => panic!("unexpected task"),
            }
        }
        let sub = &snap.subscriptions[0];
        assert_eq!((sub.account_id.as_str(), sub.account.as_str()), ("stable-main", "main"));
        assert!(sub.enabled);
        assert_eq!(sub.seen, vec!["BVold".to_string()]);
        let RuleAction::Upload { account, account_id, .. } = &snap.automation.rules[0].action else { panic!("upload rule") };
        assert_eq!((account_id.as_str(), account.as_str()), ("stable-main", "main"));
        assert!(snap.automation.rules[0].enabled);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unresolved_legacy_work_is_paused_and_not_consumed_when_no_default_exists() {
        let dir = std::env::temp_dir().join(format!("blt-legacy-blocked-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        settings.biliup_account.clear();
        settings.biliup_path = dir.join("missing-biliup.exe").to_string_lossy().into_owned();
        write_json(&settings_path(&dir), &settings).unwrap();
        write_json(&tasks_path(&dir), &TasksFile {
            tasks: vec![TaskSnapshot::new(upload_for("", ""), false)],
        }).unwrap();
        write_json(&subscriptions_path(&dir), &SubscriptionStore {
            subscriptions: vec![Subscription {
                id: "legacy-sub".into(), name: "旧订阅".into(),
                url: "https://space.bilibili.com/1/lists/2?type=series".into(),
                kind: "series".into(), mid: 1, sub_id: 2, quality: "best".into(),
                account: String::new(), account_id: String::new(),
                download_dir: dir.to_string_lossy().into(), enabled: true, baseline_done: true,
                seen: vec!["BVold".into()], last_checked: None, last_error: None, last_found: 0,
                created_at: now(),
            }],
        }).unwrap();
        write_json(&automation_path(&dir), &AutomationStore {
            rules: vec![AutomationRule {
                id: "legacy-rule".into(), name: "旧上传规则".into(), enabled: true,
                event_type: "FileClosed".into(), room_id: None, title_contains: String::new(),
                action: RuleAction::Upload {
                    title_template: "{title}".into(), tid: 171, tags: "录播".into(),
                    copyright: 1, source: String::new(), account: String::new(),
                    account_id: String::new(),
                },
                created_at: now(),
            }],
            runs: Vec::new(), processed: Vec::new(),
        }).unwrap();
        let b = Backend::open(&dir).unwrap();
        assert!(b.queue_paused(), "unresolved legacy queue must wait for account resolution");
        let snap = b.snapshot();
        assert_eq!(snap.tasks[0].status, TaskStatus::Queued);
        let TaskSpec::Upload(spec) = &snap.tasks[0].spec else { panic!("upload task") };
        assert!(spec.account_id.is_empty() && spec.account.is_empty());
        assert!(!snap.automation.rules[0].enabled, "unresolved upload rule must not consume events");
        assert!(!snap.subscriptions[0].enabled, "unresolved legacy subscription must pause");
        assert!(snap.subscriptions[0].last_error.as_deref().unwrap_or("").contains("升级迁移"));
        assert!(snap.automation.processed.is_empty());
        assert!(snap.state_error.as_deref().unwrap_or("").contains("账户"));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_downloads_follow_provider_active_while_rules_follow_settings_default() {
        let dir = std::env::temp_dir().join(format!("blt-legacy-different-defaults-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        settings.biliup_account = "upload-default".into();
        write_json(&settings_path(&dir), &settings).unwrap();
        let mut upload_default = Account {
            id: "id-upload".into(), platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup, backend_key: "upload-default".into(), uid: Some(1),
            nickname: "上传".into(), avatar: String::new(), status: "valid".into(),
            expires_at: None, expires_at_iso: None, active: false, has_access_token: true,
            last_synced_at: None,
        };
        let mut provider_active = upload_default.clone();
        provider_active.id = "id-provider".into();
        provider_active.backend_key = "provider-active".into();
        provider_active.uid = Some(2);
        provider_active.nickname = "下载".into();
        provider_active.active = true;
        upload_default.uid = Some(1);
        write_json(&accounts_path(&dir), &AccountStore {
            accounts: vec![upload_default, provider_active],
            legacy_default_cookie: false,
        }).unwrap();
        let mut download = download_for("", "");
        if let TaskSpec::Download(spec) = &mut download { spec.url.clear(); }
        write_json(&tasks_path(&dir), &TasksFile {
            tasks: vec![
                TaskSnapshot::new(upload_for("", ""), false),
                TaskSnapshot::new(download, false),
            ],
        }).unwrap();
        write_json(&subscriptions_path(&dir), &SubscriptionStore {
            subscriptions: vec![Subscription {
                id: "legacy-sub".into(), name: "旧订阅".into(),
                url: "https://space.bilibili.com/1/lists/2?type=series".into(),
                kind: "series".into(), mid: 1, sub_id: 2, quality: "best".into(),
                account: String::new(), account_id: String::new(),
                download_dir: dir.to_string_lossy().into(), enabled: true, baseline_done: true,
                seen: vec![], last_checked: None, last_error: None, last_found: 0,
                created_at: now(),
            }],
        }).unwrap();
        write_json(&automation_path(&dir), &AutomationStore {
            rules: vec![AutomationRule {
                id: "legacy-rule".into(), name: "旧上传规则".into(), enabled: true,
                event_type: "FileClosed".into(), room_id: None, title_contains: String::new(),
                action: RuleAction::Upload {
                    title_template: "{title}".into(), tid: 171, tags: "录播".into(),
                    copyright: 1, source: String::new(), account: String::new(),
                    account_id: String::new(),
                },
                created_at: now(),
            }],
            runs: Vec::new(), processed: Vec::new(),
        }).unwrap();
        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        for task in &snap.tasks[..2] {
            let (id, key) = match &task.spec {
                TaskSpec::Upload(spec) => (spec.account_id.as_str(), spec.account.as_str()),
                TaskSpec::Download(spec) => (spec.account_id.as_str(), spec.account.as_str()),
                _ => panic!("unexpected task"),
            };
            assert_eq!((id, key), ("id-provider", "provider-active"), "legacy downloads used provider active, not upload settings");
        }
        assert_eq!(snap.subscriptions[0].account_id, "id-provider");
        let RuleAction::Upload { account_id, account, .. } = &snap.automation.rules[0].action else { panic!("upload rule") };
        assert_eq!((account_id.as_str(), account.as_str()), ("id-upload", "upload-default"));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_bound_worker_fails_closed_when_identity_cannot_be_reverified() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        let mut settings = b.snapshot().settings;
        settings.biliup_path = dir.join("missing-biliup.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        let token = CancelToken::new();
        let result = crate::tasks::run_task(
            &b.inner,
            "account-reverify-test",
            &upload_for("test-main", "main"),
            &token,
        );
        assert_eq!(result.status, TaskStatus::Failed);
        let error = result.error.unwrap_or_default();
        assert!(error.contains("无法验证"), "{error}");
        assert!(error.contains("biliup") || error.contains("找不到"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pending_login_alias_rejects_a_second_console_launch() {
        let (b, dir) = backend();
        lock(&b.inner.pending_account_logins).insert("main".into());
        let err = b.launch_account_login("main").unwrap_err();
        assert!(err.contains("尚未关闭"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_overrides_are_validated_persisted_and_exposed_without_touching_other_rooms() {
        let (b, dir) = backend();
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            store.rooms.push(recording::Room::new(5440, true, now()));
            store.rooms.push(recording::Room::new(5441, false, now()));
            store.save(&b.inner.data_dir).unwrap();
        }
        let requested = recording::RoomOverrides {
            quality: Some(10000),
            save_cover: Some(true),
            ..Default::default()
        };
        b.set_room_overrides(5440, requested.clone()).unwrap();
        let snap = b.snapshot();
        assert_eq!(b.room_overrides(5440), Some(requested.clone()));
        assert_eq!(b.room_overrides(5441), Some(recording::RoomOverrides::default()));
        assert!(snap.recording.rooms.iter().any(|room| room.room_id == 5440));
        let effective = recording::EffectiveConfig::resolve(
            &snap.settings,
            &b.room_overrides(5440).unwrap(),
        )
        .unwrap();
        // The output root is global-only; rooms never override it.
        assert_eq!(effective.records_dir.value, snap.settings.records_dir);
        assert_eq!(effective.records_dir.source, recording::ConfigSource::Global);
        assert_eq!(effective.quality.value, 10000);
        assert_eq!(effective.save_cover.value, true);
        // Inherited fields still come from the active global settings layer.
        assert_eq!(effective.only_audio.value, snap.settings.recorder_only_audio);
        assert_eq!(effective.only_audio.source, recording::ConfigSource::Global);

        let invalid = recording::RoomOverrides {
            monitor_interval_secs: Some(0),
            ..Default::default()
        };
        let err = b.set_room_overrides(5440, invalid).unwrap_err();
        assert!(err.contains("无效") || err.contains("检查"), "{err}");
        assert_eq!(b.room_overrides(5440), Some(requested), "invalid config must not replace the saved overrides");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn ffmpeg_attempts_record_sessions_media_and_failures_in_the_domain_store() {
        let (b, dir) = backend();
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            store.rooms.push(recording::Room::new(5440, true, now()));
            store.save(&b.inner.data_dir).unwrap();
        }
        let records = dir.join("records");
        std::fs::create_dir_all(&records).unwrap();
        let output = records.join("attempt.mp4");
        let started = now();
        let session_id = "session-domain-1".to_string();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                5440,
                &session_id,
                &output,
                Some(&output),
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Auto,
                started,
                RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg,
                None,
            )
            .unwrap();
        std::fs::write(&output, vec![7u8; 128]).unwrap();
        b.recording_mark_ffmpeg_writing(&media_id);
        let mut proc = FfmpegActive {
            runtime: ActiveRuntime::Process(
                Command::new("cmd").args(["/C", "exit", "0"]).spawn().unwrap(),
            ),
            output: output.clone(),
            segment_mode: RecorderSegmentMode::Off,
            output_container: ffmpeg_recorder::OutputContainer::Mp4,
            room_id: 5440,
            engine: RecorderEngine::Ffmpeg,
            requested_engine: RecorderEngine::Ffmpeg,
            fallback_reason: None,
            trigger: recording::AttemptTrigger::Auto,
            session_id: session_id.clone(),
            started_at: started,
            http_fallback: false,
            started_emitted: true,
            attempt_id: attempt_id.clone(),
            media_id: media_id.clone(),
            records_root: records.clone(),
            config: recording::AttemptConfigSnapshot::default(),
            native_report: None,
            stop_incomplete: false,
            split: None,
        };
        if let ActiveRuntime::Process(child) = &mut proc.runtime {
            let _ = child.wait();
        }
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let session = snap.recording.sessions.iter().find(|session| session.id == session_id).unwrap();
        assert_eq!(session.state, recording::LiveSessionState::Ended);
        assert_eq!(session.end_reason, Some(recording::LiveEndReason::Offline));
        assert_eq!(session.attempts, vec![attempt_id.clone()]);
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Auto);
        let media = snap.recording.media_files.iter().find(|media| media.id == media_id).unwrap();
        assert_eq!(media.state, recording::MediaFileState::Closed);
        assert_eq!(media.size_bytes, 128);
        assert_eq!(media.relative_path, "attempt.mp4");
        assert_eq!(media.owner, recording::MediaFileOwner::attempt(attempt_id));
        assert_eq!(media.kind, recording::MediaFileKind::Video);

        // A failed process leaves a durable failure, and a later process can
        // start a fresh session for the same room without an open-session leak.
        let empty_output = records.join("empty.mp4");
        let failed_session = "session-domain-2".to_string();
        let failed_started = now();
        let (failed_attempt, failed_media) = b
            .recording_begin_ffmpeg_attempt(
                5440,
                &failed_session,
                &empty_output,
                Some(&empty_output),
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Retry,
                failed_started,
                RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg,
                None,
            )
            .unwrap();
        let mut failed_proc = FfmpegActive {
            runtime: ActiveRuntime::Process(
                Command::new("cmd").args(["/C", "exit", "0"]).spawn().unwrap(),
            ),
            output: empty_output,
            segment_mode: RecorderSegmentMode::Off,
            output_container: ffmpeg_recorder::OutputContainer::Mp4,
            room_id: 5440,
            engine: RecorderEngine::Ffmpeg,
            requested_engine: RecorderEngine::Ffmpeg,
            fallback_reason: None,
            trigger: recording::AttemptTrigger::Retry,
            session_id: failed_session.clone(),
            started_at: failed_started,
            http_fallback: false,
            started_emitted: true,
            attempt_id: failed_attempt.clone(),
            media_id: failed_media.clone(),
            records_root: records.clone(),
            config: recording::AttemptConfigSnapshot::default(),
            native_report: None,
            stop_incomplete: false,
            split: None,
        };
        if let ActiveRuntime::Process(child) = &mut failed_proc.runtime {
            let _ = child.wait();
        }
        b.recording_finish_ffmpeg_attempt(&failed_proc, false, true);
        let snap = b.snapshot();
        let failed_session_record = snap.recording.sessions.iter().find(|session| session.id == failed_session).unwrap();
        assert_eq!(failed_session_record.end_reason, Some(recording::LiveEndReason::Interrupted));
        let failed_attempt_record = snap.recording.attempts.iter().find(|attempt| attempt.id == failed_attempt).unwrap();
        assert_eq!(failed_attempt_record.state, recording::AttemptState::Failed);
        assert_eq!(failed_attempt_record.end_cause, Some(recording::AttemptEndCause::NoMedia));
        let failed_media_record = snap.recording.media_files.iter().find(|media| media.id == failed_media).unwrap();
        assert_eq!(failed_media_record.state, recording::MediaFileState::Failed);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unavailable_domain_store_does_not_block_legacy_ffmpeg_recording() {
        let (b, dir) = backend();
        *lock(&b.inner.recording_store) = None;
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                5440,
                "legacy-only-session",
                &dir.join("legacy.mp4"),
                Some(&dir.join("legacy.mp4")),
                &dir,
                "主播",
                "标题",
                recording::AttemptTrigger::Auto,
                started,
                RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg,
                None,
            )
            .expect("legacy recorder should continue without the additive store");
        assert!(attempt_id.is_empty() && media_id.is_empty());
        // FFmpeg, mesio and the embedded engine share one per-room pool; adopting
        // it keeps the recording-domain rooms in sync across engine switches.
        lock(&b.inner.ffmpeg_rooms).push(FfmpegManagedRoom {
            room_id: 7777,
            auto_record: true,
            name: "managed room".into(),
            title: "title".into(),
            ..Default::default()
        });
        *lock(&b.inner.recording_store) = Some(recording::RecordingStore::default());
        b.recording_adopt_engine_rooms();
        let snap = b.snapshot();
        assert!(snap.recording.rooms.iter().any(|room| room.room_id == 7777 && room.auto_record));
        lock(&b.inner.ffmpeg_rooms).push(FfmpegManagedRoom {
            room_id: 8888,
            auto_record: false,
            name: "mesio room".into(),
            title: "title".into(),
            ..Default::default()
        });
        b.recording_adopt_engine_rooms();
        let snap = b.snapshot();
        assert!(snap.recording.rooms.iter().any(|room| room.room_id == 8888 && !room.auto_record));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mesio_attempts_are_engine_tagged_and_keep_the_computed_output_path() {
        let (b, dir) = backend();
        let records = dir.join("mesio-records");
        std::fs::create_dir_all(&records).unwrap();
        let output = records.join("主播").join("100％i％u 标题.flv");
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                7440,
                "mesio-session",
                &output,
                Some(&output),
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Manual,
                started,
                RecorderEngine::Mesio,
                RecorderEngine::Mesio,
                None,
            )
            .unwrap();
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Mesio);
        let media = snap.recording.media_files.iter().find(|media| media.id == media_id).unwrap();
        assert_eq!(media.path, output.to_string_lossy());
        assert_eq!(media.relative_path, "主播/100％i％u 标题.flv");
        let flv_output = records.join("flv-attempt.flv");
        let (flv_attempt_id, _) = b
            .recording_begin_ffmpeg_attempt(
                7441,
                "bililive-flv-session",
                &flv_output,
                None,
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Manual,
                started,
                RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv,
                None,
            )
            .unwrap();
        let snap = b.snapshot();
        let flv_attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == flv_attempt_id).unwrap();
        assert_eq!(flv_attempt.engine, recording::EngineKind::BililiveFlv);
        assert!(flv_attempt.media_files.is_empty());
        assert!(snap.recording.media_files.iter().all(|media| media.owner != recording::MediaFileOwner::attempt(flv_attempt_id.clone())));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_ffmpeg_fallback_is_recorded_once_with_requested_engine_evidence() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = dir.join("missing-ffmpeg.exe").to_string_lossy().into_owned();
        settings.mesio_path = dir.join("missing-mesio.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7540, Some(RecorderEngine::Mesio), true);
        install_play_info_seam(&b);

        let err = b.ffmpeg_start_recording(7540, recording::AttemptTrigger::Auto).unwrap_err();
        assert!(err.contains("missing_tool"), "{err}");
        assert!(err.contains("FFmpeg 回退也失败"), "{err}");
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1, "one failed-start session is recorded");
        assert_eq!(snap.recording.attempts.len(), 1, "the failed fallback attempt is recorded once");
        let attempt = &snap.recording.attempts[0];
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert_eq!(attempt.state, recording::AttemptState::Failed);
        assert_eq!(attempt.end_cause, Some(recording::AttemptEndCause::StartFailed));
        let reason = attempt.fallback_reason.as_deref().unwrap_or_default();
        assert!(reason.starts_with("missing_tool:"), "{reason}");
        assert!(attempt.error.as_ref().is_some_and(|error| error.message.contains("FFmpeg") || error.message.contains("ffmpeg")), "{:?}", attempt.error);
        assert_eq!(snap.recording.sessions[0].state, recording::LiveSessionState::Ended);
        assert!(snap.recording.media_files.is_empty(), "no process existed, so no media row is fabricated");

        // The same live chain cannot fall back again; no loop, no extra row.
        let err = b.ffmpeg_start_recording(7540, recording::AttemptTrigger::Auto).unwrap_err();
        assert!(err.contains("已使用过一次 FFmpeg 回退"), "{err}");
        assert_eq!(b.snapshot().recording.attempts.len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn missing_mesio_binary_falls_back_to_ffmpeg_once_and_records_evidence() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = dir.join("missing-mesio.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7541, Some(RecorderEngine::Mesio), true);
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7541, recording::AttemptTrigger::Auto)
            .expect("missing mesio binary should fall back to FFmpeg");
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1);
        assert_eq!(snap.recording.attempts.len(), 1);
        let attempt = &snap.recording.attempts[0];
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert_eq!(attempt.state, recording::AttemptState::Running);
        assert!(attempt.fallback_reason.as_deref().unwrap_or_default().starts_with("missing_tool:"), "{:?}", attempt.fallback_reason);
        assert_eq!(snap.recording.sessions[0].state, recording::LiveSessionState::Live);
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7541).expect("FFmpeg fallback process is active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::Mesio);
            assert!(proc.fallback_reason.is_some());
            assert_eq!(proc.trigger, recording::AttemptTrigger::Fallback);
        }
        // Starting again while the fallback process is active is a no-op.
        b.ffmpeg_start_recording(7541, recording::AttemptTrigger::Auto).unwrap();
        assert_eq!(b.snapshot().recording.attempts.len(), 1);
        // The FFmpeg fallback exiting without media is a terminal failure; it
        // never falls back again.
        wait_until_child_exited(&b, 7541);
        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        assert_eq!(snap.recording.attempts.len(), 1);
        assert_eq!(snap.recording.attempts[0].state, recording::AttemptState::Failed);
        assert_eq!(snap.recording.sessions[0].state, recording::LiveSessionState::Ended);
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn unsupported_mesio_requests_fall_back_to_ffmpeg_for_only_audio_and_output_format() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7542, Some(RecorderEngine::Mesio), true);
        let mut only_audio = b.room_overrides(7542).unwrap();
        only_audio.only_audio = Some(true);
        b.set_room_overrides(7542, only_audio).unwrap();
        add_live_room(&b, 7543, Some(RecorderEngine::Mesio), true);
        let mut output_format = b.room_overrides(7543).unwrap();
        output_format.output_format = Some(RecorderOutputFormat::Mp4);
        b.set_room_overrides(7543, output_format).unwrap();
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7542, recording::AttemptTrigger::Auto).expect("only-audio falls back to FFmpeg");
        b.ffmpeg_start_recording(7543, recording::AttemptTrigger::Auto).expect("MP4 request falls back to FFmpeg");
        let snap = b.snapshot();
        let attempt_for = |room: u32| {
            snap.recording
                .attempts
                .iter()
                .find(|attempt| attempt.room_id == room)
                .unwrap()
        };
        let audio = attempt_for(7542);
        assert_eq!(audio.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(audio.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(audio.trigger, recording::AttemptTrigger::Fallback);
        assert!(audio.fallback_reason.as_deref().unwrap_or_default().starts_with("only_audio:"), "{:?}", audio.fallback_reason);
        let mp4 = attempt_for(7543);
        assert_eq!(mp4.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(mp4.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(mp4.trigger, recording::AttemptTrigger::Fallback);
        assert!(mp4.fallback_reason.as_deref().unwrap_or_default().starts_with("output_format:"), "{:?}", mp4.fallback_reason);
        let media_relative = |attempt_id: &str| {
            snap.recording
                .media_files
                .iter()
                .find(|media| media.owner == recording::MediaFileOwner::attempt(attempt_id))
                .map(|media| media.relative_path.clone())
                .unwrap()
        };
        assert!(media_relative(&audio.id).ends_with(".flv"), "{}", media_relative(&audio.id));
        assert!(media_relative(&mp4.id).ends_with(".mp4"), "{}", media_relative(&mp4.id));
        let active = lock(&b.inner.ffmpeg_active);
        assert_eq!(active.len(), 2, "FFmpeg fallbacks for two rooms run concurrently");
        for room in [7542, 7543] {
            let proc = active.get(&room).unwrap();
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::Mesio);
            assert!(proc.fallback_reason.is_some());
        }
        drop(active);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn explicit_ffmpeg_room_reports_failure_without_falling_back() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = dir.join("missing-ffmpeg.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7544, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);

        let err = b.ffmpeg_start_recording(7544, recording::AttemptTrigger::Auto).unwrap_err();
        assert!(err.contains("FFmpeg") || err.contains("ffmpeg"), "{err}");
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        let snap = b.snapshot();
        assert!(snap.recording.sessions.is_empty(), "no fallback session/attempt may be fabricated for FFmpeg");
        assert!(snap.recording.attempts.is_empty());

        // A spawnable FFmpeg attempt is recorded as both requested and actual
        // FFmpeg, with no fallback metadata.
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        b.ffmpeg_start_recording(7544, recording::AttemptTrigger::Auto).unwrap();
        let snap = b.snapshot();
        let attempt = &snap.recording.attempts[0];
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Ffmpeg));
        assert_eq!(attempt.fallback_reason, None);
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Auto);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn one_supervisor_runs_two_rooms_with_different_engines_and_default_change_does_not_stop_them() {
        let (b, dir) = backend();
        let _missing_engine =
            embedded_engine::force_test_engine_dir(Some(&dir.join("missing-engine")));
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.recorder_engine = RecorderEngine::BililiveFlv;
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7550, Some(RecorderEngine::Mesio), true);
        add_live_room(&b, 7551, Some(RecorderEngine::Ffmpeg), true);
        add_live_room(&b, 7552, None, true);
        let current = b.snapshot().settings;
        assert_eq!(b.room_engine(&current, 7550), RecorderEngine::Mesio);
        assert_eq!(b.room_engine(&current, 7551), RecorderEngine::Ffmpeg);
        assert_eq!(b.room_engine(&current, 7552), RecorderEngine::BililiveFlv, "inherited default");
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7550, recording::AttemptTrigger::Auto).unwrap();
        b.ffmpeg_start_recording(7551, recording::AttemptTrigger::Auto).unwrap();
        let snap = b.snapshot();
        let attempt_for = |room: u32| snap.recording.attempts.iter().find(|attempt| attempt.room_id == room).unwrap();
        assert_eq!(attempt_for(7550).engine, recording::EngineKind::Mesio);
        assert_eq!(attempt_for(7550).requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(attempt_for(7550).fallback_reason, None);
        assert_eq!(attempt_for(7551).engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt_for(7551).requested_engine, Some(recording::EngineKind::Ffmpeg));
        assert_eq!(attempt_for(7551).fallback_reason, None);
        {
            let active = lock(&b.inner.ffmpeg_active);
            assert_eq!(active.get(&7550).map(|proc| proc.engine), Some(RecorderEngine::Mesio));
            assert_eq!(active.get(&7551).map(|proc| proc.engine), Some(RecorderEngine::Ffmpeg));
        }
        // Status/identity views follow each room's active/effective engine,
        // even though the global default indicator is still the embedded engine.
        {
            let mut rec = lock(&b.inner.recorder);
            rec.cached.running = true;
            rec.cached.engine = RecorderEngine::BililiveFlv;
        }
        b.ffmpeg_update_cached();
        let snap = b.snapshot();
        let room_id = |room: u32| snap.recorder.rooms.iter().find(|view| view.room_id == room).unwrap().id.clone();
        assert!(room_id(7550).starts_with("mesio-"), "{}", room_id(7550));
        assert!(room_id(7551).starts_with("ffmpeg-"), "{}", room_id(7551));
        assert!(room_id(7552).starts_with("bililive-flv-"), "{}", room_id(7552));
        // Changing the global default while running updates only the default
        // indicator; it does not stop rooms (including explicit overrides).
        let mut changed = b.snapshot().settings;
        changed.recorder_engine = RecorderEngine::Ffmpeg;
        b.save_settings(changed).unwrap();
        let cached = b.start_recorder().unwrap();
        assert_eq!(cached.engine, RecorderEngine::Ffmpeg);
        assert!(cached.running);
        {
            let active = lock(&b.inner.ffmpeg_active);
            assert_eq!(active.get(&7550).map(|proc| proc.engine), Some(RecorderEngine::Mesio));
            assert_eq!(active.get(&7551).map(|proc| proc.engine), Some(RecorderEngine::Ffmpeg));
        }
        assert_eq!(b.snapshot().recording.attempts.len(), 2);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn preferred_engine_exit_while_live_starts_one_ffmpeg_fallback_in_same_session() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7560, Some(RecorderEngine::Mesio), true);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7560, recording::AttemptTrigger::Auto).unwrap();
        let (first_output, session_id) = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7560).unwrap();
            (proc.output.clone(), proc.session_id.clone())
        };
        // Simulate a preferred engine that wrote a valid file and then exited
        // while the room is still live.
        std::fs::write(&first_output, vec![7u8; 256]).unwrap();
        wait_until_child_exited(&b, 7560);
        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1);
        let session = &snap.recording.sessions[0];
        assert_eq!(session.id, session_id);
        assert_eq!(session.state, recording::LiveSessionState::Live, "fallback stays in the same live session");
        assert_eq!(session.attempts.len(), 2);
        let first = snap.recording.attempts.iter().find(|attempt| attempt.id == session.attempts[0]).unwrap();
        let second = snap.recording.attempts.iter().find(|attempt| attempt.id == session.attempts[1]).unwrap();
        assert_eq!(first.engine, recording::EngineKind::Mesio);
        assert_eq!(first.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(first.fallback_reason, None);
        assert_eq!(first.state, recording::AttemptState::Completed, "valid output is preserved");
        assert_eq!(first.end_cause, Some(recording::AttemptEndCause::EngineExited));
        assert_eq!(second.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(second.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(second.trigger, recording::AttemptTrigger::Fallback);
        assert_eq!(second.state, recording::AttemptState::Running);
        let reason = second.fallback_reason.as_deref().unwrap_or_default();
        assert!(reason.starts_with("exited_while_live:"), "{reason}");
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7560).expect("FFmpeg fallback is active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::Mesio);
            assert_eq!(proc.session_id, session_id);
            assert!(proc.fallback_reason.is_some());
            assert_eq!(proc.trigger, recording::AttemptTrigger::Fallback);
        }
        // The fallback FFmpeg process fails with no media; it must not trigger
        // another fallback or another attempt.
        wait_until_child_exited(&b, 7560);
        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1);
        assert_eq!(snap.recording.attempts.len(), 2, "fallback loop must not add another attempt");
        assert_eq!(snap.recording.attempts[1].state, recording::AttemptState::Failed);
        assert_eq!(snap.recording.sessions[0].state, recording::LiveSessionState::Ended);
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        assert_eq!(b.ffmpeg_reap_finished(), 0);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn offline_end_and_user_stop_never_fall_back() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7570, Some(RecorderEngine::Mesio), true); // goes offline
        add_live_room(&b, 7571, Some(RecorderEngine::Mesio), true); // user stops
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7570, recording::AttemptTrigger::Auto).unwrap();
        b.ffmpeg_start_recording(7571, recording::AttemptTrigger::Auto).unwrap();
        for room in [7570u32, 7571] {
            let output = lock(&b.inner.ffmpeg_active).get(&room).unwrap().output.clone();
            std::fs::write(&output, vec![3u8; 128]).unwrap();
        }
        // The room goes offline before its preferred process is reaped.
        lock(&b.inner.room_cache).get_mut(&7570).unwrap().live_status = 0;
        // A user stop finalizes immediately and must not schedule a fallback.
        b.stop_room_recording(7571).unwrap();
        wait_until_child_exited(&b, 7570);
        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 2);
        assert_eq!(snap.recording.attempts.len(), 2, "no fallback attempt for offline or user stop");
        assert!(snap.recording.attempts.iter().all(|attempt| attempt.engine == recording::EngineKind::Mesio
            && attempt.fallback_reason.is_none()
            && attempt.state == recording::AttemptState::Completed));
        let session_for = |room: u32| {
            snap.recording
                .sessions
                .iter()
                .find(|session| session.room_id == room)
                .unwrap()
        };
        assert_eq!(session_for(7570).end_reason, Some(recording::LiveEndReason::Offline));
        assert_eq!(session_for(7571).end_reason, Some(recording::LiveEndReason::UserStopped));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn automation_claim_is_released_when_rule_processing_panics() {
        let (b, dir) = backend();
        let key = "rule-1:event-1".to_string();
        lock(&b.inner.automation).processed.push(key.clone());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _claim = AutomationClaim {
                inner: &b.inner,
                key: key.clone(),
                committed: false,
            };
            panic!("rule processing panic");
        }));
        assert!(result.is_err());
        assert!(
            !lock(&b.inner.automation).processed.contains(&key),
            "unwinding must release the processed-event claim so the event is not silently consumed"
        );
        // A claim marked committed after a recorded run stays stored.
        lock(&b.inner.automation).processed.push(key.clone());
        {
            let mut claim = AutomationClaim {
                inner: &b.inner,
                key: key.clone(),
                committed: false,
            };
            claim.committed = true;
        }
        assert!(lock(&b.inner.automation).processed.contains(&key));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panicking_event_subscriber_surfaces_the_event_id_in_state_error() {
        let (b, dir) = backend();
        let _subscription = b.subscribe_events(|_| panic!("subscriber boom"));
        let payload = json!({
            "version": 3,
            "type": "SessionStarted",
            "id": "panic-event-1",
            "occurredAt": "2026-12-26T12:00:00Z",
            "room": {"number": 5440, "name": "主播", "title": "标题"},
            "data": {"SessionId": "panic-session"}
        });
        b.inner
            .clone()
            .ingest_webhook("/webhook/internal-ffmpeg", payload)
            .unwrap();
        let error = b.snapshot().state_error.unwrap_or_default();
        assert!(error.contains("panic-event-1"), "{error}");
        assert!(error.contains("分发时"), "{error}");
        assert!(error.contains("SessionStarted"), "{error}");
        assert!(error.contains("subscriber boom"), "panic payload should be surfaced: {error}");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn missing_embedded_engine_falls_back_to_ffmpeg_once_and_records_evidence() {
        let (b, dir) = backend();
        let _missing_engine =
            embedded_engine::force_test_engine_dir(Some(&dir.join("missing-engine")));
        let mut settings = b.snapshot().settings;
        settings.recorder_engine = RecorderEngine::BililiveFlv;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        // One supervisor manages every room and engine: a bad/missing default
        // engine asset must not stop rooms from being supervised (or fall back).
        let cached = b.start_recorder().unwrap();
        assert!(cached.running);
        assert_eq!(cached.engine, RecorderEngine::BililiveFlv);
        b.stop_recorder();
        add_live_room(&b, 7442, Some(RecorderEngine::BililiveFlv), false);
        install_play_info_seam(&b);

        // Starting the room resolves the engine lazily: the missing embedded
        // asset becomes a one-time FFmpeg fallback attempt for this room.
        b.start_room_recording(7442).unwrap();
        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7442)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::BililiveFlv));
        let reason = attempt.fallback_reason.as_deref().unwrap_or_default();
        assert!(reason.starts_with("engine_unavailable"), "{reason}");
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert_eq!(attempt.state, recording::AttemptState::Running);
        let active = lock(&b.inner.ffmpeg_active);
        let proc = active.get(&7442).expect("fallback FFmpeg attempt is active");
        assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
        assert_eq!(proc.requested_engine, RecorderEngine::BililiveFlv);
        assert!(proc.fallback_reason.as_deref().is_some_and(|reason| reason.starts_with("engine_unavailable")));
        drop(active);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn invalid_embedded_engine_dll_falls_back_and_records_a_failed_ffmpeg_start() {
        let (b, dir) = backend();
        let engine_dir = dir.join("bad-engine");
        std::fs::create_dir_all(&engine_dir).unwrap();
        // A present DLL that cannot be loaded must be reported as a loader
        // failure, never crash the supervisor or fall back to a CLI.
        std::fs::write(engine_dir.join("BililiveFlvEngine.dll"), b"not a windows module").unwrap();
        let _engine_dir_guard = embedded_engine::force_test_engine_dir(Some(&engine_dir));
        let mut settings = b.snapshot().settings;
        settings.recorder_engine = RecorderEngine::BililiveFlv;
        settings.ffmpeg_path = dir.join("missing-ffmpeg.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7443, Some(RecorderEngine::BililiveFlv), false);
        install_play_info_seam(&b);

        let err = b.start_room_recording(7443).unwrap_err();
        assert!(err.contains("FFmpeg 回退也失败"), "{err}");
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1);
        assert_eq!(
            snap.recording.attempts.len(),
            1,
            "a failed fallback start still records exactly one attempt"
        );
        let attempt = &snap.recording.attempts[0];
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::BililiveFlv));
        let reason = attempt.fallback_reason.as_deref().unwrap_or_default();
        assert!(reason.starts_with("engine_load_failed"), "{reason}");
        assert_eq!(attempt.state, recording::AttemptState::Failed);
        assert_eq!(attempt.end_cause, Some(recording::AttemptEndCause::StartFailed));
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert_eq!(snap.recording.sessions[0].state, recording::LiveSessionState::Ended);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Drive the exact hand-off window: the preferred process is finished and
    /// removed from `ffmpeg_active`, while fallback preparation holds a
    /// reservation and is blocked before live confirmation.
    #[cfg(windows)]
    fn fallback_handoff_case(mode: &str) {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7600, Some(RecorderEngine::Mesio), false);
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7600, recording::AttemptTrigger::Manual)
            .unwrap();
        wait_until_child_exited(&b, 7600);
        let gate = StartProbe::new();
        *lock(&b.inner.test_start_gate) = Some(gate.clone());
        let mutating = {
            let worker = b.clone();
            thread::spawn(move || worker.ffmpeg_reap_finished())
        };
        gate.wait_entered();
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        assert!(b.start_in_flight(7600), "fallback preparation must be visible");

        match mode {
            "stop" => {
                b.stop_room_recording(7600).unwrap();
                assert!(
                    lock(&b.inner.ffmpeg_manual_stop).contains_key(&7600),
                    "stop must remember its intent while the start is in flight"
                );
            }
            "remove" => {
                b.remove_room(7600).unwrap();
                assert!(!lock(&b.inner.ffmpeg_rooms)
                    .iter()
                    .any(|room| room.room_id == 7600));
            }
            "shutdown" => b.shutdown(),
            other => panic!("unknown handoff mode {other}"),
        }
        *lock(&b.inner.test_start_gate) = None;
        gate.release();
        assert_eq!(mutating.join().unwrap(), 1);

        let snap = b.snapshot();
        let attempts: Vec<_> = snap
            .recording
            .attempts
            .iter()
            .filter(|attempt| attempt.room_id == 7600)
            .collect();
        assert_eq!(attempts.len(), 1, "no FFmpeg fallback may be spawned: {attempts:?}");
        assert_eq!(attempts[0].engine, recording::EngineKind::Mesio);
        assert_eq!(
            attempts[0].requested_engine,
            Some(recording::EngineKind::Mesio)
        );
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        assert!(!b.start_in_flight(7600));
        assert!(
            snap.recording
                .sessions
                .iter()
                .filter(|session| session.room_id == 7600)
                .all(|session| session.state.is_terminal()),
            "preferred attempt/session must be closed, not left untracked"
        );
        if mode != "shutdown" {
            let _ = b.stop_recorder();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn stop_remove_and_shutdown_win_against_the_fallback_handoff_window() {
        fallback_handoff_case("stop");
        fallback_handoff_case("remove");
        fallback_handoff_case("shutdown");
    }

    #[test]
    fn in_flight_start_reservations_block_duplicates_and_count_toward_concurrency() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.recorder_max_concurrent = 1;
        b.save_settings(settings).unwrap();

        let first = b.begin_start(7605, false).unwrap();
        assert!(b.start_in_flight(7605));
        assert_eq!(b.begin_start(7605, false).err(), Some(StartAcquireError::Busy));
        assert_eq!(
            b.begin_start(7606, false).err(),
            Some(StartAcquireError::Concurrency(1))
        );
        drop(first);
        assert!(!b.start_in_flight(7605));
        let second = b.begin_start(7606, false).unwrap();
        assert!(b.start_in_flight(7606));
        drop(second);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn stop_during_normal_start_cancels_before_any_spawn() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7604, Some(RecorderEngine::Mesio), false);
        install_play_info_seam(&b);

        let gate = StartProbe::new();
        *lock(&b.inner.test_start_gate) = Some(gate.clone());
        let starter = {
            let worker = b.clone();
            thread::spawn(move || {
                worker.ffmpeg_start_recording(7604, recording::AttemptTrigger::Manual)
            })
        };
        gate.wait_entered();
        assert!(b.start_in_flight(7604));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        b.stop_room_recording(7604).unwrap();
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7604));
        *lock(&b.inner.test_start_gate) = None;
        gate.release();

        let err = starter.join().unwrap().unwrap_err();
        assert!(err.contains("取消"), "{err}");
        assert!(!b.start_in_flight(7604));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        let snap = b.snapshot();
        assert!(
            snap.recording
                .attempts
                .iter()
                .all(|attempt| attempt.room_id != 7604),
            "a start cancelled before spawn must not fabricate an attempt"
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Insert an active runtime whose child ignores the `q` stop command so
    /// stop_recorder_inner/stop_room_recording has a real wait window in which
    /// tests can attempt another start. The empty attempt/media ids keep the
    /// recording-domain finalizer out of this synchronization test.
    #[cfg(windows)]
    fn install_active_stop_sentinel(b: &Backend, room_id: u32, records: &Path) {
        let mut command = std::process::Command::new("cmd");
        command
            .args(["/C", "ping -n 3 127.0.0.1 >nul"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = command.spawn().unwrap();
        let output = records.join("stop-sentinel.flv");
        lock(&b.inner.ffmpeg_active).insert(
            room_id,
            FfmpegActive {
                runtime: ActiveRuntime::Process(child),
                room_id,
                output,
                segment_mode: RecorderSegmentMode::Off,
                output_container: ffmpeg_recorder::OutputContainer::Flv,
                engine: RecorderEngine::Ffmpeg,
                requested_engine: RecorderEngine::Ffmpeg,
                fallback_reason: None,
                trigger: recording::AttemptTrigger::Auto,
                session_id: "stop-sentinel".into(),
                started_at: now(),
                http_fallback: false,
                started_emitted: true,
                attempt_id: String::new(),
                media_id: String::new(),
                records_root: records.to_path_buf(),
                config: recording::AttemptConfigSnapshot::default(),
                native_report: None,
                stop_incomplete: false,
                split: None,
            },
        );
    }

    #[cfg(windows)]
    #[test]
    fn stop_room_installs_manual_barrier_before_waiting_for_active_runtime() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        let room = 7610;
        add_live_room(&b, room, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        let records = dir.join("stop-barrier");
        std::fs::create_dir_all(&records).unwrap();
        install_active_stop_sentinel(&b, room, &records);

        let stopper = {
            let worker = b.clone();
            thread::spawn(move || worker.stop_room_recording(room))
        };
        // The marker must be visible while the old child is still being waited
        // on; this is the window in which an auto tick used to start a new run.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if lock(&b.inner.ffmpeg_manual_stop).contains_key(&room) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "manual-stop barrier was not installed before the runtime wait"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !stopper.is_finished(),
            "test needs the stop wait to overlap the automatic start attempt"
        );

        // Simulate a tick that already passed its manual-stop check and reached
        // the start path: the automatic trigger must not clear the barrier and
        // must not create a second active runtime.
        let _ = b.ffmpeg_start_recording(room, recording::AttemptTrigger::Auto);
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&room),
            "an automatic start replaced the runtime while the user stop was draining it"
        );
        stopper.join().unwrap().unwrap();
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&room));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        // Stopping the recording switch keeps the persisted auto-record switch
        // on and persists only a current-live skip marker, so the next poll
        // cannot immediately restart this room's stopped live.
        let snap = b.snapshot();
        let stored = snap.recording.rooms.iter().find(|r| r.room_id == room).unwrap();
        assert!(stored.auto_record, "stop_recording never turns auto_record off");
        assert!(stored.skip_live.is_some(), "stop_recording persists the current-live skip");

        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn global_recorder_stop_blocks_automatic_starts_while_draining() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        let room = 7611;
        add_live_room(&b, room, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        let records = dir.join("global-stop");
        std::fs::create_dir_all(&records).unwrap();
        install_active_stop_sentinel(&b, room, &records);
        lock(&b.inner.recorder).cached.running = true;

        let stopper = {
            let worker = b.clone();
            thread::spawn(move || worker.stop_recorder())
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if b.inner.recorder_stopping.load(Ordering::SeqCst) > 0 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "supervisor stopping gate was not installed before the runtime wait"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!stopper.is_finished());
        let _ = b.ffmpeg_start_recording(room, recording::AttemptTrigger::Auto);
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&room),
            "a new runtime started while the supervisor was stopping"
        );
        assert!(!b.start_in_flight(room));
        let _ = stopper.join().unwrap();
        assert_eq!(b.inner.recorder_stopping.load(Ordering::SeqCst), 0);
        assert!(lock(&b.inner.ffmpeg_active).is_empty());

        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn recording_setting_changes_do_not_interrupt_active_rooms() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings.clone()).unwrap();
        let room = 7612;
        add_live_room(&b, room, Some(RecorderEngine::Ffmpeg), false);
        let records = dir.join("settings-live");
        std::fs::create_dir_all(&records).unwrap();
        install_active_stop_sentinel(&b, room, &records);
        lock(&b.inner.recorder).cached.running = true;

        // Mix scheduling fields (read on the next tick) and recording-content/
        // tool fields (read on the next attempt). None may stop the running
        // room; this used to route through stop_recorder_inner.
        settings.monitor_interval_secs = 45;
        settings.bili_monitor_interval_secs = 20;
        settings.recorder_quality = 12_000;
        settings.recorder_stream_codec = RecorderStreamCodec::Hevc;
        settings.recorder_title_keywords = "回放".into();
        settings.records_dir = dir.join("next-records").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        assert!(
            lock(&b.inner.ffmpeg_active).contains_key(&room),
            "saving recording settings must not stop an active recording"
        );
        assert_eq!(b.inner.recorder_stopping.load(Ordering::SeqCst), 0);
        assert!(b.recorder_cached().running);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_prestart_fallback_does_not_attach_to_an_external_webhook_session() {
        let (b, dir) = backend();
        let payload = json!({
            "version": 3,
            "id": "external-open-session-start",
            "type": "recording.started",
            "room": {"number": 7601, "name": "主播", "title": "标题"},
            "data": {"SessionId": "external-open-session"},
        });
        b.inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload)
            .unwrap();
        let before = b.snapshot();
        let external = before
            .recording
            .sessions
            .iter()
            .find(|session| {
                session.room_id == 7601 && !session.state.is_terminal()
            })
            .unwrap();
        let external_id = external.id.clone();
        assert!(!external.state.is_terminal(), "external session must stay open");
        let external_attempts = external.attempts.clone();

        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = dir.join("missing-ffmpeg.exe").to_string_lossy().into_owned();
        settings.mesio_path = dir.join("missing-mesio.exe").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7601, Some(RecorderEngine::Mesio), false);
        install_play_info_seam(&b);

        let err = b
            .ffmpeg_start_recording(7601, recording::AttemptTrigger::Manual)
            .unwrap_err();
        assert!(err.contains("FFmpeg 回退也失败"), "{err}");
        let snap = b.snapshot();
        let external = snap
            .recording
            .sessions
            .iter()
            .find(|session| session.id == external_id)
            .unwrap();
        assert_eq!(
            external.attempts, external_attempts,
            "a local failed fallback must not attach to the external session"
        );
        let local: Vec<_> = snap
            .recording
            .sessions
            .iter()
            .filter(|session| session.room_id == 7601 && session.id != external_id)
            .collect();
        assert_eq!(local.len(), 1, "the failed fallback gets an isolated local session");
        assert!(local[0].state.is_terminal());
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7601 && attempt.session_id == local[0].id)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Mesio));
        assert!(attempt
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("missing_tool:")));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn av1_to_ts_fallback_preflight_does_not_consume_the_single_fallback() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7602, Some(RecorderEngine::Mesio), false);
        let mut overrides = b.room_overrides(7602).unwrap();
        overrides.output_format = Some(RecorderOutputFormat::Ts);
        b.set_room_overrides(7602, overrides).unwrap();
        install_play_info_seam_codec(&b, "av1");

        let err = b
            .ffmpeg_start_recording(7602, recording::AttemptTrigger::Manual)
            .unwrap_err();
        assert!(err.contains("AV1") || err.contains("MPEG-TS"), "{err}");
        assert!(err.contains("未使用本次 FFmpeg 回退"), "{err}");
        let snap = b.snapshot();
        assert!(snap
            .recording
            .attempts
            .iter()
            .all(|attempt| attempt.room_id != 7602));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());

        // The allowance is still available; a source FFmpeg can serve falls
        // back once and starts the TS recording.
        install_play_info_seam_codec(&b, "avc");
        b.ffmpeg_start_recording(7602, recording::AttemptTrigger::Manual)
            .unwrap();
        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7602)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Mesio));
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert!(attempt
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("output_format:")));
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7602));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn av1_auto_output_with_ts_source_preflight_does_not_consume_fallback() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7604, Some(RecorderEngine::Mesio), false);
        // Auto output resolves to TS for this source; AV1 cannot be muxed into
        // MPEG-TS, so the fallback must be refused before its allowance is used.
        let mut info = fake_play_info();
        info["playurl_info"]["playurl"]["stream"][0]["protocol_name"] = json!("http_hls");
        info["playurl_info"]["playurl"]["stream"][0]["format"][0]["format_name"] = json!("ts");
        info["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"][0]["base_url"] =
            json!("/live/fake.m3u8");
        info["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"][0]["codec_name"] =
            json!("av1");
        *lock(&b.inner.test_play_info) = Some(info);

        let err = b
            .ffmpeg_start_recording(7604, recording::AttemptTrigger::Manual)
            .unwrap_err();
        assert!(err.contains("AV1") || err.contains("MPEG-TS"), "{err}");
        assert!(err.contains("未使用本次 FFmpeg 回退"), "{err}");
        let snap = b.snapshot();
        assert!(snap
            .recording
            .attempts
            .iter()
            .all(|attempt| attempt.room_id != 7604));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());

        // With an FFmpeg-servable codec the still-unused fallback works once.
        let mut info = fake_play_info();
        info["playurl_info"]["playurl"]["stream"][0]["protocol_name"] = json!("http_hls");
        info["playurl_info"]["playurl"]["stream"][0]["format"][0]["format_name"] = json!("ts");
        info["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"][0]["base_url"] =
            json!("/live/fake.m3u8");
        *lock(&b.inner.test_play_info) = Some(info);
        b.ffmpeg_start_recording(7604, recording::AttemptTrigger::Manual)
            .unwrap();
        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7604)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Mesio));
        assert!(attempt
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("source_format:")));
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7604));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn explicit_ffmpeg_av1_to_ts_records_a_failed_attempt_without_fallback() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7603, Some(RecorderEngine::Ffmpeg), false);
        let mut overrides = b.room_overrides(7603).unwrap();
        overrides.output_format = Some(RecorderOutputFormat::Ts);
        b.set_room_overrides(7603, overrides).unwrap();
        install_play_info_seam_codec(&b, "av1");

        let err = b
            .ffmpeg_start_recording(7603, recording::AttemptTrigger::Manual)
            .unwrap_err();
        assert!(err.contains("AV1") || err.contains("MPEG-TS"), "{err}");
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        let snap = b.snapshot();
        let attempts: Vec<_> = snap
            .recording
            .attempts
            .iter()
            .filter(|attempt| attempt.room_id == 7603)
            .collect();
        assert_eq!(attempts.len(), 1, "the argument failure must be durable");
        let attempt = attempts[0];
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::Ffmpeg));
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Manual);
        assert_eq!(attempt.fallback_reason, None);
        assert_eq!(attempt.state, recording::AttemptState::Failed);
        assert_eq!(attempt.end_cause, Some(recording::AttemptEndCause::StartFailed));
        assert!(attempt
            .error
            .as_ref()
            .is_some_and(|error| error.message.contains("AV1") || error.message.contains("MPEG-TS")));
        assert!(snap.recording.media_files.is_empty());
        assert!(snap
            .recording
            .sessions
            .iter()
            .any(|session| session.id == attempt.session_id && session.state.is_terminal()));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_split_parts_are_registered_as_media_and_events() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        let records = dir.join("flv-split");
        let room_dir = records.join("5440");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("标题.flv");
        std::fs::write(room_dir.join("标题_PART000.flv"), vec![1u8; 32]).unwrap();
        std::fs::write(room_dir.join("标题_PART001.flv"), Vec::<u8>::new()).unwrap();
        std::fs::write(room_dir.join("标题_PART002.flv"), vec![2u8; 48]).unwrap();
        std::fs::write(room_dir.join("标题_PART003.flv"), Vec::<u8>::new()).unwrap();
        let part = |index: u32| room_dir.join(format!("标题_PART{index:03}.flv"));
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                5440,
                "split-session",
                &output,
                None,
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Auto,
                started,
                RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv,
                None,
            )
            .unwrap();
        let proc = FfmpegActive {
            runtime: ActiveRuntime::Reaped,
            room_id: 5440,
            output: output.clone(),
            segment_mode: RecorderSegmentMode::Size,
            output_container: ffmpeg_recorder::OutputContainer::Flv,
            engine: RecorderEngine::BililiveFlv,
            requested_engine: RecorderEngine::BililiveFlv,
            fallback_reason: None,
            trigger: recording::AttemptTrigger::Auto,
            session_id: "split-session".into(),
            started_at: started,
            http_fallback: false,
            started_emitted: true,
            attempt_id: attempt_id.clone(),
            media_id: media_id.clone(),
            records_root: records.clone(),
            config: recording::AttemptConfigSnapshot::default(),
            native_report: Some(embedded_engine::NativeReportHandle::new(
                embedded_engine::NativeReport {
                    started: true,
                    closed_parts: vec![
                        embedded_engine::NativePartRecord { path: part(0), has_media: Some(true) },
                        embedded_engine::NativePartRecord { path: part(1), has_media: Some(false) },
                        embedded_engine::NativePartRecord { path: part(2), has_media: None },
                        embedded_engine::NativePartRecord { path: part(3), has_media: Some(true) },
                    ],
                    ..Default::default()
                },
            )),
            stop_incomplete: false,
            split: None,
        };
        assert_eq!(active_output_size(&proc), Some(80));
        let summary = b.finalize_recording_parts(&proc, true);
        assert_eq!(summary.valid_count, 2);
        assert_eq!(summary.total_bytes, 80);
        assert!(!room_dir.join("标题_PART001.flv").exists(), "flagged empty part is removed");
        assert!(!room_dir.join("标题_PART003.flv").exists(), "zero-byte part is removed too");
        assert!(part(0).is_file() && part(2).is_file());
        assert!(!output.exists(), "parts are final and must not be renamed to the base name");
        assert!(!room_dir.join("标题 (2).flv").exists());
        let snap = b.snapshot();
        let media: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| matches!(&media.owner, recording::MediaFileOwner::Attempt(owner) if owner == &attempt_id))
            .collect();
        assert_eq!(media.len(), 2, "one row per valid part; the empty part is ignored");
        let first = media
            .iter()
            .find(|media| media.segment_index == Some(0))
            .unwrap();
        let second = media
            .iter()
            .find(|media| media.segment_index == Some(2))
            .unwrap();
        assert_eq!(first.state, recording::MediaFileState::Closed);
        assert_eq!(first.size_bytes, 32);
        assert_eq!(first.relative_path, "5440/标题_PART000.flv");
        assert_eq!(second.state, recording::MediaFileState::Closed);
        assert_eq!(second.size_bytes, 48);
        assert_eq!(second.relative_path, "5440/标题_PART002.flv");
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.media_files.len(), 2, "the attempt links every part row");
        assert!(media_id.is_empty(), "segmented attempts create rows only for valid parts");
        let session = snap.recording.sessions.iter().find(|session| session.id == "split-session").unwrap();
        assert_eq!(session.media_files.len(), 2);
        let events = emitted.lock().unwrap().clone();
        for path in ["5440/标题_PART000.flv", "5440/标题_PART002.flv"] {
            assert!(events.iter().any(|record| {
                record.event.relative_path.as_deref() == Some(path)
                    && record.event.event_type == "FileClosed"
            }), "every valid part must emit a closed event: {path}");
            assert!(events.iter().any(|record| {
                record.event.relative_path.as_deref() == Some(path)
                    && record.event.event_type == "FileOpening"
            }), "every valid part should emit an opening event: {path}");
        }
        assert!(events.iter().all(|record| {
            !record.event.relative_path.as_deref().is_some_and(|path| path.contains("PART001"))
                && !record.event.relative_path
                    .as_deref()
                    .is_some_and(|path| path.contains("PART003"))
        }), "the empty part must not produce rows or events");
        let closed_before = events
            .iter()
            .filter(|record| record.event.event_type == "FileClosed")
            .count();
        let repeated = b.finalize_recording_parts(&proc, true);
        assert_eq!(repeated.valid_count, 2);
        assert_eq!(
            emitted
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "FileClosed")
                .count(),
            closed_before,
            "a repeated reconcile must not double-emit closed events"
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        let first = snap.recording.media_files.iter().find(|media| media.id == first.id).unwrap();
        assert_eq!(first.size_bytes, 32);
        assert_eq!(first.state, recording::MediaFileState::Closed);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_off_single_part_keeps_the_part000_final_name() {
        let (b, dir) = backend();
        let records = dir.join("embedded-off");
        let room_dir = records.join("5440");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("标题.flv");
        let part = room_dir.join("标题_PART000.flv");
        std::fs::write(&part, vec![9u8; 24]).unwrap();
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                5440,
                "embedded-off-session",
                &output,
                None,
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Auto,
                started,
                RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv,
                None,
            )
            .unwrap();
        assert!(media_id.is_empty());
        let proc = FfmpegActive {
            runtime: ActiveRuntime::Reaped,
            room_id: 5440,
            output: output.clone(),
            segment_mode: RecorderSegmentMode::Off,
            output_container: ffmpeg_recorder::OutputContainer::Flv,
            engine: RecorderEngine::BililiveFlv,
            requested_engine: RecorderEngine::BililiveFlv,
            fallback_reason: None,
            trigger: recording::AttemptTrigger::Auto,
            session_id: "embedded-off-session".into(),
            started_at: started,
            http_fallback: false,
            started_emitted: true,
            attempt_id: attempt_id.clone(),
            media_id,
            records_root: records.clone(),
            config: recording::AttemptConfigSnapshot::default(),
            native_report: Some(embedded_engine::NativeReportHandle::new(
                embedded_engine::NativeReport {
                    started: true,
                    opened_parts: vec![embedded_engine::NativeOpenPart {
                        path: part.clone(),
                        session_id: Some("upstream-session".into()),
                        opened_at: Some(started),
                    }],
                    closed_parts: vec![embedded_engine::NativePartRecord {
                        path: part.clone(),
                        has_media: Some(true),
                    }],
                    ..Default::default()
                },
            )),
            stop_incomplete: false,
            split: None,
        };
        let summary = b.finalize_recording_parts(&proc, false);
        assert_eq!(summary.valid_count, 1);
        assert_eq!(summary.total_bytes, 24);
        assert!(part.exists(), "the engine's final part name must be preserved");
        assert!(!output.exists(), "Off must not rename PART000 to the base name");
        let snap = b.snapshot();
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == recording::MediaFileOwner::attempt(attempt_id.clone()))
            .unwrap();
        assert_eq!(row.path, part.to_string_lossy());
        assert_eq!(row.segment_index, Some(0));
        assert_eq!(row.opened_at, started, "the PartOpened timestamp is retained");
        assert_eq!(row.state, recording::MediaFileState::Closed);
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        assert_eq!(attempt.media_files.len(), 1);
        assert_eq!(snap.recording.sessions[0].media_files.len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn ffmpeg_time_segments_become_final_media_rows_and_events() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7700, Some(RecorderEngine::Ffmpeg), false);
        let mut overrides = b.room_overrides(7700).unwrap();
        overrides.segment_mode = Some(RecorderSegmentMode::Time);
        overrides.segment_minutes = Some(30);
        b.set_room_overrides(7700, overrides).unwrap();
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7700, recording::AttemptTrigger::Manual)
            .unwrap();
        let (base, container, records_root) = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7700).expect("FFmpeg Time runtime is active");
            assert_eq!(proc.segment_mode, RecorderSegmentMode::Time);
            assert!(proc.media_id.is_empty(), "segmented attempts create rows per part");
            (
                proc.output.clone(),
                proc.output_container,
                proc.records_root.clone(),
            )
        };
        let part0 = ffmpeg_recorder::segment_output_path(&base, container, 0);
        let part1 = ffmpeg_recorder::segment_output_path(&base, container, 1);
        assert!(part0.to_string_lossy().contains("_part000."));
        assert!(part1.to_string_lossy().contains("_part001."));
        std::fs::write(&part0, vec![1u8; 40]).unwrap();
        std::fs::write(&part1, vec![2u8; 60]).unwrap();
        wait_until_child_exited(&b, 7700);
        assert_eq!(b.ffmpeg_reap_finished(), 1);

        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7700)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        assert_eq!(attempt.media_files.len(), 2);
        let rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == recording::MediaFileOwner::attempt(attempt.id.clone()))
            .collect();
        assert_eq!(rows.len(), 2);
        let first = rows.iter().find(|media| media.segment_index == Some(0)).unwrap();
        let second = rows.iter().find(|media| media.segment_index == Some(1)).unwrap();
        assert_eq!(first.path, part0.to_string_lossy());
        assert_eq!(second.path, part1.to_string_lossy());
        assert_eq!(first.size_bytes, 40);
        assert_eq!(second.size_bytes, 60);
        assert!(!base.exists(), "the reserved segment base must not be written");
        for part in [&part0, &part1] {
            let relative = part
                .strip_prefix(&records_root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let events = emitted.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|record| {
                        record.event.relative_path.as_deref() == Some(relative.as_str())
                            && record.event.event_type == "FileClosed"
                    })
                    .count(),
                1,
                "exactly one close event for {relative}"
            );
            assert_eq!(
                events
                    .iter()
                    .filter(|record| {
                        record.event.relative_path.as_deref() == Some(relative.as_str())
                            && record.event.event_type == "FileOpening"
                    })
                    .count(),
                1,
                "exactly one open event for {relative}"
            );
        }
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn mesio_time_segments_are_discovered_without_renaming() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7701, Some(RecorderEngine::Mesio), true);
        let mut overrides = b.room_overrides(7701).unwrap();
        overrides.segment_mode = Some(RecorderSegmentMode::Time);
        overrides.segment_minutes = Some(45);
        b.set_room_overrides(7701, overrides).unwrap();
        install_play_info_seam(&b);

        // Fallback of an already-started chain is not gated by auto_record.
        // Install the stop barrier before reaping so this segmentation test
        // does not also spawn an FFmpeg fallback process.
        b.ffmpeg_start_recording(7701, recording::AttemptTrigger::Auto)
            .unwrap();
        lock(&b.inner.ffmpeg_manual_stop).insert(7701, ());
        let base = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7701).expect("mesio Time runtime is active");
            assert_eq!(proc.segment_mode, RecorderSegmentMode::Time);
            assert!(proc.media_id.is_empty());
            proc.output.clone()
        };
        let part0 = crate::mesio::segment_output_path(&base, 0);
        let part1 = crate::mesio::segment_output_path(&base, 1);
        assert!(part0.to_string_lossy().ends_with("_part000.flv"));
        assert!(part1.to_string_lossy().ends_with("_part001.flv"));
        std::fs::write(&part0, vec![3u8; 25]).unwrap();
        std::fs::write(&part1, vec![4u8; 35]).unwrap();
        wait_until_child_exited(&b, 7701);
        assert_eq!(b.ffmpeg_reap_finished(), 1);

        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7701)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Mesio);
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        let rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == recording::MediaFileOwner::attempt(attempt.id.clone()))
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|media| media.path == part0.to_string_lossy()
            && media.segment_index == Some(0)
            && media.size_bytes == 25));
        assert!(rows.iter().any(|media| media.path == part1.to_string_lossy()
            && media.segment_index == Some(1)
            && media.size_bytes == 35));
        assert!(part0.is_file() && part1.is_file());
        assert!(!base.exists(), "mesio segment files are final under the part names");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn embedded_time_fallback_preserves_time_segmentation() {
        let (b, dir) = backend();
        let _missing_engine =
            embedded_engine::force_test_engine_dir(Some(&dir.join("missing-engine")));
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7702, Some(RecorderEngine::BililiveFlv), false);
        let mut overrides = b.room_overrides(7702).unwrap();
        overrides.segment_mode = Some(RecorderSegmentMode::Time);
        overrides.segment_minutes = Some(20);
        b.set_room_overrides(7702, overrides).unwrap();
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7702, recording::AttemptTrigger::Manual)
            .unwrap();
        let (base, container) = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7702).expect("FFmpeg fallback is active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::BililiveFlv);
            assert_eq!(proc.segment_mode, RecorderSegmentMode::Time);
            assert!(proc.media_id.is_empty());
            (proc.output.clone(), proc.output_container)
        };
        let part0 = ffmpeg_recorder::segment_output_path(&base, container, 0);
        std::fs::write(&part0, vec![5u8; 64]).unwrap();
        wait_until_child_exited(&b, 7702);
        assert_eq!(b.ffmpeg_reap_finished(), 1);
        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7702)
            .unwrap();
        assert_eq!(attempt.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(attempt.requested_engine, Some(recording::EngineKind::BililiveFlv));
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert!(attempt
            .fallback_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("engine_unavailable:")));
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == recording::MediaFileOwner::attempt(attempt.id.clone()))
            .unwrap();
        assert_eq!(row.path, part0.to_string_lossy());
        assert_eq!(row.segment_index, Some(0));
        assert_eq!(row.size_bytes, 64);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn explicit_ffmpeg_and_mesio_size_requests_start_the_host_splitter() {
        for engine in [RecorderEngine::Ffmpeg, RecorderEngine::Mesio] {
            let (b, dir) = backend();
            let mut settings = b.snapshot().settings;
            settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
            settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
            settings.records_dir = dir.join("records").to_string_lossy().into_owned();
            b.save_settings(settings).unwrap();
            add_live_room(&b, 7703, Some(engine), false);
            let mut overrides = b.room_overrides(7703).unwrap();
            overrides.segment_mode = Some(RecorderSegmentMode::Size);
            overrides.segment_size_mb = Some(128);
            b.set_room_overrides(7703, overrides).unwrap();
            install_play_info_seam(&b);
            b.ffmpeg_start_recording(7703, recording::AttemptTrigger::Manual)
                .unwrap();
            {
                let active = lock(&b.inner.ffmpeg_active);
                let proc = active.get(&7703).expect("size runtime is active");
                assert_eq!(proc.engine, engine);
                assert_eq!(proc.segment_mode, RecorderSegmentMode::Size);
                assert!(proc.uses_part_files(), "Size uses _partNNN final names");
                assert!(proc.split.is_some(), "the host FLV splitter is attached");
            }
            let snap = b.snapshot();
            let attempt = snap
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.room_id == 7703)
                .unwrap();
            assert_eq!(attempt.engine, recording::EngineKind::from(engine));
            assert_eq!(
                attempt.requested_engine,
                Some(recording::EngineKind::from(engine))
            );
            assert!(
                attempt.warnings.iter().all(|warning| !warning.contains("关闭分段")),
                "Size must not be degraded: {:?}",
                attempt.warnings
            );
            // The fake binary emits no FLV: the splitter reports the fatal
            // header error, produces no parts, and the attempt fails with
            // NoMedia (a real engine would have streamed media here).
            lock(&b.inner.room_cache).get_mut(&7703).unwrap().live_status = 0;
            wait_until_child_exited(&b, 7703);
            wait_until_split_finished(&b, 7703);
            assert_eq!(b.ffmpeg_reap_finished(), 1);
            let snap = b.snapshot();
            let attempt = snap
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.room_id == 7703)
                .unwrap();
            assert_eq!(attempt.state, recording::AttemptState::Failed);
            assert_eq!(attempt.end_cause, Some(recording::AttemptEndCause::NoMedia));
            assert_eq!(snap.recording.attempts.len(), 1, "no fallback attempt was needed");
            assert!(snap.recording.media_files.is_empty());
            assert!(lock(&b.inner.ffmpeg_active).is_empty());
            assert!(
                !dir.join("records").join(".loom-split").exists(),
                "no hidden intermediate directories for an FLV target"
            );
            b.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(windows)]
    #[test]
    fn embedded_size_fallback_to_ffmpeg_keeps_size_and_uses_the_host_splitter() {
        let (b, dir) = backend();
        let _missing_engine =
            embedded_engine::force_test_engine_dir(Some(&dir.join("missing-engine")));
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.records_dir = dir.join("records").to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7704, Some(RecorderEngine::BililiveFlv), false);
        let mut overrides = b.room_overrides(7704).unwrap();
        overrides.segment_mode = Some(RecorderSegmentMode::Size);
        overrides.segment_size_mb = Some(256);
        b.set_room_overrides(7704, overrides).unwrap();
        install_play_info_seam(&b);

        b.ffmpeg_start_recording(7704, recording::AttemptTrigger::Manual)
            .unwrap();
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7704).expect("FFmpeg fallback is active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::BililiveFlv);
            assert_eq!(
                proc.segment_mode,
                RecorderSegmentMode::Size,
                "an embedded Size fallback keeps Size through the host splitter"
            );
            assert!(proc.split.is_some(), "the fallback FFmpeg run is split on the host");
        }
        let snap = b.snapshot();
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.room_id == 7704)
            .unwrap();
        assert_eq!(attempt.trigger, recording::AttemptTrigger::Fallback);
        assert!(
            attempt
                .fallback_reason
                .as_deref()
                .is_some_and(|reason| reason.starts_with("engine_unavailable:")),
            "{:?}",
            attempt.fallback_reason
        );
        assert!(
            attempt
                .warnings
                .iter()
                .all(|warning| !warning.contains("按大小分段") && !warning.contains("关闭分段")),
            "Size fallback must not degrade: {:?}",
            attempt.warnings
        );
        assert!(
            snap.recording
                .attempts
                .iter()
                .all(|attempt| attempt.warnings.iter().all(|warning| !warning.contains("关闭分段")))
        );
        assert!(!snap
            .inbox
            .items
            .iter()
            .any(|item| item.title == "分段模式已降级"));
        // The fake recorder writes no output; finish the run without fallback.
        lock(&b.inner.room_cache).get_mut(&7704).unwrap().live_status = 0;
        wait_until_child_exited(&b, 7704);
        wait_until_split_finished(&b, 7704);
        assert_eq!(b.ffmpeg_reap_finished(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn manual_cut_is_rejected_for_process_engines_and_missing_rooms() {
        let (b, dir) = backend();
        assert!(b.cut_recording(7705).unwrap_err().contains("当前没有在录制"));
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7705, Some(RecorderEngine::Ffmpeg), false);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7705, recording::AttemptTrigger::Manual)
            .unwrap();
        let err = b.cut_recording(7705).unwrap_err();
        assert!(err.contains("手动切割"), "{err}");
        assert!(err.contains("不支持"), "{err}");
        assert!(err.contains("内嵌录播姬"), "{err}");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_recovery_is_skipped_while_the_supervisor_is_running() {
        let (b, dir) = backend();
        let records = dir.join("embedded-recovery");
        std::fs::create_dir_all(&records).unwrap();
        let part = records.join("live_PART000.flv");
        let final_path = records.join("live.flv");
        std::fs::write(&part, vec![3u8; 64]).unwrap();
        let mut settings = b.snapshot().settings;
        settings.records_dir = records.to_string_lossy().into_owned();

        // A running supervisor may have an embedded writer actively appending
        // this part. The scan must not rename it mid-write, even though the
        // file is visible on disk.
        lock(&b.inner.recorder).cached.running = true;
        b.recover_embedded_parts(&settings);
        assert!(part.exists(), "active part was renamed during recovery");
        assert!(!final_path.exists(), "active part was promoted during recovery");

        // Recovery is attempted once per process. A later supervisor restart in
        // the same process must not scan either, because a manual/detached
        // native writer could still hold files outside the supervisor maps.
        lock(&b.inner.recorder).cached.running = false;
        b.recover_embedded_parts(&settings);
        assert!(part.exists(), "the process's one recovery attempt ran twice");
        assert!(!final_path.exists());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);

        // A fresh process (fresh backend) with no active runtime still recovers
        // leftovers on its first supervisor start.
        let (fresh, fresh_dir) = backend();
        let fresh_records = fresh_dir.join("embedded-recovery-fresh");
        std::fs::create_dir_all(&fresh_records).unwrap();
        let fresh_part = fresh_records.join("live_PART000.flv");
        let fresh_empty = fresh_records.join("live_PART001.flv");
        let fresh_final = fresh_records.join("live.flv");
        std::fs::write(&fresh_part, vec![4u8; 64]).unwrap();
        std::fs::write(&fresh_empty, Vec::<u8>::new()).unwrap();
        let mut fresh_settings = fresh.snapshot().settings;
        fresh_settings.records_dir = fresh_records.to_string_lossy().into_owned();
        fresh.recover_embedded_parts(&fresh_settings);
        assert!(fresh_part.exists(), "first-start recovery must preserve final part names");
        assert!(!fresh_empty.exists(), "recovery should remove zero-byte empty parts");
        assert!(!fresh_final.exists(), "recovery must not rename parts to the old base name");
        fresh.shutdown();
        let _ = std::fs::remove_dir_all(&fresh_dir);
    }

    #[test]
    fn external_bililive_webhook_events_populate_the_domain_store_without_a_local_engine() {
        let (b, dir) = backend();
        let before = b.snapshot();
        assert_eq!(before.settings.recorder_engine, RecorderEngine::Ffmpeg);
        assert!(!before.recorder.running, "external events must not require a local recording engine");
        let event = |id: &str, kind: &str, relative: Option<&str>| {
            let mut data = serde_json::Map::new();
            data.insert("SessionId".into(), json!("v2-domain-session"));
            if let Some(relative) = relative {
                data.insert("RelativePath".into(), json!(relative));
                data.insert("FileSize".into(), json!(2048));
            }
            json!({
                "version": 3,
                "id": id,
                "type": kind,
                "occurredAt": "2026-12-26T12:00:00Z",
                "room": {"number": 5440, "name": "主播", "title": "标题"},
                "data": Value::Object(data),
            })
        };
        for (id, kind, relative) in [
            ("v2-dom-1", "recording.started", None),
            ("v2-dom-2", "recording.output.opened", Some("5440/one.flv")),
            ("v2-dom-3", "recording.output.closed", Some("5440/one.flv")),
            ("v2-dom-4", "recording.stopped", None),
        ] {
            b.inner
                .clone()
                .ingest_webhook(crate::webhook::WEBHOOK_PATH, event(id, kind, relative))
                .unwrap();
        }
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1);
        let session = &snap.recording.sessions[0];
        assert_eq!(session.room_id, 5440);
        assert_eq!(session.state, recording::LiveSessionState::Ended);
        assert_eq!(snap.recording.attempts.len(), 1);
        assert_eq!(snap.recording.attempts[0].engine, recording::EngineKind::Bililive);
        assert_eq!(snap.recording.attempts[0].state, recording::AttemptState::Completed);
        assert_eq!(snap.recording.media_files.len(), 1);
        assert_eq!(snap.recording.media_files[0].state, recording::MediaFileState::Closed);
        assert_eq!(snap.recording.media_files[0].size_bytes, 2048);
        assert!(snap.recording.rooms.iter().any(|room| room.room_id == 5440));

        // Legacy endpoint aliases are still the recorder's provider boundary.
        let mut legacy_event = event("legacy-path-domain", "recording.started", None);
        legacy_event["data"]["SessionId"] = json!("legacy-path-session");
        b.inner
            .clone()
            .ingest_webhook(crate::webhook::LEGACY_WEBHOOK_PATH, legacy_event)
            .unwrap();
        assert_eq!(b.snapshot().recording.sessions.len(), 2, "legacy recorder endpoints also feed the external webhook adapter");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stopping_the_local_engine_does_not_finalize_external_webhook_sessions() {
        let (b, dir) = backend();
        assert_eq!(b.snapshot().settings.recorder_engine, RecorderEngine::Ffmpeg);
        let payload = json!({
            "version": 3,
            "id": "external-stop-domain-start",
            "type": "recording.started",
            "room": {"number": 5440, "name": "主播", "title": "标题"},
            "data": {"SessionId": "external-stop-domain-session"},
        });
        b.inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload)
            .unwrap();
        let before = b.snapshot();
        assert_eq!(before.recording.sessions[0].state, recording::LiveSessionState::Live);
        assert_eq!(before.recording.attempts[0].state, recording::AttemptState::Running);
        b.stop_recorder();
        let after = b.snapshot();
        let session = after.recording.sessions.iter().find(|session| session.room_id == 5440).unwrap();
        assert_eq!(session.state, recording::LiveSessionState::Live);
        assert_eq!(after.recording.attempts[0].state, recording::AttemptState::Running);
        let sessions_after_stop = after.recording.sessions.len();
        b.inner
            .clone()
            .ingest_webhook(
                crate::webhook::WEBHOOK_PATH,
                json!({
                    "version": 3,
                    "id": "late-after-stop",
                    "type": "recording.started",
                    "room": {"number": 5440, "name": "主播", "title": "标题"},
                    "data": {"SessionId": "late-after-stop-session"},
                }),
            )
            .unwrap();
        assert_eq!(
            b.snapshot().recording.sessions.len(),
            sessions_after_stop + 1,
            "stopping the local engine must not stop external BililiveRecorder event ingestion"
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maintenance_timer_settles_a_stale_ending_session_without_more_webhooks() {
        let (b, dir) = backend();
        assert_eq!(b.snapshot().settings.recorder_engine, RecorderEngine::Ffmpeg);
        let payload = |id: &str, kind: &str, relative: Option<&str>| json!({
            "version": 3,
            "id": id,
            "type": kind,
            "room": {"number": 5440, "name": "主播", "title": "标题"},
            "data": {
                "SessionId": "timer-session",
                "RelativePath": relative,
            },
        });
        for (id, kind, relative) in [
            ("timer-1", "recording.started", None),
            ("timer-2", "recording.output.opened", Some("5440/not-closed.flv")),
            ("timer-3", "recording.stopped", None),
        ] {
            b.inner
                .clone()
                .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload(id, kind, relative))
                .unwrap();
        }
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            assert_eq!(store.sessions[0].state, recording::LiveSessionState::Ending);
            store.sessions[0].updated_at = now() - chrono::Duration::seconds(300);
            store.save(&b.inner.data_dir).unwrap();
        }
        spawn_recording_maintenance_with_interval(
            Arc::downgrade(&b.inner),
            Duration::from_millis(20),
        );
        let mut settled = false;
        for _ in 0..100 {
            let snap = b.snapshot();
            if snap.recording.sessions.first().is_some_and(|session| {
                session.state == recording::LiveSessionState::Ended
            }) {
                settled = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(settled, "maintenance timer must finalize stale Ending sessions");
        let snap = b.snapshot();
        assert_eq!(snap.recording.attempts[0].state, recording::AttemptState::Failed);
        assert_eq!(snap.recording.media_files[0].state, recording::MediaFileState::Failed);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_backend_on_same_data_dir_is_rejected_and_lock_is_released_on_drop() {
        let (b, dir) = backend();
        let err = Backend::open(&dir).err().expect("second instance must be rejected");
        assert!(err.contains("占用") || err.contains("另一个"), "{err}");
        b.shutdown();
        drop(b);
        let reopened = Backend::open(&dir).expect("lock must be released with the first Backend");
        reopened.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_internal_ffmpeg_path_carries_a_trusted_records_root() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        let room_root = dir.join("room-output");
        let payload = json!({
            "version": 3,
            "type": "recording.output.closed",
            "id": "internal-root-event",
            "room": {"number": 5440, "name": "test", "title": "title"},
            "data": {"SessionId": "sess-root", "RelativePath": "5440/a.flv", "FileSize": 10},
            "_loomRecordsRoot": room_root.to_string_lossy(),
        });
        b.inner
            .clone()
            .ingest_webhook("/webhook/internal-ffmpeg", payload.clone())
            .unwrap();
        let event = emitted
            .lock()
            .unwrap()
            .last()
            .expect("internal event published")
            .event
            .clone();
        assert_eq!(event.records_root.as_deref(), Some(room_root.to_string_lossy().as_ref()));
        let global = PathBuf::from(&b.snapshot().settings.records_dir);
        assert_eq!(
            crate::automation::event_file_path(&event, &global),
            Some(room_root.join("5440").join("a.flv"))
        );
        // A public webhook with the same reserved key must not gain the
        // trusted root and falls back to the global records directory.
        let mut external = payload;
        external["id"] = json!("external-root-event");
        external["type"] = json!("recording.output.closed");
        b.inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, external)
            .unwrap();
        let external_event = emitted
            .lock()
            .unwrap()
            .last()
            .expect("external event published")
            .event
            .clone();
        assert_eq!(external_event.records_root, None);
        assert_eq!(
            crate::automation::event_file_path(&external_event, &global),
            Some(global.join("5440").join("a.flv"))
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn global_settings_cannot_silently_invalidate_a_room_time_window() {
        let (b, dir) = backend();
        let mut initial = b.snapshot().settings;
        initial.recorder_handle_time_start = "00:00".into();
        initial.recorder_handle_time_end = "23:59".into();
        b.save_settings(initial).unwrap();
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            store.rooms.push(recording::Room::new(5440, true, now()));
            store.save(&b.inner.data_dir).unwrap();
        }
        b.set_room_overrides(5440, recording::RoomOverrides {
            handle_time_start: Some("01:00".into()),
            ..Default::default()
        }).unwrap();
        let mut cleared = b.snapshot().settings;
        cleared.recorder_handle_time_start.clear();
        cleared.recorder_handle_time_end.clear();
        let err = b.save_settings(cleared).unwrap_err();
        assert!(err.contains("5440"), "{err}");
        assert!(err.contains("配置无效") || err.contains("时段"), "{err}");
        // The rejected settings were not applied.
        assert_eq!(b.snapshot().settings.recorder_handle_time_start, "00:00");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_recovers_running_tasks_and_persists_state() {
        let dir = std::env::temp_dir().join(format!("blt-recover-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Settings::for_dir(&dir);
        s.auto_start_webhook = false;
        write_json(&settings_path(&dir), &s).unwrap();
        let mut task = TaskSnapshot::new(TaskSpec::HotProgress(HotProgressSpec {
            input: "a.xml".into(), output: "a.png".into(), width: 200, height: 40,
            interval_seconds: 1.0, duration_seconds: 10.0, color: "#ffffff".into(), fill_color: "#333333".into(), overwrite: false,
        }), false);
        task.status = TaskStatus::Running;
        write_json(&tasks_path(&dir), &TasksFile { tasks: vec![task] }).unwrap();
        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert_eq!(snap.tasks.len(), 1);
        assert_eq!(snap.tasks[0].status, TaskStatus::Failed);
        assert!(snap.tasks[0].error.as_deref().unwrap().contains("中断"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_backup_requires_schema_or_raw_settings_and_validates() {
        let (b, dir) = backend();
        let exported = b.export_settings().unwrap();
        let parsed = b.import_settings(&exported).unwrap();
        assert_eq!(parsed.max_concurrent, 2);
        assert!(b.import_settings("{\"schema\":\"other\",\"settings\":{}}").is_err());
        assert!(b.import_settings("{not json").is_err());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = b;
    }

    #[test]
    fn presets_upsert_by_name_and_delete() {
        let (b, dir) = backend();
        let encode = EncodeOptions::default();
        let p = b.save_encode_preset("测试", encode.clone()).unwrap();
        let mut changed = encode;
        changed.quality = QualityMode::Crf { value: 18 };
        let p2 = b.save_encode_preset("测试", changed.clone()).unwrap();
        assert_eq!(p.id, p2.id);
        assert_eq!(b.snapshot().presets.encodes.iter().filter(|p| p.name == "测试").count(), 1);
        let deleted_id = p.id.clone();
        b.delete_encode_preset(&deleted_id).unwrap();
        assert!(b.snapshot().presets.encodes.iter().all(|x| x.id != deleted_id));
        let dp = b.save_danmaku_preset("我的弹幕", DanmakuOptions::default()).unwrap();
        b.delete_danmaku_preset(&dp.id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validation_catches_bad_tasks_and_rules() {
        let (b, dir) = backend();
        let bad_audio = TaskSpec::AudioExtract(AudioExtractSpec {
            input: "a.mp4".into(), output: "b.mp3".into(), format: AudioFormat::Flac, bitrate_kbps: Some(128), overwrite: false,
        });
        assert!(b.add_task(bad_audio).is_err());
        let bad_upload = TaskSpec::Upload(UploadSpec {
            files: vec![], title: String::new(), desc: String::new(), tags: String::new(), tid: 171, copyright: 1,
            source: String::new(), cover: String::new(), account_id: String::new(), account: String::new(), submit: "app".into(),
            dynamic: String::new(), no_reprint: false, only_self: false, dtime: 0, append_to: String::new(), append_only: false, line: String::new(), limit: 3,
        });
        assert!(b.add_task(bad_upload).is_err());
        let rule = AutomationRule {
            id: String::new(), name: "x".into(), enabled: true, event_type: "FileClosed".into(), room_id: None,
            title_contains: String::new(), created_at: now(),
            action: RuleAction::Sync { destination: String::new(), recursive: true, conflict: SyncConflict::Skip },
        };
        assert!(b.save_rule(rule).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn successful_task_creates_follow_up_durably() {
        let (b, dir) = backend();
        let mut xml = String::from(r#"<?xml version="1.0"?><i>"#);
        for i in 0..6 {
            xml.push_str(&format!(r#"<d p="{}.0,1,25,0,0,0,0,0">弹幕</d>"#, i + 1));
        }
        xml.push_str("</i>");
        let input = dir.join("follow.xml");
        std::fs::write(&input, xml).unwrap();
        let png = dir.join("follow.png");
        let sync_dest = dir.join("mirror");
        std::fs::create_dir_all(&sync_dest).unwrap();
        let first = TaskSpec::HotProgress(HotProgressSpec {
            input: input.to_string_lossy().into(), output: png.to_string_lossy().into(),
            width: 320, height: 40, interval_seconds: 1.0, duration_seconds: 10.0,
            color: "#ffffff".into(), fill_color: "#333333".into(), overwrite: false,
        });
        let next = TaskSpec::Sync(SyncSpec {
            source: input.to_string_lossy().into(), destination: sync_dest.to_string_lossy().into(),
            recursive: false, conflict: SyncConflict::Overwrite,
        });
        let _created = b.add_task_with_follow_up(first, Some(next)).unwrap();
        let started = std::time::Instant::now();
        loop {
            let tasks = b.snapshot().tasks;
            if tasks.len() == 2 && tasks.iter().all(|t| t.status.is_terminal()) {
                assert_eq!(tasks[0].status, TaskStatus::Succeeded, "first: {:?}", tasks[0].error);
                assert_eq!(tasks[1].status, TaskStatus::Succeeded, "follow-up: {:?}", tasks[1].error);
                assert!(!tasks[1].automated, "a manual task's follow-up keeps the manual source");
                assert_eq!(tasks[1].spec.kind(), TaskKind::Sync);
                assert!(tasks[0].follow_up.is_some());
                assert!(png.is_file());
                assert!(sync_dest.join("follow.xml").is_file());
                break;
            }
            assert!(started.elapsed() < std::time::Duration::from_secs(10), "follow-up chain did not finish: {tasks:?}");
            std::thread::sleep(std::time::Duration::from_millis(40));
        }
        let _ = b;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_templates_upsert_by_name_validate_and_do_not_touch_other_presets() {
        let (b, dir) = backend();
        let before_encodes = b.snapshot().presets.encodes.len();
        let template = UploadTemplate {
            name: "读评论模板".into(),
            title: "【录播】{标题}".into(),
            desc: "简介模板".into(),
            tags: "录播,读评论".into(),
            tid: 171,
            copyright: 1,
            source: String::new(),
            submit: "app".into(),
            dynamic: "今晚读评论".into(),
            no_reprint: true,
            only_self: false,
            limit: 3,
            ..UploadTemplate::default()
        };
        let saved = b.save_upload_template(" 读评论模板 ", template.clone()).unwrap();
        assert_eq!(saved.name, "读评论模板");
        assert!(!saved.id.is_empty());
        assert!(saved.created_at.timestamp() > 0);
        let mut changed = saved.clone();
        changed.tags = "录播,读评论,新版".into();
        let updated = b.save_upload_template("读评论模板", changed).unwrap();
        assert_eq!(updated.id, saved.id, "same name must upsert instead of duplicating");
        assert_eq!(updated.tags, "录播,读评论,新版");
        {
            let snap = b.snapshot();
            assert_eq!(snap.presets.uploads.len(), 1);
            assert_eq!(snap.presets.encodes.len(), before_encodes);
            assert_eq!(snap.presets.danmakus.len(), 1);
        }
        // Persisted across reopen.
        drop(b);
        let reopened = Backend::open(&dir).unwrap();
        assert_eq!(reopened.snapshot().presets.uploads[0].tags, "录播,读评论,新版");
        assert!(reopened.save_upload_template("", template.clone()).is_err());
        let mut bad = template.clone();
        bad.copyright = 2;
        bad.source.clear();
        assert!(reopened.save_upload_template("转载缺来源", bad).unwrap_err().contains("来源"));
        let mut too_long = template;
        too_long.dynamic = "长".repeat(2001);
        assert!(reopened.save_upload_template("超长动态", too_long).unwrap_err().contains("2000"));
        reopened.delete_upload_template(&saved.id).unwrap();
        assert!(reopened.snapshot().presets.uploads.is_empty());
        assert!(reopened.delete_upload_template(&saved.id).is_err());
        reopened.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_start_transition_ignores_baseline_and_already_live_rooms() {
        let room = |id: u32, live_status: u8| LiveRoomInfo {
            room_id: id, short_id: 0, uid: 100 + id as u64, uname: format!("主播{id}"),
            title: format!("标题{id}"), area: "电台".into(), live_status, online: 1, cover: String::new(),
            live_started_at: None,
        };
        let mut previous = HashMap::new();
        previous.insert(1, room(1, 0)); // round/off -> live below: notify
        previous.insert(2, room(2, 1)); // was live, stays live: no
        previous.insert(4, room(4, 1)); // ends below: no
        let mut current = previous.clone();
        current.insert(1, room(1, 1));
        current.insert(3, room(3, 1)); // first seen (baseline): no
        current.insert(4, room(4, 0));
        let transitions = live_start_transitions(&previous, &current);
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].room_id, 1);
        assert_eq!(transitions[0].uname, "主播1");
        // Missed polls: previously seen not-live, now live still notifies.
        let mut later = current.clone();
        later.insert(1, room(1, 2));
        later.insert(2, room(2, 0));
        let transitions = live_start_transitions(&current, &later);
        assert!(transitions.is_empty());
        let mut next = later.clone();
        next.insert(2, room(2, 1));
        let transitions = live_start_transitions(&later, &next);
        assert_eq!(transitions.iter().map(|r| r.room_id).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn old_settings_json_defaults_new_notification_result_filters_to_enabled() {
        let old: Settings = serde_json::from_str(
            r#"{"output_dir":"C:/out","records_dir":"C:/rec","downloads_dir":"C:/dl"}"#,
        )
        .unwrap();
        assert!(old.notify_task_success && old.notify_task_failure && old.notify_task_cancelled);
        assert!(!old.notify_live_start);
        assert!(!old.notify_subscription_new);
        assert_eq!(old.notify_task_kinds.len(), 12, "old settings default to all task kinds");
        assert!(!old.notify_task_finished, "master switch keeps its old default (off)");
    }

    #[test]
    fn legacy_bililive_engine_setting_maps_to_ffmpeg_and_removed_fields_are_ignored() {
        let old: Settings = serde_json::from_str(
            r#"{
                "output_dir":"C:/out","records_dir":"C:/rec","downloads_dir":"C:/dl",
                "recorder_engine":"bililive",
                "recorder_path":"C:/old/BililiveRecorder.Cli.exe",
                "recorder_v2_path":"C:/old/v2/BililiveRecorder.Cli.exe",
                "recorder_api_port":23571,
                "recorder_record_mode":"raw",
                "recorder_flv_split_on_script_tag":false,
                "recorder_flv_disable_split_annex_b":true,
                "recorder_flv_write_metadata":false,
                "recorder_danmaku_raw":true,
                "recorder_danmaku_superchat":false,
                "recorder_danmaku_gift":true,
                "recorder_danmaku_guard":false
            }"#,
        )
        .expect("old settings with removed v2 fields must still load");
        // The four `recorder_danmaku_*` content switches were reintroduced for
        // the session-bound capture, so old JSON values now load instead of
        // being ignored. Missing fields default to full content capture.
        assert!(old.recorder_danmaku_gift);
        assert!(!old.recorder_danmaku_guard);
        assert!(!old.recorder_danmaku_superchat);
        assert!(old.recorder_danmaku_raw);
        assert!(old.recorder_danmaku_room_change, "new switch defaults on");
        assert!(old.recorder_danmaku_server_timestamp, "new switch defaults on");
        assert!(!old.recorder_danmaku, "master enable stays off unless set");
        assert_eq!(old.recorder_engine, RecorderEngine::Ffmpeg, "old 'bililive' engine must map to FFmpeg");
        assert_eq!(old.recorder_engine.label(), "FFmpeg 内置录制器");
        assert_eq!(Settings::default().recorder_engine, RecorderEngine::Ffmpeg);
        assert_eq!(RecorderEngine::ALL.len(), 3);
        // The legacy engine family still tags external BililiveRecorder
        // attempts and historical domain records.
        assert_eq!(crate::recording::EngineKind::from(RecorderEngine::Ffmpeg), crate::recording::EngineKind::Ffmpeg);
    }

    #[test]
    fn legacy_bililive_v2_room_mirror_is_migrated_into_the_managed_pool() {
        let dir = std::env::temp_dir().join(format!("blt-v2-room-migration-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        write_json(&settings_path(&dir), &settings).unwrap();
        write_json(
            &legacy_v2_rooms_path(&dir),
            &vec![FfmpegManagedRoom {
                room_id: 5440,
                auto_record: true,
                name: "旧版录播姬房间".into(),
                title: "标题".into(),
                ..Default::default()
            }],
        )
        .unwrap();
        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert_eq!(snap.settings.recorder_engine, RecorderEngine::Ffmpeg);
        assert!(
            snap.recording.rooms.iter().any(|room| room.room_id == 5440 && room.auto_record),
            "legacy v2 rooms must survive the engine removal"
        );
        let migrated: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert!(migrated.iter().any(|room| room.room_id == 5440 && room.auto_record));
        assert!(legacy_v2_rooms_path(&dir).is_file(), "the legacy file must not be deleted on upgrade");
        // Removing a migrated room must stick: the untouched legacy file must
        // not be re-imported on the next launch.
        b.remove_room(5440).unwrap();
        b.shutdown();
        drop(b);
        let reopened = Backend::open(&dir).unwrap();
        assert!(
            reopened.snapshot().recording.rooms.iter().all(|room| room.room_id != 5440),
            "a removed migrated room must not be resurrected from the legacy mirror"
        );
        let migrated: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert!(migrated.iter().all(|room| room.room_id != 5440));
        assert!(legacy_v2_rooms_path(&dir).is_file(), "the legacy file must not be deleted on upgrade");
        reopened.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subscription_new_items_notification_lists_titles_and_is_capped() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.notification_channels.clear();
        let items: Vec<crate::subscription::ArchiveItem> = (1..=9)
            .map(|i| crate::subscription::ArchiveItem {
                bvid: format!("BV10000000{i:02}"),
                title: format!("第{i}期 · 读评论"),
                ctime: 0,
                duration: 0,
            })
            .collect();
        b.notify_new_subscription_items("读评论合集", &items, &settings);
        let snap = b.snapshot();
        let n = snap.inbox.items.last().expect("subscription notification in inbox");
        assert_eq!(n.tone, "info");
        assert_eq!(n.title, "订阅更新 · 读评论合集 · 9 个新稿已加入下载");
        assert!(n.body.contains("1. 第1期 · 读评论（BV1000000001）"), "{}", n.body);
        assert!(n.body.contains("8. 第8期 · 读评论（BV1000000008）"), "{}", n.body);
        assert!(!n.body.contains("第9期"), "body should cap the item list at 8: {}", n.body);
        assert!(n.body.contains("…另有 1 个新稿"), "{}", n.body);
        // Empty batches (baseline/failed queue) must never create a notification.
        let before = b.snapshot().inbox.items.len();
        b.notify_new_subscription_items("读评论合集", &[], &settings);
        assert_eq!(b.snapshot().inbox.items.len(), before);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn paused_queue_holds_new_tasks_until_resumed() {
        let (b, dir) = backend();
        b.set_queue_paused(true);
        assert!(b.queue_paused());
        let xml = dir.join("paused.xml");
        let mut body = String::from("<?xml version=\"1.0\"?><i>");
        for i in 1..=6 {
            body.push_str(&format!("<d p=\"{}.0,1,25,0,0,0,0,0\">弹幕</d>", i));
        }
        body.push_str("</i>");
        std::fs::write(&xml, body).unwrap();
        let png = dir.join("paused.png");
        let task = b
            .add_task(TaskSpec::HotProgress(HotProgressSpec {
                input: xml.to_string_lossy().into(), output: png.to_string_lossy().into(),
                width: 320, height: 40, interval_seconds: 1.0, duration_seconds: 10.0,
                color: "#ffffff".into(), fill_color: "#333333".into(), overwrite: false,
            }))
            .unwrap();
        assert_eq!(task.status, TaskStatus::Queued);
        thread::sleep(Duration::from_millis(300));
        let held = b.snapshot().tasks.into_iter().find(|t| t.id == task.id).unwrap();
        assert_eq!(held.status, TaskStatus::Queued, "paused queue must not launch queued work");
        assert!(!png.exists(), "paused task must not have produced output");
        // Pausing again while already paused is a no-op and must not resume.
        b.set_queue_paused(true);
        assert!(b.queue_paused());
        b.set_queue_paused(false);
        assert!(!b.queue_paused());
        let started = std::time::Instant::now();
        loop {
            let status = b.snapshot().tasks.into_iter().find(|t| t.id == task.id).map(|t| t.status);
            if status == Some(TaskStatus::Succeeded) {
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "resumed task did not finish: {status:?}");
            thread::sleep(Duration::from_millis(30));
        }
        assert!(png.exists() && std::fs::metadata(&png).unwrap().len() > 0);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_webhook_route_ingests_workspace_file_and_unknown_providers_are_rejected() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = probe.local_addr().unwrap().port();
        drop(probe);
        let mut settings = b.snapshot().settings;
        settings.webhook_port = port;
        settings.auto_start_webhook = false;
        b.save_settings(settings).unwrap();
        let status = b.start_webhook().unwrap();
        assert!(status.running);
        let addr: std::net::SocketAddr = status.address.trim_start_matches("http://").split('/').next().unwrap().parse().unwrap();
        let records_dir = PathBuf::from(b.snapshot().settings.records_dir);
        let inside = records_dir.join("custom").join("part.mp4");
        let payload = json!({
            "event":"FileClosed", "filePath": inside.to_string_lossy(), "roomId": "5440",
            "time":"2026-12-26T12:00:00Z", "title":"自定义事件", "username":"测试主播"
        });
        let (code, body) = crate::webhook::post_local(addr, crate::webhook::CUSTOM_WEBHOOK_PATH, &payload).unwrap();
        assert_eq!(code, 200, "{body}");
        assert_eq!(body["ok"], true);
        let ev = emitted
            .lock()
            .unwrap()
            .last()
            .expect("custom event published")
            .event
            .clone();
        assert_eq!(ev.event_type, "FileClosed");
        assert_eq!(ev.room_id, Some(5440));
        assert_eq!(ev.room_name, "测试主播");
        assert_eq!(ev.title, "自定义事件");
        assert_eq!(ev.relative_path.as_deref(), Some("custom/part.mp4"));
        assert_eq!(ev.absolute_path.as_deref().map(Path::new), Some(inside.as_path()));
        {
            let ledger = lock(&b.inner.webhook_ledger);
            assert!(ledger.is_seen("custom", &ev.id), "accepted event must be recorded in the ledger");
            let entry = ledger.entries.iter().find(|entry| entry.id == ev.id).expect("custom ledger entry");
            assert_eq!(entry.source, "custom");
            assert_eq!(entry.event_type, "FileClosed");
            assert_eq!(entry.room_id, Some(5440));
        }
        // A blrec payload with an unsupported event type is rejected cleanly (no metadata fetch).
        let (code, body) = crate::webhook::post_local(addr, crate::webhook::BLREC_WEBHOOK_PATH, &json!({"type":"OtherEvent","data":{}})).unwrap();
        assert_eq!(code, 400, "{body}");
        assert_eq!(body["ok"], false);
        // Unknown paths stay 404 (ddtv/oneliverec are now real adapters and
        // have their own ingest tests below).
        let (code, _) = crate::webhook::post_local(addr, "/webhook/not-a-provider", &json!({})).unwrap();
        assert_eq!(code, 404);
        b.stop_webhook();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn automation_notify_external_send_is_background_and_failure_becomes_inbox_warning() {
        use std::io::{Read, Write};
        let (b, dir) = backend();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let receiver = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
            // Read the complete request (headers + content-length body) before
            // replying; dropping the socket with unread request bytes can turn
            // the response into a connection reset on Windows and flake.
            let mut data = Vec::new();
            let mut chunk = [0u8; 1024];
            loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                data.extend_from_slice(&chunk[..n]);
                if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..pos]);
                    let content_length = headers.lines().find_map(|line| {
                        line.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())
                    }).unwrap_or(0);
                    if data.len() >= pos + 4 + content_length {
                        break;
                    }
                }
            }
            // Keep the request in flight longer than the test's immediate
            // post-ingest assertions to prove ingestion does not wait for it.
            thread::sleep(Duration::from_millis(450));
            let body = "{\"ok\":false}";
            let _ = write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = stream.flush();
            let _ = stream.shutdown(std::net::Shutdown::Write);
        });
        let mut settings = b.snapshot().settings;
        settings.notify_webhook_url.clear();
        settings.notification_channels = vec![NotificationChannel::create(
            NotificationChannelKind::Wecom, "自动化失败渠道", &format!("http://{addr}/fail"), "", "",
        )];
        b.save_settings(settings).unwrap();
        let rule = AutomationRule {
            id: String::new(), name: "通知规则".into(), enabled: true, event_type: "FileClosed".into(),
            room_id: None, title_contains: String::new(), created_at: now(),
            action: RuleAction::Notify { title_template: "规则通知".into(), body_template: "{title}".into() },
        };
        b.save_rule(rule).unwrap();
        let started = std::time::Instant::now();
        let result = b.inner.ingest_webhook("/webhook/biloliverecorder", json!({
            "version":3, "id":"evt-auto-notify-1", "type":"recording.output.closed",
            "occurredAt":"2026-12-26T12:00:00Z",
            "room":{"number":5440,"name":"主播","title":"标题"},
            "data":{"RelativePath":"5440/a.flv"}
        }));
        assert!(result.is_ok(), "webhook ingest failed: {result:?}");
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_millis(350), "ingest blocked on slow external channel: {elapsed:?}");
        let immediate = b.snapshot();
        assert!(immediate.inbox.items.iter().any(|n| n.title == "规则通知"), "inbox notification missing: {:?}", immediate.inbox.items.iter().map(|n| &n.title).collect::<Vec<_>>());
        assert!(!immediate.inbox.items.iter().any(|n| n.title == "自动化通知未送达"), "failure warning must arrive asynchronously");
        let started = std::time::Instant::now();
        loop {
            if let Some(warning) = b.snapshot().inbox.items.into_iter().find(|n| n.title == "自动化通知未送达") {
                assert_eq!(warning.tone, "warning");
                assert!(warning.body.contains("规则通知") && warning.body.contains("自动化失败渠道") && warning.body.contains("HTTP 500"), "warning body: {}", warning.body);
                break;
            }
            assert!(started.elapsed() < Duration::from_secs(4), "automation failure warning did not appear");
            thread::sleep(Duration::from_millis(30));
        }
        receiver.join().unwrap();
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn execution_gates_block_upload_and_automation_sources_but_not_manual_tasks() {
        let paused = ExecutionGates::default();
        let repair = TaskSpec::Repair(RepairSpec {
            input: "a.flv".into(),
            output: "b.flv".into(),
            overwrite: false,
            ..Default::default()
        });
        let manual = TaskSnapshot::new(repair.clone(), false);
        assert_eq!(task_execution_blocked(&paused, &manual), None);

        let mut subscription = TaskSnapshot::new(repair.clone(), true);
        subscription.origin = Some("订阅 · 测试".into());
        let mut subscription_only = paused.clone();
        subscription_only.automation_paused = false;
        assert_eq!(
            task_execution_blocked(&subscription_only, &subscription),
            Some("稿件订阅自动处理已暂停")
        );
        let mut automation_task = TaskSnapshot::new(repair, true);
        automation_task.origin = Some("自动化规则".into());
        assert_eq!(
            task_execution_blocked(&paused, &automation_task),
            Some("自动化动作执行已暂停")
        );
        let upload = TaskSnapshot::new(upload_for("test-main", "main"), false);
        assert_eq!(
            task_execution_blocked(&paused, &upload),
            Some("B 站投稿上传已暂停")
        );
    }

    #[test]
    fn execution_gates_default_to_paused_and_keep_old_work_but_do_not_run_it() {
        let dir = std::env::temp_dir().join(format!("blt-execution-gates-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert!(snap.settings.execution.upload_paused, "upload must default to paused");
        assert!(snap.settings.execution.automation_paused, "automation must default to paused");
        assert!(snap.settings.execution.subscription_auto_paused, "subscription auto must default to paused");

        // New uploads are rejected with an explicit reason.
        let err = b.add_task(upload_for("test-main", "main")).unwrap_err();
        assert!(err.contains("暂停"), "{err}");

        // A queued upload left by an older version stays in the ledger but is
        // not picked by the scheduler.
        let queued = TaskSnapshot::new(upload_for("test-main", "main"), false);
        {
            let mut state = lock(&b.inner.tasks);
            state.tasks.push(queued.clone());
            b.inner.persist_tasks(&state.tasks);
        }
        b.inner.schedule();
        let snap = b.snapshot();
        let task = snap.tasks.iter().find(|task| task.id == queued.id).unwrap();
        assert_eq!(task.status, TaskStatus::Queued);
        assert!(task.stage.contains("暂停"), "stage should explain why the old task is waiting: {}", task.stage);

        // Automation rules still validate/store, and WebHook events are still
        // accepted, but no action or notification runs while paused.
        let rule = AutomationRule {
            id: String::new(),
            name: "暂停期规则".into(),
            enabled: true,
            event_type: "FileClosed".into(),
            room_id: None,
            title_contains: String::new(),
            created_at: now(),
            action: RuleAction::Notify {
                title_template: "暂停期规则通知".into(),
                body_template: "{title}".into(),
            },
        };
        b.save_rule(rule).unwrap();
        let ingest = b.inner.ingest_webhook(
            "/webhook/biloliverecorder",
            json!({
                "version": 3, "id": "evt-paused-rule-1", "type": "recording.output.closed",
                "occurredAt": "2026-12-26T12:00:00Z",
                "room": {"number": 5440, "name": "主播", "title": "标题"},
                "data": {"RelativePath": "5440/a.flv"}
            }),
        );
        assert!(ingest.is_ok(), "WebHook ingestion must stay available: {ingest:?}");
        let snap = b.snapshot();
        assert!(
            lock(&b.inner.webhook_ledger).is_seen("bililive_recorder", "evt-paused-rule-1"),
            "accepted events must still be recorded in the idempotency ledger while automation is paused"
        );
        assert!(
            snap.recording.sessions.iter().any(|session| session.room_id == 5440),
            "BililiveRecorder events must still map into the recording domain store while automation is paused"
        );
        assert!(snap.automation.runs.is_empty());
        assert!(snap.automation.processed.is_empty());
        assert!(!snap.inbox.items.iter().any(|item| item.title == "暂停期规则通知"));

        // Subscription checks (automatic or manual variants through the due
        // checker) do not queue downloads while the gate is on.
        {
            let mut store = lock(&b.inner.subscriptions);
            store.subscriptions.push(Subscription {
                id: "paused-sub".into(),
                name: "暂停期订阅".into(),
                url: "https://space.bilibili.com/1/lists/2?type=series".into(),
                kind: "series".into(),
                mid: 1,
                sub_id: 2,
                quality: "best".into(),
                account: String::new(),
                account_id: ANONYMOUS_ACCOUNT_ID.into(),
                download_dir: dir.to_string_lossy().into_owned(),
                enabled: true,
                baseline_done: true,
                seen: vec!["BV1".into()],
                last_checked: None,
                last_error: None,
                last_found: 0,
                created_at: now(),
            });
        }
        assert!(b.check_due_subscriptions(false).is_empty());
        assert!(b.check_due_subscriptions(true).is_empty());

        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subscription_options_update_without_resetting_baseline_or_seen_ids() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        let old_dir = dir.join("old download");
        let sub = Subscription {
            id: "sub-edit-test".into(), name: "测试合集".into(), url: "https://space.bilibili.com/1/lists/2?type=series".into(),
            kind: "series".into(), mid: 1, sub_id: 2, quality: "best".into(), account: "main".into(), account_id: String::new(), download_dir: old_dir.to_string_lossy().into(),
            enabled: true, baseline_done: true, seen: vec!["BV1".into(), "BV2".into()], last_checked: None,
            last_error: None, last_found: 2, created_at: now(),
        };
        {
            let mut store = lock(&b.inner.subscriptions);
            store.subscriptions.push(sub);
            let _ = b.persist_subscriptions(&store);
        }
        let new_dir = dir.join("new download");
        let new_display = new_dir.to_string_lossy().into_owned();
        b.set_subscription_options("sub-edit-test", "1080p", &new_display, "test-main").unwrap();
        let snap = b.snapshot();
        let edited = snap.subscriptions.iter().find(|s| s.id == "sub-edit-test").expect("edited subscription");
        assert_eq!(edited.quality, "1080p");
        assert_eq!(edited.download_dir, new_display);
        assert_eq!(edited.seen, vec!["BV1".to_string(), "BV2".to_string()], "editing options must not forget seen BVIDs");
        assert!(edited.baseline_done && edited.enabled && edited.last_found == 2 && edited.name == "测试合集");
        assert!(new_dir.is_dir(), "new download directory should be created");
        assert!(b.set_subscription_options("sub-edit-test", "lowest", &new_display, "test-main").unwrap_err().contains("清晰度"));
        assert!(b.set_subscription_options("sub-edit-test", "720p", "  ", "test-main").unwrap_err().contains("不能为空"));
        assert!(b.set_subscription_options("missing-id", "720p", &new_display, "main").is_err());
        assert_eq!(b.snapshot().subscriptions.iter().find(|s| s.id == "sub-edit-test").unwrap().quality, "1080p", "failed validation must not partially update");
        b.set_subscription_options("sub-edit-test", "highest", &new_display, "test-main").unwrap();
        assert_eq!(b.snapshot().subscriptions.iter().find(|s| s.id == "sub-edit-test").unwrap().quality, "best", "highest normalizes to best");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn subscription_option_persist_failure_rolls_back_memory_and_returns_error() {
        let (b, dir) = backend();
        add_test_account(&b, "main");
        let old_dir = dir.join("old download");
        let sub = Subscription {
            id: "sub-persist-fail".into(), name: "持久化失败".into(), url: "https://space.bilibili.com/1/lists/2?type=series".into(),
            kind: "series".into(), mid: 1, sub_id: 2, quality: "best".into(), account: "main".into(), account_id: String::new(), download_dir: old_dir.to_string_lossy().into(),
            enabled: true, baseline_done: true, seen: vec!["BV1".into()], last_checked: None,
            last_error: None, last_found: 0, created_at: now(),
        };
        {
            let mut store = lock(&b.inner.subscriptions);
            store.subscriptions.push(sub);
            let _ = b.persist_subscriptions(&store);
        }
        let path = subscriptions_path(&dir);
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap(); // force the next persist to fail (directory in place of file)
        let new_dir = dir.join("new download");
        let err = b.set_subscription_options("sub-persist-fail", "1080p", &new_dir.to_string_lossy(), "test-main").unwrap_err();
        assert!(err.contains("保存订阅失败"), "{err}");
        let snap = b.snapshot();
        let unchanged = snap.subscriptions.iter().find(|s| s.id == "sub-persist-fail").unwrap();
        assert_eq!(unchanged.quality, "best", "failed persist must roll back quality");
        assert_eq!(unchanged.download_dir, old_dir.to_string_lossy(), "failed persist must roll back download_dir");
        let _ = std::fs::remove_dir(&path);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_rename_moves_one_file_and_never_overwrites_or_escapes_directory() {
        let (b, dir) = backend();
        let first = dir.join("clip.mp4");
        let second = dir.join("other.mp4");
        std::fs::write(&first, b"first").unwrap();
        std::fs::write(&second, b"second").unwrap();
        let renamed = b.rename_library_file(&first.to_string_lossy(), " 新 名字.mp4 ").unwrap();
        assert_eq!(PathBuf::from(&renamed), dir.join("新 名字.mp4"));
        assert!(!first.exists() && std::fs::read(dir.join("新 名字.mp4")).unwrap() == b"first");
        assert!(b.rename_library_file(&renamed, "other.mp4").unwrap_err().contains("存在"));
        assert_eq!(std::fs::read(&second).unwrap(), b"second", "collision must leave both files intact");
        for bad in ["", "  ", "..", "sub/evil.mp4", "sub\\evil.mp4", "bad\nname.mp4", "C:escaped.mp4", "c:..\\x.mp4", "foo:stream.mp4"] {
            assert!(b.rename_library_file(&second.to_string_lossy(), bad).is_err(), "invalid name accepted: {bad:?}");
        }
        assert!(b.rename_library_file(&second.to_string_lossy(), "other.mp4").unwrap_err().contains("相同"));
        assert!(b.rename_library_file(&dir.to_string_lossy(), "newdir").is_err(), "directories must not be renamed");
        assert!(b.rename_library_file(&dir.join("missing.mp4").to_string_lossy(), "x.mp4").is_err());
        assert!(second.is_file() && std::fs::read(&second).unwrap() == b"second");
        // Extension changes are allowed because this is a plain file rename.
        let converted = b.rename_library_file(&second.to_string_lossy(), "renamed.flv").unwrap();
        assert_eq!(PathBuf::from(converted), dir.join("renamed.flv"));
        assert!(!second.exists());
        #[cfg(windows)]
        {
            let cased = b.rename_library_file(&dir.join("renamed.flv").to_string_lossy(), "RENAMED.FLV").unwrap();
            assert_eq!(PathBuf::from(&cased), dir.join("RENAMED.FLV"));
            assert!(dir.join("RENAMED.FLV").is_file());
        }
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_trash_moves_bytes_to_unique_app_trash_entries_and_rejects_directories() {
        let (b, dir) = backend();
        let clips = dir.join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        let source = clips.join("clip.mp4");
        std::fs::write(&source, b"trash-bytes").unwrap();
        let first = b.trash_library_file(&source.to_string_lossy()).unwrap();
        let first_path = PathBuf::from(&first);
        assert!(first_path.starts_with(dir.join("library-trash")), "{first}");
        assert!(first_path.file_name().unwrap().to_string_lossy().ends_with("-clip.mp4"));
        assert!(!source.exists(), "source must leave the library after trash move");
        assert_eq!(std::fs::read(&first_path).unwrap(), b"trash-bytes");
        // A second file with the same name must not overwrite the first trash entry.
        std::fs::write(&source, b"second-copy").unwrap();
        let second = b.trash_library_file(&source.to_string_lossy()).unwrap();
        assert_ne!(first, second);
        assert!(PathBuf::from(&second).is_file());
        assert_eq!(std::fs::read(&first_path).unwrap(), b"trash-bytes");
        assert!(b.trash_library_file(&clips.to_string_lossy()).unwrap_err().contains("普通素材文件"));
        assert!(b.trash_library_file(&clips.join("missing.mp4").to_string_lossy()).is_err());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_restore_returns_bytes_without_overwriting_and_rejects_foreign_paths() {
        let (b, dir) = backend();
        let clips = dir.join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        let source = clips.join("clip.mp4");
        std::fs::write(&source, b"original-bytes").unwrap();
        let trashed = b.trash_library_file(&source.to_string_lossy()).unwrap();
        b.restore_library_file(&trashed, &source.to_string_lossy()).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"original-bytes");
        assert!(!Path::new(&trashed).exists(), "restored entry must leave the trash");
        // Conflict: a new file at the original path is never overwritten.
        let trashed = b.trash_library_file(&source.to_string_lossy()).unwrap();
        std::fs::write(&source, b"new-current").unwrap();
        assert!(b.restore_library_file(&trashed, &source.to_string_lossy()).unwrap_err().contains("已存在"));
        assert_eq!(std::fs::read(&source).unwrap(), b"new-current");
        assert_eq!(std::fs::read(&trashed).unwrap(), b"original-bytes");
        // Only direct children of library-trash may be restored.
        let foreign = dir.join("outside.mp4");
        std::fs::write(&foreign, b"outside").unwrap();
        assert!(b.restore_library_file(&foreign.to_string_lossy(), &clips.join("restored.mp4").to_string_lossy()).unwrap_err().contains("library-trash"));
        assert_eq!(std::fs::read(&foreign).unwrap(), b"outside");
        // Once the conflicting file is removed, restoring succeeds.
        std::fs::remove_file(&source).unwrap();
        b.restore_library_file(&trashed, &source.to_string_lossy()).unwrap();
        assert_eq!(std::fs::read(&source).unwrap(), b"original-bytes");
        assert!(b.restore_library_file(&trashed, &source.to_string_lossy()).is_err(), "already restored entry is missing");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_trash_list_roundtrip_uses_metadata_and_tolerates_legacy_entries() {
        let (b, dir) = backend();
        let clips = dir.join("clips");
        std::fs::create_dir_all(&clips).unwrap();
        let source = clips.join("listed.mp4");
        std::fs::write(&source, b"listed-bytes").unwrap();
        let trashed = b.trash_library_file(&source.to_string_lossy()).unwrap();
        let entries = b.list_library_trash();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].trashed_path, trashed);
        assert_eq!(entries[0].name, "listed.mp4");
        assert_eq!(entries[0].original_path.as_deref(), Some(source.to_string_lossy().as_ref()));
        assert_eq!(entries[0].size_bytes, 12);
        b.restore_library_file(&entries[0].trashed_path, entries[0].original_path.as_deref().unwrap()).unwrap();
        assert!(b.list_library_trash().is_empty(), "sidecars must not be listed as trash items");
        assert!(source.is_file());
        // A hand-copied/legacy entry without a metadata sidecar is listed but
        // has no automatic original path; the UI requires manual handling.
        let trash_dir = dir.join("library-trash");
        std::fs::create_dir_all(&trash_dir).unwrap();
        let legacy = trash_dir.join("1700000000000-deadbeef-legacy clip.mp4");
        std::fs::write(&legacy, b"legacy").unwrap();
        let entries = b.list_library_trash();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "legacy clip.mp4");
        assert_eq!(entries[0].original_path, None);
        assert_eq!(entries[0].size_bytes, 6);
        b.restore_library_file(&entries[0].trashed_path, &clips.join("manual-restore.mp4").to_string_lossy()).unwrap();
        assert_eq!(std::fs::read(clips.join("manual-restore.mp4")).unwrap(), b"legacy");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_no_replace_fails_without_changing_source_or_existing_target() {
        let dir = std::env::temp_dir().join(format!("blt-move-no-replace-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.bin");
        let target = dir.join("target.bin");
        std::fs::write(&source, b"new-from-trash").unwrap();
        std::fs::write(&target, b"existing-original").unwrap();
        let err = move_no_replace(&source, &target).unwrap_err();
        assert!(err.contains("存在"), "unexpected no-replace error: {err}");
        assert_eq!(std::fs::read(&source).unwrap(), b"new-from-trash", "source must survive a refused move");
        assert_eq!(std::fs::read(&target).unwrap(), b"existing-original", "existing target must never be replaced");
        // With a free destination the same helper moves the bytes atomically.
        let free = dir.join("moved.bin");
        move_no_replace(&source, &free).unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&free).unwrap(), b"new-from-trash");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn move_no_replace_supports_paths_longer_than_max_path() {
        let root = std::env::temp_dir().join(format!("blt-long-move-{}", uuid::Uuid::new_v4()));
        let mut dir = root.clone();
        for i in 0..12 {
            dir = dir.join(format!("segment-{i:02}-padding-abcdefgh"));
        }
        std::fs::create_dir_all(&dir).unwrap();
        let source = dir.join("source.bin");
        let target = dir.join("target.bin");
        assert!(source.to_string_lossy().len() > 260, "test path should exceed MAX_PATH: {}", source.display());
        std::fs::write(&source, b"long-path-bytes").unwrap();
        move_no_replace(&source, &target).unwrap();
        assert!(!source.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"long-path-bytes");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn webhook_blacklist_matches_room_ids_wildcards_and_separators() {
        assert!(!webhook_room_blacklisted("", Some(5440)));
        assert!(webhook_room_blacklisted("123, 5440；999", Some(5440)));
        assert!(webhook_room_blacklisted("123，5440;999", Some(5440)));
        assert!(!webhook_room_blacklisted("123,5441", Some(5440)));
        assert!(webhook_room_blacklisted("*", Some(5440)));
        assert!(webhook_room_blacklisted("*", None), "wildcard also ignores room-less events");
        assert!(!webhook_room_blacklisted("5440", None));
    }

    #[test]
    fn webhook_blacklist_drops_event_before_ledger_and_rules() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.webhook_blacklist = "5440, 6000".into();
        b.save_settings(settings).unwrap();
        let payload = |id: &str, room: u32| json!({
            "version": 3, "id": id, "type": "recording.output.closed",
            "occurredAt": "2026-12-26T12:00:00Z",
            "room": {"number": room, "name": "主播", "title": "标题"},
            "data": {"RelativePath": format!("{room}/a.flv")}
        });
        let result = b.inner.clone().ingest_webhook(crate::webhook::WEBHOOK_PATH, payload("evt-blacklisted", 5440));
        assert!(result.unwrap().contains("黑名单"));
        assert!(
            lock(&b.inner.webhook_ledger).entries.is_empty(),
            "blacklisted events must not enter the ledger"
        );
        let result = b.inner.clone().ingest_webhook(crate::webhook::LEGACY_WEBHOOK_PATH, payload("evt-allowed", 5441));
        assert!(result.is_ok());
        let ledger = lock(&b.inner.webhook_ledger);
        assert_eq!(ledger.entries.len(), 1);
        assert_eq!(ledger.entries[0].id, "evt-allowed");
        assert_eq!(ledger.entries[0].source, "bililive_recorder");
        assert_eq!(ledger.entries[0].room_id, Some(5441));
        drop(ledger);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ddtv_webhook_ingests_synthesized_pair_once_and_keeps_automation_paused() {
        let (b, dir) = backend();
        // backend() opts legacy tests out of the shipped pause defaults; turn
        // the automation gate back on so this test covers the real behavior.
        let mut settings = b.snapshot().settings;
        assert!(!settings.execution.automation_paused);
        settings.execution.automation_paused = true;
        b.save_settings(settings).unwrap();
        assert!(b.snapshot().settings.execution.automation_paused);

        let seen = capture_events(&b);
        b.save_rule(AutomationRule {
            id: String::new(),
            name: "DDTV 暂停期规则".into(),
            enabled: true,
            event_type: "FileClosed".into(),
            room_id: None,
            title_contains: String::new(),
            created_at: now(),
            action: RuleAction::Notify { title_template: "DDTV 暂停期通知".into(), body_template: "{title}".into() },
        })
        .unwrap();

        let video = dir.join("ddtv-recordings").join("room 5440").join("2026-12-26_12-00-00_original_fix.mp4");
        std::fs::create_dir_all(video.parent().unwrap()).unwrap();
        std::fs::write(&video, b"ddtv-media").unwrap();
        let video_text = video.to_string_lossy().into_owned();
        // Reference-style listener: same file without extension, different
        // separators/case; VideoFile entries use the real reported paths.
        let listener = video_text.trim_end_matches(".mp4").replace('/', "\\").to_uppercase();
        let unrelated = dir
            .join("ddtv-recordings")
            .join("other")
            .join("unrelated.mp4")
            .to_string_lossy()
            .into_owned();
        let payload = json!({
            "cmd": "RecordingEnd", "code": 40105, "message": "录制结束",
            "data": {
                "RoomId": "5440", "Name": "测试主播", "Title": {"Value": "DDTV 测试标题"},
                "DownInfo": {
                    "StartTime": "2026-12-26T12:00:00+08:00",
                    "LiveChatListener": {"File": listener},
                    "DownloadFileList": {
                        "VideoFile": [unrelated, video_text],
                        "DanmuFile": [format!("{}.xml", video_text.trim_end_matches(".mp4"))]
                    }
                }
            }
        });
        let result = b.inner.clone().ingest_webhook(crate::webhook::DDTV_WEBHOOK_PATH, payload.clone());
        let message = result.expect("ddtv ingest");
        assert!(
            message.contains("已接收 2 个事件") && message.contains("FileOpening") && message.contains("FileClosed"),
            "unexpected message: {message}"
        );
        let snap = b.snapshot();
        let events: Vec<WebhookEvent> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.event.room_id == Some(5440))
            .map(|record| record.event.clone())
            .collect();
        assert_eq!(events.len(), 2, "expected exactly the synthesized pair");
        assert_eq!(events[0].event_type, "FileOpening");
        assert_eq!(events[1].event_type, "FileClosed");
        assert_eq!(events[0].raw_type, "RecordingEnd");
        assert_eq!(events[1].raw_type, "RecordingEnd");
        assert_eq!(events[0].room_name, "测试主播");
        assert_eq!(events[0].title, "DDTV 测试标题");
        assert_eq!(events[0].relative_path.as_deref(), Some(video_text.as_str()));
        assert_eq!(events[1].relative_path.as_deref(), Some(video_text.as_str()));
        assert_eq!(events[0].raw["data"]["DownInfo"]["LiveChatListener"]["File"], json!(listener));
        assert_ne!(events[0].id, events[1].id);
        assert!(events[0].id.starts_with("ddtv-") && events[1].id.starts_with("ddtv-"));
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-26T12:00:00+08:00")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(events[0].occurred_at, Some(start));
        assert_eq!(events[1].occurred_at, Some(events[1].received_at));
        let opened_id = events[0].id.clone();
        let closed_id = events[1].id.clone();
        let observed: Vec<(EventSource, String)> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|record| (record.source, record.event.event_type.clone()))
            .collect();
        assert_eq!(
            observed,
            vec![
                (EventSource::Ddtv, "FileOpening".to_string()),
                (EventSource::Ddtv, "FileClosed".to_string()),
            ],
            "both events must reach EventHub in order with the ddtv source"
        );
        // The adapter's session_id still groups the synthesized pair, but it
        // is only an event hint now: DDTV never creates a legacy session row
        // and never enters the recording domain store.
        let expected_session = format!("ddtv-5440-{}", start.format("%Y%m%d"));
        assert_eq!(events[0].session_id.as_deref(), Some(expected_session.as_str()));
        assert_eq!(events[1].session_id.as_deref(), Some(expected_session.as_str()));
        // DDTV is not BililiveRecorder: the unified recording domain store is
        // untouched (files live outside records_dir here anyway).
        assert!(snap.recording.sessions.is_empty());
        assert!(snap.recording.media_files.is_empty());
        // Automation gate still blocks the matching FileClosed rule.
        assert!(snap.automation.runs.is_empty());
        assert!(snap.automation.processed.is_empty());
        assert!(!snap.inbox.items.iter().any(|item| item.title == "DDTV 暂停期通知"));
        // Redelivery of the identical payload dedupes both synthesized events.
        let again = b.inner.clone().ingest_webhook(crate::webhook::DDTV_WEBHOOK_PATH, payload.clone());
        let message = again.expect("redelivery");
        assert!(message.contains("重复") && message.contains("2"), "unexpected redelivery message: {message}");
        let snap = b.snapshot();
        {
            let ledger = lock(&b.inner.webhook_ledger);
            let ddtv_entries: Vec<_> = ledger
                .entries
                .iter()
                .filter(|entry| entry.source == "ddtv" && entry.room_id == Some(5440))
                .collect();
            assert_eq!(ddtv_entries.len(), 2, "redelivery must not add ledger rows");
            assert!(ddtv_entries.iter().any(|entry| entry.id == opened_id));
            assert!(ddtv_entries.iter().any(|entry| entry.id == closed_id));
        }
        assert_eq!(seen.lock().unwrap().len(), 2, "redelivery must not be published again");
        assert!(snap.automation.runs.is_empty(), "automation must remain paused");
        // StartRecording with the same resolvable file is a distinct provider
        // event (the reference handles both commands) and gets fresh ids.
        let mut start_payload = payload.clone();
        start_payload["cmd"] = json!("StartRecording");
        let result = b.inner.clone().ingest_webhook(crate::webhook::DDTV_WEBHOOK_PATH, start_payload);
        assert!(result.is_ok(), "StartRecording with a file must be accepted: {result:?}");
        let snap = b.snapshot();
        assert_eq!(
            lock(&b.inner.webhook_ledger)
                .entries
                .iter()
                .filter(|entry| entry.source == "ddtv" && entry.room_id == Some(5440))
                .count(),
            4,
            "StartRecording and RecordingEnd for the same file must not collide"
        );
        assert!(snap.automation.runs.is_empty(), "automation must still be paused");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oneliverec_webhook_ingests_synthesized_pair_once_with_empty_metadata_defaults() {
        let (b, dir) = backend();
        let seen = capture_events(&b);
        let video = dir.join("oneliverec-out").join("record.mp4");
        std::fs::create_dir_all(video.parent().unwrap()).unwrap();
        std::fs::write(&video, b"oneliverec-media").unwrap();
        let video_text = video.to_string_lossy().into_owned();
        let ts = chrono::Utc::now().to_rfc3339();
        let payload = json!({
            "id": "oneliverec-event-1", "ts": ts.clone(), "type": "video_transmux_finish",
            "data": {"platform": "bilibili", "channel": "6000", "input": "rtmp://example.invalid/live", "output": video_text}
        });
        let result = b.inner.clone().ingest_webhook(crate::webhook::ONELIVEREC_WEBHOOK_PATH, payload.clone());
        let message = result.expect("oneliverec ingest");
        assert!(
            message.contains("已接收 2 个事件") && message.contains("FileOpening") && message.contains("FileClosed"),
            "unexpected message: {message}"
        );
        let snap = b.snapshot();
        let events: Vec<WebhookEvent> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.event.room_id == Some(6000))
            .map(|record| record.event.clone())
            .collect();
        assert_eq!(events.len(), 2, "expected exactly the synthesized pair");
        assert_eq!(events[0].event_type, "FileOpening");
        assert_eq!(events[1].event_type, "FileClosed");
        assert_eq!(events[0].raw_type, "video_transmux_finish");
        assert_eq!(events[1].raw_type, "video_transmux_finish");
        assert_eq!(events[0].title, "", "oneLiveRec has no title; no metadata call is made on the ingest thread");
        assert_eq!(events[0].room_name, "");
        assert_eq!(events[0].relative_path.as_deref(), Some(video_text.as_str()));
        assert_eq!(events[1].relative_path.as_deref(), Some(video_text.as_str()));
        assert_eq!(events[0].raw["data"]["output"], json!(video_text));
        assert_ne!(events[0].id, events[1].id);
        assert!(events[0].id.starts_with("oneliverec-") && events[1].id.starts_with("oneliverec-"));
        let ts_parsed = chrono::DateTime::parse_from_rfc3339(&ts).unwrap().with_timezone(&chrono::Utc);
        assert_eq!(events[1].occurred_at, Some(ts_parsed), "ts is the close time");
        let created = std::fs::metadata(&video)
            .unwrap()
            .created()
            .ok()
            .map(chrono::DateTime::<chrono::Utc>::from);
        match created {
            Some(created) => assert_eq!(events[0].occurred_at, Some(created)),
            None => assert_eq!(events[0].occurred_at, Some(events[0].received_at)),
        }
        let observed: Vec<(EventSource, String)> = seen
            .lock()
            .unwrap()
            .iter()
            .map(|record| (record.source, record.event.event_type.clone()))
            .collect();
        assert_eq!(
            observed,
            vec![
                (EventSource::OneliveRec, "FileOpening".to_string()),
                (EventSource::OneliveRec, "FileClosed".to_string()),
            ],
            "both events must reach EventHub in order with the oneliverec source"
        );
        assert_eq!(events[0].session_id, events[1].session_id);
        assert!(events[0].session_id.as_deref().is_some_and(|id| id.starts_with("oneliverec-6000-")));
        assert!(snap.recording.sessions.is_empty(), "oneLiveRec must not enter the bililive recording domain");
        assert!(snap.recording.media_files.is_empty());
        // Redelivery dedupes both synthesized events.
        let again = b.inner.clone().ingest_webhook(crate::webhook::ONELIVEREC_WEBHOOK_PATH, payload.clone());
        let message = again.expect("redelivery");
        assert!(message.contains("重复") && message.contains("2"), "unexpected redelivery message: {message}");
        assert_eq!(
            lock(&b.inner.webhook_ledger)
                .entries
                .iter()
                .filter(|entry| entry.source == "oneliverec" && entry.room_id == Some(6000))
                .count(),
            2,
            "redelivery must not add ledger rows"
        );
        assert_eq!(seen.lock().unwrap().len(), 2, "redelivery must not be published again");
        // Missing output is a clear validation error and never creates events.
        let invalid = json!({
            "id": "oneliverec-bad", "ts": ts, "type": "video_transmux_finish", "data": {"channel": "6000"}
        });
        let err = b.inner.clone().ingest_webhook(crate::webhook::ONELIVEREC_WEBHOOK_PATH, invalid).unwrap_err();
        assert!(err.contains("data.output"), "{err}");
        assert_eq!(lock(&b.inner.webhook_ledger).entries.len(), 2, "a rejected payload creates no ledger row");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ddtv_start_recording_without_media_is_ignored_and_recording_end_without_file_is_rejected() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        let base_data = json!({
            "RoomId": 5440, "Name": "主播", "Title": {"Value": "标题"},
            "DownInfo": {
                "LiveChatListener": {"File": r"C:\DDTV\room\seg"},
                "DownloadFileList": {"VideoFile": [r"C:\DDTV\room\other.mp4"]}
            }
        });
        let pending = json!({"cmd": "StartRecording", "data": base_data.clone()});
        let message = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::DDTV_WEBHOOK_PATH, pending)
            .expect("pending StartRecording");
        assert!(message.contains("StartRecording") && message.contains("忽略"), "{message}");
        assert!(
            lock(&b.inner.webhook_ledger).entries.is_empty(),
            "a pending StartRecording must not enter the ledger"
        );
        assert!(emitted.lock().unwrap().is_empty(), "a pending StartRecording must not be published");
        let unresolved = json!({"cmd": "RecordingEnd", "data": base_data});
        let err = b.inner.clone().ingest_webhook(crate::webhook::DDTV_WEBHOOK_PATH, unresolved).unwrap_err();
        assert!(err.contains("未能在") && err.contains("VideoFile"), "{err}");
        assert!(
            lock(&b.inner.webhook_ledger).entries.is_empty(),
            "a rejected RecordingEnd must not enter the ledger"
        );
        assert!(emitted.lock().unwrap().is_empty(), "a rejected RecordingEnd must not be published");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_managed_rooms_persist_auto_toggle_and_removal() {
        let dir = std::env::temp_dir().join(format!("blt-ffmpeg-rooms-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        settings.recorder_engine = RecorderEngine::Ffmpeg;
        write_json(&settings_path(&dir), &settings).unwrap();
        write_json(&ffmpeg_rooms_path(&dir), &vec![FfmpegManagedRoom { room_id: 7777, auto_record: true, name: "主播".into(), title: "原标题".into(), ..Default::default() }]).unwrap();
        let b = Backend::open(&dir).unwrap();
        assert_eq!(b.recorder_engine(), RecorderEngine::Ffmpeg);
        b.set_room_auto_record(7777, false).unwrap();
        let stored: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].auto_record);
        b.remove_room(7777).unwrap();
        let stored: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert!(stored.is_empty());
        assert!(b.remove_room(7777).is_err());
        assert_eq!(crate::webhook::WEBHOOK_PATH, "/webhook/bililiverecorder");
        assert_eq!(crate::webhook::LEGACY_WEBHOOK_PATH, "/webhook/biloliverecorder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recording_notifications_follow_started_and_closed_events() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.notify_webhook_url.clear();
        settings.notification_channels.clear();
        settings.recorder_notify_start = true;
        settings.recorder_notify_end = true;
        b.save_settings(settings).unwrap();
        let started = json!({
            "version": 3, "id": "evt-rec-notify-start", "type": "recording.started",
            "occurredAt": "2026-12-26T12:00:00Z",
            "room": {"number": 5440, "name": "测试主播", "title": "开始标题"},
            "data": {"SessionId": "notify-session"}
        });
        b.inner.clone().ingest_webhook("/webhook/internal-ffmpeg", started).unwrap();
        let inbox = b.snapshot().inbox.items;
        assert!(inbox.iter().any(|n| n.title.contains("测试主播") && n.title.contains("开始录制")), "missing started notification: {:?}", inbox.iter().map(|n| &n.title).collect::<Vec<_>>());
        let closed = json!({
            "version": 3, "id": "evt-rec-notify-end", "type": "recording.output.closed",
            "occurredAt": "2026-12-26T12:05:00Z",
            "room": {"number": 5440, "name": "测试主播", "title": "结束标题"},
            "data": {"SessionId": "notify-session", "RelativePath": "5440/test.flv", "FileSize": 12345}
        });
        b.inner.clone().ingest_webhook("/webhook/internal-ffmpeg", closed).unwrap();
        let inbox = b.snapshot().inbox.items;
        let end = inbox.iter().find(|n| n.title.contains("录制文件已完成")).expect("missing closed notification");
        assert!(end.body.contains("5440/test.flv") && end.body.contains("12345"), "unexpected body: {}", end.body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bili_recording_overrides_default_validate_and_resolve() {
        let dir = std::env::temp_dir().join(format!("blt-bili-opts-{}", uuid::Uuid::new_v4()));
        let settings = Settings::for_dir(&dir);
        // Legacy settings.json without the new fields.
        let mut value = serde_json::to_value(&settings).unwrap();
        let obj = value.as_object_mut().unwrap();
        obj.remove("bili_monitor_interval_secs");
        obj.remove("bili_recorder_max_concurrent");
        obj.remove("bili_recorder_wait_ms");
        let mut restored: Settings = serde_json::from_value(value).unwrap();
        assert_eq!(restored.bili_monitor_interval_secs, 0);
        assert_eq!(restored.bili_recorder_max_concurrent, 0);
        assert_eq!(restored.bili_recorder_wait_ms, 0);
        restored.fill_missing(&dir);
        validate_settings(&restored).unwrap();
        let timing = resolve_recorder_timing(&restored);
        assert_eq!(timing.interval_secs, restored.monitor_interval_secs);
        assert_eq!(timing.max_concurrent, restored.recorder_max_concurrent);

        restored.bili_monitor_interval_secs = 7;
        restored.bili_recorder_max_concurrent = 2;
        restored.bili_recorder_wait_ms = 250;
        restored.fill_missing(&dir);
        validate_settings(&restored).unwrap();
        assert_eq!(restored.bili_monitor_interval_secs, 7);
        assert_eq!(restored.bili_recorder_max_concurrent, 2);
        assert_eq!(restored.bili_recorder_wait_ms, 250);
        let timing = resolve_recorder_timing(&restored);
        assert_eq!((timing.interval_secs, timing.max_concurrent), (7, 2));
        let effective = recording::EffectiveConfig::resolve(&restored, &recording::RoomOverrides::default()).unwrap();
        assert_eq!(effective.wait_ms.value, 250);

        for (field, value) in [
            ("bili_monitor_interval_secs", json!(4)),
            ("bili_monitor_interval_secs", json!(3601)),
            ("bili_recorder_max_concurrent", json!(17)),
            ("bili_recorder_wait_ms", json!(10_001)),
        ] {
            let mut obj = serde_json::to_value(&restored).unwrap();
            obj[field] = value;
            let bad: Settings = serde_json::from_value(obj).unwrap();
            assert!(validate_settings(&bad).is_err(), "accepted invalid {field}");
        }
    }

    // ---- Session-bound danmaku capture --------------------------------------

    fn enable_danmaku(b: &Backend, edit: impl FnOnce(&mut Settings)) {
        let mut settings = b.snapshot().settings;
        settings.recorder_danmaku = true;
        settings.auto_start_webhook = false;
        edit(&mut settings);
        b.save_settings(settings).unwrap();
    }

    fn danmaku_chat_event(tick: u64, text: &str) -> bililiveloom_danmaku::DanmakuEvent {
        bililiveloom_danmaku::DanmakuEvent {
            kind: bililiveloom_danmaku::DanmakuEventKind::Chat {
                text: text.to_string(),
                uid: 1001,
                username: "tester".into(),
                color: 0xffffff,
                mode: 1,
                font_size: 25,
                sent_at_ms: Some(1_700_000_000_000 + tick as i64),
            },
            recv_tick_ms: tick,
            recv_unix_ms: 1_700_000_000_000 + tick as i64,
            server_ts_ms: Some(1_700_000_000_000 + tick as i64),
            transport_epoch: 1,
            transport_seq: tick,
            raw: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn danmaku_proc(
        attempt_id: &str,
        session_id: &str,
        room_id: u32,
        records: &Path,
        output: &Path,
        media_id: &str,
        engine: RecorderEngine,
        segment_mode: RecorderSegmentMode,
        started: chrono::DateTime<chrono::Utc>,
        native_report: Option<embedded_engine::NativeReportHandle>,
    ) -> FfmpegActive {
        FfmpegActive {
            runtime: ActiveRuntime::Reaped,
            room_id,
            output: output.to_path_buf(),
            segment_mode,
            output_container: ffmpeg_recorder::OutputContainer::Flv,
            engine,
            requested_engine: engine,
            fallback_reason: None,
            trigger: recording::AttemptTrigger::Manual,
            session_id: session_id.to_string(),
            started_at: started,
            http_fallback: false,
            started_emitted: true,
            attempt_id: attempt_id.to_string(),
            media_id: media_id.to_string(),
            records_root: records.to_path_buf(),
            config: recording::AttemptConfigSnapshot::default(),
            native_report,
            stop_incomplete: false,
            split: None,
        }
    }

    // ---- Size splitter runtime helpers (flv_split + split_recording + pump) ---

    fn split_test_tag(tag_type: u8, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut header = [0u8; 11];
        header[0] = tag_type;
        header[1] = ((payload.len() >> 16) & 0xFF) as u8;
        header[2] = ((payload.len() >> 8) & 0xFF) as u8;
        header[3] = (payload.len() & 0xFF) as u8;
        header[4] = ((timestamp >> 16) & 0xFF) as u8;
        header[5] = ((timestamp >> 8) & 0xFF) as u8;
        header[6] = (timestamp & 0xFF) as u8;
        header[7] = ((timestamp >> 24) & 0xFF) as u8;
        out.extend_from_slice(&header);
        out.extend_from_slice(payload);
        out.extend_from_slice(&((11 + payload.len()) as u32).to_be_bytes());
        out
    }

    /// Crafted legacy AVC/AAC FLV: `gops` GOPs of `frames` video frames (first
    /// one a keyframe) padded to `pad` bytes, plus two AAC frames per GOP.
    fn split_test_flv(gops: usize, frames: usize, pad: usize) -> Vec<u8> {
        let mut out = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        out.extend(split_test_tag(9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF]));
        out.extend(split_test_tag(8, 0, &[0xAF, 0x00, 0x12, 0x10]));
        let mut sequence = 0u8;
        for gop in 0..gops {
            let base = (gop * frames) as u32 * 40;
            let mut key = vec![0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x65, 0x88, sequence];
            key.extend(std::iter::repeat_n(0xAA, pad));
            out.extend(split_test_tag(9, base + 1, &key));
            for frame in 1..frames {
                let mut inter = vec![0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, sequence];
                inter.extend(std::iter::repeat_n(0xBB, pad));
                out.extend(split_test_tag(9, base + frame as u32 * 40, &inter));
            }
            for audio in 0..2 {
                out.extend(split_test_tag(8, base + audio as u32 * 23, &[0xAF, 0x01, sequence, 1, 2, 3]));
            }
            sequence = sequence.wrapping_add(1);
        }
        out
    }

    /// A reader that returns `prefix` and then blocks at EOF until the gate is
    /// opened. Used to keep a size part open while the supervisor reaps/stops.
    struct SplitGateReader {
        prefix: std::io::Cursor<Vec<u8>>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl std::io::Read for SplitGateReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = self.prefix.read(buf)?;
            if count > 0 {
                return Ok(count);
            }
            let (lock, condvar) = &*self.gate;
            let mut open = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*open {
                open = condvar
                    .wait(open)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            Ok(0)
        }
    }

    fn open_split_gate(gate: &Arc<(Mutex<bool>, Condvar)>) {
        let (lock, condvar) = &**gate;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }

    /// Create a recording attempt row plus an `FfmpegActive` whose split
    /// pipeline runs over `input` and applies every update through the real
    /// pump sink (`apply_split_update`). The runtime is `Reaped`; tests that
    /// need reap/stop timing replace it or insert it into `ffmpeg_active`.
    #[allow(clippy::too_many_arguments)]
    fn split_test_proc(
        b: &Backend,
        dir: &Path,
        room_id: u32,
        session_id: &str,
        container: ffmpeg_recorder::OutputContainer,
        input: Box<dyn std::io::Read + Send>,
        target_bytes: u64,
        ffmpeg: PathBuf,
    ) -> (FfmpegActive, String) {
        let records = dir.join("records");
        let room_dir = records.join(room_id.to_string());
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join(format!("show.{}", container.extension()));
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                room_id,
                session_id,
                &output,
                None,
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Manual,
                started,
                RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg,
                None,
            )
            .unwrap();
        let mut proc = FfmpegActive {
            runtime: ActiveRuntime::Reaped,
            room_id,
            output,
            segment_mode: RecorderSegmentMode::Size,
            output_container: container,
            engine: RecorderEngine::Ffmpeg,
            requested_engine: RecorderEngine::Ffmpeg,
            fallback_reason: None,
            trigger: recording::AttemptTrigger::Manual,
            session_id: session_id.to_string(),
            started_at: started,
            http_fallback: false,
            started_emitted: false,
            attempt_id: attempt_id.clone(),
            media_id,
            records_root: records.clone(),
            config: recording::AttemptConfigSnapshot::default(),
            native_report: None,
            stop_incomplete: false,
            split: None,
        };
        let base_ctx = proc.part_context();
        let intermediate_dir = records.join(".loom-split").join(session_id);
        let plan = crate::flv_split::SplitPlan::new(
            proc.output.clone(),
            container,
            intermediate_dir.clone(),
        );
        let backend = b.clone();
        let recording = crate::split_recording::SplitRecording::start(
            input,
            crate::split_recording::SplitConfig {
                plan,
                policy: crate::flv_split::SplitPolicy::new(target_bytes).unwrap(),
            },
            ffmpeg,
            move |snapshot| {
                let ctx = PartContext {
                    split: Some(snapshot),
                    ..base_ctx.clone()
                };
                let backend = backend.clone();
                Box::new(move |update| backend.apply_split_update(&ctx, update))
            },
        )
        .unwrap();
        lock(&b.inner.split_pipelines).insert(
            session_id.to_string(),
            SplitPipeline {
                intermediate_dir,
                snapshot: recording.snapshot_handle(),
            },
        );
        proc.split = Some(recording);
        (proc, attempt_id)
    }

    fn wait_split_handle(proc: &FfmpegActive) -> bool {
        proc.split
            .as_ref()
            .is_some_and(|split| split.wait_finished(Duration::from_secs(10)))
    }

    /// Point the supervisor cleanup root at the `records` directory the split
    /// test helpers write into (the default backend root is `recordings`).
    fn use_split_records_dir(b: &Backend, dir: &Path) -> Settings {
        let mut settings = b.snapshot().settings;
        settings.records_dir = dir.join("records").to_string_lossy().into_owned();
        b.save_settings(settings.clone()).unwrap();
        settings
    }

    /// A fake FFmpeg remux helper that sleeps about a second and then writes a
    /// small file to its last argument (the temp path `remux_part` passed).
    /// It lets a test make the final remux slower than the shortened drain
    /// timeout without a real FFmpeg or a 15+ second test.
    #[cfg(windows)]
    fn slow_fake_remux_binary(dir: &Path) -> PathBuf {
        let path = dir.join("slow-remux.cmd");
        let script = [
            "@echo off",
            "setlocal",
            "set \"last=\"",
            ":loop",
            "if \"%~1\"==\"\" goto done",
            "set \"last=%~1\"",
            "shift",
            "goto loop",
            ":done",
            "ping -n 2 127.0.0.1 >nul",
            ">\"%last%\" echo fake-remuxed-part",
        ]
        .join("\r\n");
        std::fs::write(&path, script).unwrap();
        path
    }

    /// Create a LiveSession with an eager single-file (Off) video row whose
    /// file already contains bytes.
    fn begin_danmaku_attempt(
        b: &Backend,
        dir: &Path,
        room_id: u32,
        session_id: &str,
        engine: RecorderEngine,
    ) -> (String, String, PathBuf, PathBuf) {
        let records = dir.join("records");
        let room_dir = records.join(room_id.to_string());
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join(format!("{session_id}.flv"));
        std::fs::write(&output, vec![7u8; 64]).unwrap();
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                room_id,
                session_id,
                &output,
                Some(&output),
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Manual,
                started,
                engine,
                engine,
                None,
            )
            .unwrap();
        (attempt_id, media_id, output, records)
    }

    /// The `DanmakuSession` row bound to one LiveSession in a snapshot.
    fn danmaku_row_for(
        snap: &crate::models::AppSnapshot,
        session_id: &str,
    ) -> recording::DanmakuSession {
        let session = snap
            .recording
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .unwrap_or_else(|| panic!("session {session_id} missing"));
        let danmaku_id = session
            .danmaku_session
            .clone()
            .unwrap_or_else(|| panic!("session {session_id} has no danmaku row"));
        snap.recording
            .danmaku_sessions
            .iter()
            .find(|row| row.id == danmaku_id)
            .unwrap_or_else(|| panic!("danmaku row {danmaku_id} missing"))
            .clone()
    }

    /// Test helper: close a video media row directly (the supervisor does this
    /// right before closing the binding in the real reconcile/finish paths).
    fn close_video_row(b: &Backend, media_id: &str, size: u64) {
        let mut guard = lock(&b.inner.recording_store);
        let Some(store) = guard.as_mut() else { return };
        let mut next = store.clone();
        let media = next.media_files.iter_mut().find(|m| m.id == media_id).unwrap();
        if matches!(media.state, recording::MediaFileState::Opening | recording::MediaFileState::Writing) {
            media.begin_finalizing().unwrap();
        }
        if media.state == recording::MediaFileState::Finalizing {
            media.close(now(), size.max(1), None).unwrap();
        }
        next.save(&b.inner.data_dir).unwrap();
        *store = next;
    }

    #[test]
    fn session_bound_danmaku_seals_same_base_xml_and_emits_terminal_event() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let room_id = 5440u32;
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, room_id, "dm-session-1", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let live = snap.recording.sessions.iter().find(|s| s.id == "dm-session-1").unwrap();
        let danmaku_id = live.danmaku_session.clone().expect("danmaku session row");
        let danmaku = snap.recording.danmaku_sessions.iter().find(|d| d.id == danmaku_id).unwrap();
        assert_eq!(danmaku.options, recording::DanmakuCaptureOptions::default(), "full-content defaults frozen");
        assert!(crate::danmaku_binding::active_session_ids(&b.inner).contains(&"dm-session-1".to_string()));

        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });

        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        let snap = b.snapshot();
        let binding = snap.recording.danmaku_bindings.iter().find(|b| b.video_media_id == media_id).unwrap().clone();
        assert_eq!(binding.state, recording::DanmakuBindingState::Open);
        assert_eq!(binding.ordinal, 0);
        let xml_row = snap.recording.media_files.iter().find(|m| m.id == binding.xml_media_id).unwrap();
        assert_eq!(xml_row.kind, recording::MediaFileKind::Danmaku);
        assert_eq!(xml_row.state, recording::MediaFileState::Writing);
        assert_eq!(xml_row.path, video.with_extension("xml").to_string_lossy());
        let temp = PathBuf::from(binding.temp_path.clone().unwrap());
        assert!(temp.is_file(), "temp XML exists under .loom-danmaku");
        assert!(!video.with_extension("xml").exists(), "final XML not published at open");
        let anchor = binding.anchor_tick_ms;
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-session-1",
            danmaku_chat_event(anchor + 1500, "hello")
        ));
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-session-1",
            danmaku_chat_event(anchor + 2500, "world")
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let temp_text = std::fs::read_to_string(&temp).unwrap();
        assert!(temp_text.contains("hello") && temp_text.contains("world"), "{temp_text}");
        assert!(temp_text.contains("p=\"1.500,"), "row offset from host ticks: {temp_text}");
        assert!(temp_text.contains("session_id=\"dm-session-1\""), "{temp_text}");
        assert!(temp_text.contains(&format!("segment_id=\"{}\"", binding.id)), "{temp_text}");

        close_video_row(&b, &media_id, 64);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        let snap = b.snapshot();
        let binding = snap.recording.danmaku_bindings.iter().find(|b| b.id == binding.id).unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert_eq!(binding.rows, 2);
        assert_eq!(binding.first_event_seq, Some(1));
        assert_eq!(binding.last_event_seq, Some(2));
        assert!(binding.temp_path.is_none());
        let xml_row = snap.recording.media_files.iter().find(|m| m.id == binding.xml_media_id).unwrap();
        assert_eq!(xml_row.state, recording::MediaFileState::Closed);
        assert!(xml_row.size_bytes > 0);
        let final_xml = video.with_extension("xml");
        let text = std::fs::read_to_string(&final_xml).unwrap();
        assert!(text.trim_end().ends_with("</i>"));
        assert!(text.contains("<d p=\"1.500,") && text.contains("<d p=\"2.500,"), "{text}");
        assert!(!temp.exists(), "temp removed after publish");
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "exactly one DanmakuFileClosed");
        assert_eq!(recorded[0].state, recording::DanmakuBindingState::Sealed);
        assert_eq!(recorded[0].rows, 2);
        assert_eq!(recorded[0].xml_path, final_xml.to_string_lossy());
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());

        let proc = danmaku_proc(
            &attempt_id, "dm-session-1", room_id, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        let live = snap.recording.sessions.iter().find(|s| s.id == "dm-session-1").unwrap();
        assert_eq!(live.state, recording::LiveSessionState::Ended);
        let danmaku = snap.recording.danmaku_sessions.iter().find(|d| d.id == danmaku_id).unwrap();
        assert_eq!(danmaku.state, recording::DanmakuSessionState::Stopped);
        assert_eq!(danmaku.stop_reason, Some(recording::DanmakuSessionStopReason::SessionEnded));
        assert!(crate::danmaku_binding::active_session_ids(&b.inner).is_empty());
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn completion_barrier_observes_terminal_xml_before_attempt_completion() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 5441, "dm-barrier", RecorderEngine::Ffmpeg);
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        let anchor = { b.snapshot().recording.danmaku_bindings[0].anchor_tick_ms };
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-barrier",
            danmaku_chat_event(anchor + 500, "buffered-before-close"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let seen: Arc<Mutex<Vec<(recording::DanmakuBindingState, recording::AttemptState)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let weak = Arc::downgrade(&b.inner);
        let sub = b.subscribe_events(move |event| {
            let LoomEvent::Danmaku(closed) = event else { return };
            let Some(inner) = weak.upgrade() else { return };
            let attempt_state = lock(&inner.recording_store)
                .as_ref()
                .and_then(|store| store.attempts.iter().find(|a| a.id == closed.attempt_id))
                .map(|a| a.state)
                .unwrap_or(recording::AttemptState::Preparing);
            sink.lock().unwrap().push((closed.state, attempt_state));
        });
        // The binding is still Open with a row in its temp XML; finishing the
        // LiveSession must seal it before the attempt may become Completed.
        let proc = danmaku_proc(
            &attempt_id, "dm-barrier", 5441, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        let binding = snap.recording.danmaku_bindings.iter().find(|b| b.video_media_id == media_id).unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        let text = std::fs::read_to_string(video.with_extension("xml")).unwrap();
        assert!(text.contains("buffered-before-close"), "{text}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, recording::DanmakuBindingState::Sealed);
        assert_ne!(
            seen[0].1,
            recording::AttemptState::Completed,
            "the attempt must not be Completed yet when the terminal XML is observed"
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn xml_collision_at_seal_is_visible_and_never_blocks_video_completion() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 5442, "dm-xml-fail", RecorderEngine::Ffmpeg);
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        let anchor = { b.snapshot().recording.danmaku_bindings[0].anchor_tick_ms };
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-xml-fail",
            danmaku_chat_event(anchor + 100, "lost-row"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let xml_path = video.with_extension("xml");
        std::fs::write(&xml_path, b"<i>someone else's file</i>").unwrap();
        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });
        close_video_row(&b, &media_id, 64);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        let snap = b.snapshot();
        let binding = snap.recording.danmaku_bindings.iter().find(|b| b.video_media_id == media_id).unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Failed, "collision fails the XML, not the video");
        assert!(binding.error.as_deref().unwrap_or_default().contains("已存在"), "{:?}", binding.error);
        assert_eq!(binding.dropped_rows, 1, "rows in the unpublished XML are counted as dropped");
        let xml_row = snap.recording.media_files.iter().find(|m| m.id == binding.xml_media_id).unwrap();
        assert_eq!(xml_row.state, recording::MediaFileState::Failed);
        assert_eq!(std::fs::read(&xml_path).unwrap(), b"<i>someone else's file</i>", "existing final XML is never overwritten");
        let temp = PathBuf::from(binding.temp_path.clone().expect("failed temp retained for diagnosis"));
        assert!(temp.is_file(), "temp retained after collision");
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].state, recording::DanmakuBindingState::Failed);
        assert!(lock(&b.inner.state_error).as_deref().unwrap_or_default().contains("弹幕 XML"), "visible error");

        let proc = danmaku_proc(
            &attempt_id, "dm-xml-fail", 5442, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "terminal XML failure must not block video completion");
        let video_row = snap.recording.media_files.iter().find(|m| m.id == media_id).unwrap();
        assert_eq!(video_row.state, recording::MediaFileState::Closed);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_and_terminal_danmaku_closes_are_idempotent() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (_attempt_id, media_id, video, _records) =
            begin_danmaku_attempt(&b, &dir, 5443, "dm-idempotent", RecorderEngine::Ffmpeg);
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        let anchor = { b.snapshot().recording.danmaku_bindings[0].anchor_tick_ms };
        let _ = crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-idempotent",
            danmaku_chat_event(anchor + 100, "once"),
        );
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });
        close_video_row(&b, &media_id, 64);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        let xml_before = std::fs::read(video.with_extension("xml")).unwrap();
        // A repeated accepted close, then a rejected close, then an open call
        // for the same video must all be no-ops.
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, false);
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        let snap = b.snapshot();
        let bindings: Vec<_> = snap.recording.danmaku_bindings.iter().filter(|b| b.video_media_id == media_id).collect();
        assert_eq!(bindings.len(), 1, "one binding per video segment, ever");
        assert_eq!(bindings[0].state, recording::DanmakuBindingState::Sealed);
        assert_eq!(bindings[0].rows, 1);
        assert_eq!(std::fs::read(video.with_extension("xml")).unwrap(), xml_before, "sealed XML is never rewritten");
        assert_eq!(events.lock().unwrap().len(), 1, "terminal record delivered exactly once");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn danmaku_session_options_freeze_at_live_session_start() {
        let (b, dir) = backend();
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_gift = false;
            settings.recorder_danmaku_guard = true;
            settings.recorder_danmaku_room_change = false;
            settings.recorder_danmaku_server_timestamp = false;
        });
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 5444, "dm-frozen", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let danmaku = snap.recording.danmaku_sessions.first().unwrap().clone();
        assert!(!danmaku.options.gift && danmaku.options.guard);
        assert!(!danmaku.options.room_changes && !danmaku.options.server_timestamp);
        assert_eq!(
            danmaku.auth,
            recording::DanmakuAuthMode::Anonymous,
            "the default selection is anonymous"
        );
        assert_eq!(danmaku.auth_account_id, None);
        assert_eq!(danmaku.auth_degraded_reason, None);
        // Change settings mid-session: the frozen session keeps its options and
        // the XML root flags of the current segment come from the frozen copy.
        let mut settings = b.snapshot().settings;
        settings.recorder_danmaku_gift = true;
        settings.recorder_danmaku_room_change = true;
        settings.recorder_danmaku = false;
        b.save_settings(settings).unwrap();
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        let text = std::fs::read_to_string(video.with_extension("xml")).unwrap();
        assert!(text.contains("gift=\"0\""), "frozen gift flag: {text}");
        assert!(text.contains("room_change=\"0\""), "frozen room_change flag: {text}");
        assert!(text.contains("server_timestamp=\"0\""), "frozen server_timestamp flag: {text}");
        let snap = b.snapshot();
        let danmaku_after = snap.recording.danmaku_sessions.first().unwrap();
        assert_eq!(danmaku_after.options, danmaku.options, "options never change mid-session");
        let proc = danmaku_proc(
            &attempt_id, "dm-frozen", 5444, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        // A later LiveSession re-resolves the settings: capture is disabled.
        let records2 = dir.join("records2");
        std::fs::create_dir_all(records2.join("5444")).unwrap();
        let video2 = records2.join("5444").join("next.flv");
        std::fs::write(&video2, vec![1u8; 8]).unwrap();
        let (_attempt2, _media2) = b
            .recording_begin_ffmpeg_attempt(
                5444, "dm-next", &video2, Some(&video2), &records2, "主播", "标题",
                recording::AttemptTrigger::Manual, now(), RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let snap = b.snapshot();
        let next = snap.recording.sessions.iter().find(|s| s.id == "dm-next").unwrap();
        assert!(next.danmaku_session.is_none(), "disabled settings start no danmaku session");
        assert_eq!(snap.recording.danmaku_sessions.len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_room_danmaku_content_overrides_freeze_into_the_danmaku_session() {
        let (b, dir) = backend();
        enable_danmaku(&b, |settings| {
            // Globals opposite to the room overrides below.
            settings.recorder_danmaku_gift = true;
            settings.recorder_danmaku_superchat = true;
            settings.recorder_danmaku_guard = true;
            settings.recorder_danmaku_room_change = true;
            settings.recorder_danmaku_server_timestamp = true;
            settings.recorder_danmaku_raw = false;
        });
        add_live_room(&b, 5444, Some(RecorderEngine::Ffmpeg), true);
        let mut overrides = b.room_overrides(5444).unwrap();
        overrides.danmaku_gift = Some(false);
        overrides.danmaku_superchat = Some(false);
        overrides.danmaku_guard = Some(false);
        overrides.danmaku_room_change = Some(false);
        overrides.danmaku_server_timestamp = Some(false);
        overrides.danmaku_raw = Some(true);
        b.set_room_overrides(5444, overrides).unwrap();
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 5444, "dm-room-overrides", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let danmaku = danmaku_row_for(&snap, "dm-room-overrides");
        let options = recording::DanmakuCaptureOptions {
            gift: false,
            super_chat: false,
            guard: false,
            room_changes: false,
            server_timestamp: false,
            raw: true,
        };
        assert_eq!(danmaku.options, options, "room overrides beat the global switches");

        // A global change does not touch the frozen session.
        let mut settings = b.snapshot().settings.clone();
        settings.recorder_danmaku_gift = true;
        settings.recorder_danmaku_raw = false;
        b.save_settings(settings).unwrap();
        let after = b.snapshot();
        assert_eq!(
            danmaku_row_for(&after, "dm-room-overrides").options,
            options,
            "options never change mid-session"
        );

        // Inherit everything again: the next LiveSession resolves the current
        // global switches.
        let proc = danmaku_proc(
            &attempt_id, "dm-room-overrides", 5444, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        b.set_room_overrides(5444, recording::RoomOverrides::default()).unwrap();
        let records2 = dir.join("records2");
        std::fs::create_dir_all(records2.join("5444")).unwrap();
        let video2 = records2.join("5444").join("next.flv");
        std::fs::write(&video2, vec![1u8; 8]).unwrap();
        let _ = b
            .recording_begin_ffmpeg_attempt(
                5444, "dm-room-next", &video2, Some(&video2), &records2, "主播", "标题",
                recording::AttemptTrigger::Manual, now(), RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let snap = b.snapshot();
        let next = danmaku_row_for(&snap, "dm-room-next");
        assert_eq!(
            next.options,
            recording::DanmakuCaptureOptions {
                gift: true,
                super_chat: true,
                guard: true,
                room_changes: true,
                server_timestamp: true,
                raw: false,
            },
            "next LiveSession inherits the current globals"
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_danmaku_account_leases_the_named_biliup_file_once_per_session() {
        let _env_lock = BILIUP_CONFIG_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const SESSDATA: &str = "FIXTURE_DM_SESSDATA_SECRET_5a7c";
        const REFRESH: &str = "FIXTURE_DM_REFRESH_SECRET_8e2b";
        const ACCESS: &str = "FIXTURE_DM_ACCESS_SECRET_3f9d";
        const UID: u64 = 12_345_678;
        let (b, dir) = backend();
        let config = dir.join("biliup-config");
        let accounts_dir = config.join("accounts");
        std::fs::create_dir_all(&accounts_dir).unwrap();
        std::fs::write(
            accounts_dir.join("main.json"),
            format!(
                r#"{{
                  "cookie_info": {{"cookies": [
                    {{"name":"SESSDATA","value":"{SESSDATA}"}},
                    {{"name":"DedeUserID","value":"{UID}"}},
                    {{"name":"bili_jct","value":"FIXTURE_DM_JCT"}}
                  ]}},
                  "sso": [],
                  "token_info": {{"access_token":"{ACCESS}","refresh_token":"{REFRESH}","mid":{UID}}}
                }}"#
            ),
        )
        .unwrap();
        // A legacy default file with different (sentinel) cookies at the config
        // root must never be read, even though it is valid.
        std::fs::write(
            config.join("cookies.json"),
            r#"{"cookie_info":{"cookies":[{"name":"SESSDATA","value":"FIXTURE_DM_LEGACY_SECRET"},{"name":"DedeUserID","value":"12345678"}]}}"#,
        )
        .unwrap();
        let _env = BiliupConfigDirGuard::set(&config);
        lock(&b.inner.accounts).accounts.push(Account {
            id: "acct-dm".into(),
            platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup,
            backend_key: "main".into(),
            uid: Some(UID),
            nickname: "弹幕小号".into(),
            avatar: String::new(),
            status: "valid".into(),
            expires_at: None,
            expires_at_iso: None,
            active: false,
            has_access_token: true,
            last_synced_at: None,
        });
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_account_id = "acct-dm".into();
            // Upload default is unrelated and must not influence danmaku auth.
            settings.biliup_account = "upload-only".into();
        });
        let started = now();
        let (attempt_id, media_id, _video, _records) =
            begin_danmaku_attempt(&b, &dir, 5445, "dm-auth", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let row = snap.recording.danmaku_sessions.first().unwrap().clone();
        assert_eq!(row.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(row.auth_account_id.as_deref(), Some("acct-dm"));
        assert_eq!(row.auth_account_label.as_deref(), Some("弹幕小号"));
        assert_eq!(row.auth_degraded_reason, None);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        // The cookie lived only in the lease: nothing persisted or exposed
        // through the snapshot/settings/recording store carries it.
        let snap_json = serde_json::to_string(&snap).unwrap();
        for secret in [SESSDATA, REFRESH, ACCESS, "FIXTURE_DM_JCT", "FIXTURE_DM_LEGACY_SECRET"] {
            assert!(!snap_json.contains(secret), "AppSnapshot leaked {secret}");
        }
        let store_text =
            std::fs::read_to_string(recording::store_path(&b.inner.data_dir)).unwrap();
        let settings_text =
            std::fs::read_to_string(b.inner.data_dir.join("settings.json")).unwrap();
        for secret in [SESSDATA, REFRESH, ACCESS, "FIXTURE_DM_JCT", "FIXTURE_DM_LEGACY_SECRET"] {
            assert!(!store_text.contains(secret), "recording store leaked {secret}");
            assert!(!settings_text.contains(secret), "settings leaked {secret}");
        }
        // Upload default stays untouched and is not reused as the selection.
        assert_eq!(snap.settings.biliup_account, "upload-only");
        assert_eq!(snap.settings.recorder_danmaku_account_id, "acct-dm");
        // Mid-session settings changes apply to the next LiveSession only; the
        // current row keeps the auth snapshot it started with.
        let mut changed = snap.settings.clone();
        changed.recorder_danmaku_account_id.clear();
        b.save_settings(changed).unwrap();
        let snap = b.snapshot();
        let row_after = snap.recording.danmaku_sessions.first().unwrap();
        assert_eq!(row_after.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(row_after.auth_account_id.as_deref(), Some("acct-dm"));
        let proc = danmaku_proc(
            &attempt_id, "dm-auth", 5445, &_records, &_video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, started, None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn selected_danmaku_account_load_failure_starts_anonymous_degraded() {
        let _env_lock = BILIUP_CONFIG_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (b, dir) = backend();
        let config = dir.join("biliup-config");
        std::fs::create_dir_all(config.join("accounts")).unwrap();
        let _env = BiliupConfigDirGuard::set(&config);
        // Metadata says usable, but the managed credential file is missing.
        lock(&b.inner.accounts).accounts.push(Account {
            id: "acct-missing".into(),
            platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup,
            backend_key: "missing".into(),
            uid: Some(12_345_678),
            nickname: "已删除凭据".into(),
            avatar: String::new(),
            status: "valid".into(),
            expires_at: None,
            expires_at_iso: None,
            active: false,
            has_access_token: true,
            last_synced_at: None,
        });
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_account_id = "acct-missing".into();
            settings.biliup_account = "main".into();
        });
        let (_attempt, _media, _video, _records) =
            begin_danmaku_attempt(&b, &dir, 5446, "dm-degraded", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let row = snap.recording.danmaku_sessions.first().unwrap().clone();
        assert_eq!(row.auth, recording::DanmakuAuthMode::Degraded);
        assert_eq!(row.auth_account_id.as_deref(), Some("acct-missing"));
        assert_eq!(row.auth_account_label.as_deref(), Some("已删除凭据"));
        assert_eq!(
            row.auth_degraded_reason.as_deref(),
            Some(recording::DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        // Never auto-switches to the configured upload account ("main") or any
        // other account: the row is degraded and holds no account credentials.
        assert_eq!(snap.settings.biliup_account, "main");
        let store_text =
            std::fs::read_to_string(recording::store_path(&b.inner.data_dir)).unwrap();
        assert!(!store_text.contains("SESSDATA"));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_room_danmaku_enabled_overrides_the_global_enable_source() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        add_live_room(&b, 5501, Some(RecorderEngine::Ffmpeg), false);
        add_live_room(&b, 5502, Some(RecorderEngine::Ffmpeg), false);
        // Room 5501 explicitly disables danmaku; room 5502 explicitly enables
        // it even though the global flag is turned off afterwards.
        let mut off = b.room_overrides(5501).unwrap();
        off.danmaku_enabled = Some(false);
        b.set_room_overrides(5501, off).unwrap();
        let mut on = b.room_overrides(5502).unwrap();
        on.danmaku_enabled = Some(true);
        b.set_room_overrides(5502, on).unwrap();
        let mut settings = b.snapshot().settings;
        settings.recorder_danmaku = false;
        b.save_settings(settings).unwrap();
        let records = dir.join("records");
        for (room, session) in [(5501u32, "dm-room-off"), (5502u32, "dm-room-on")] {
            std::fs::create_dir_all(records.join(room.to_string())).unwrap();
            let output = records.join(room.to_string()).join("live.flv");
            std::fs::write(&output, vec![3u8; 16]).unwrap();
            b.recording_begin_ffmpeg_attempt(
                room, session, &output, Some(&output), &records, "主播", "标题",
                recording::AttemptTrigger::Manual, now(), RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        }
        let snap = b.snapshot();
        let off_session = snap.recording.sessions.iter().find(|s| s.id == "dm-room-off").unwrap();
        let on_session = snap.recording.sessions.iter().find(|s| s.id == "dm-room-on").unwrap();
        assert!(off_session.danmaku_session.is_none(), "per-room danmaku_enabled=false suppresses capture");
        assert!(on_session.danmaku_session.is_some(), "per-room danmaku_enabled=true enables capture");
        assert_eq!(snap.recording.danmaku_sessions.len(), 1);
        // Exactly one session-bound runtime; no legacy independent capture.
        assert_eq!(crate::danmaku_binding::active_session_ids(&b.inner), vec!["dm-room-on".to_string()]);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_room_danmaku_account_selection_honors_anonymous_account_and_inherit() {
        let _env_lock = BILIUP_CONFIG_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const UID_MAIN: u64 = 11_111_111;
        const UID_ALT: u64 = 22_222_222;
        const SESS_MAIN: &str = "FIXTURE_DM_MAIN_SESSDATA_SECRET_a1b2";
        const SESS_ALT: &str = "FIXTURE_DM_ALT_SESSDATA_SECRET_c3d4";
        let (b, dir) = backend();
        let config = dir.join("biliup-config");
        write_danmaku_account_file(&config, "main", UID_MAIN, SESS_MAIN);
        write_danmaku_account_file(&config, "alt", UID_ALT, SESS_ALT);
        let _env = BiliupConfigDirGuard::set(&config);
        add_danmaku_account(&b, "acct-main", "main", UID_MAIN, "主弹幕号");
        add_danmaku_account(&b, "acct-alt", "alt", UID_ALT, "备用弹幕号");
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_account_id = "acct-main".into();
            settings.biliup_account = "upload-only".into();
        });
        for room in [5601u32, 5602, 5603, 5604, 5605] {
            add_live_room(&b, room, Some(RecorderEngine::Ffmpeg), false);
        }
        let mut explicit_anonymous = b.room_overrides(5601).unwrap();
        explicit_anonymous.danmaku_account =
            Some(recording::DanmakuAccountSelection::Anonymous);
        b.set_room_overrides(5601, explicit_anonymous).unwrap();
        let mut explicit_account = b.room_overrides(5602).unwrap();
        explicit_account.danmaku_account =
            Some(recording::DanmakuAccountSelection::Account("acct-alt".into()));
        b.set_room_overrides(5602, explicit_account).unwrap();
        let mut unknown_account = b.room_overrides(5603).unwrap();
        unknown_account.danmaku_account =
            Some(recording::DanmakuAccountSelection::Account("acct-unknown".into()));
        b.set_room_overrides(5603, unknown_account).unwrap();

        for (room, session) in [
            (5601u32, "dm-room-anon"),
            (5602, "dm-room-acct"),
            (5603, "dm-room-unknown"),
        ] {
            begin_danmaku_attempt(&b, &dir, room, session, RecorderEngine::Ffmpeg);
        }
        let snap = b.snapshot();
        // Explicit room anonymous overrides the usable global account.
        let anon = danmaku_row_for(&snap, "dm-room-anon");
        assert_eq!(anon.auth, recording::DanmakuAuthMode::Anonymous);
        assert_eq!(anon.auth_account_id, None);
        assert_eq!(anon.auth_account_label, None);
        assert_eq!(anon.auth_degraded_reason, None);
        // Explicit room account overrides the global account.
        let account = danmaku_row_for(&snap, "dm-room-acct");
        assert_eq!(account.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(account.auth_account_id.as_deref(), Some("acct-alt"));
        assert_eq!(account.auth_account_label.as_deref(), Some("备用弹幕号"));
        assert_eq!(account.auth_degraded_reason, None);
        // Unknown room account degrades to anonymous for that room only; there
        // is no fallback to the usable global account or the other account.
        let unknown = danmaku_row_for(&snap, "dm-room-unknown");
        assert_eq!(unknown.auth, recording::DanmakuAuthMode::Degraded);
        assert_eq!(unknown.auth_account_id.as_deref(), Some("acct-unknown"));
        assert_eq!(unknown.auth_account_label, None);
        assert_eq!(
            unknown.auth_degraded_reason.as_deref(),
            Some(recording::DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );

        // With the global selection cleared, an explicit room account still
        // wins while an inheriting room is anonymous.
        let mut settings = snap.settings.clone();
        settings.recorder_danmaku_account_id.clear();
        b.save_settings(settings).unwrap();
        let mut room_account = b.room_overrides(5604).unwrap();
        room_account.danmaku_account =
            Some(recording::DanmakuAccountSelection::Account("acct-main".into()));
        b.set_room_overrides(5604, room_account).unwrap();
        for (room, session) in [
            (5604u32, "dm-room-explicit-main"),
            (5605, "dm-room-inherit"),
        ] {
            begin_danmaku_attempt(&b, &dir, room, session, RecorderEngine::Ffmpeg);
        }
        let snap = b.snapshot();
        let main = danmaku_row_for(&snap, "dm-room-explicit-main");
        assert_eq!(main.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(main.auth_account_id.as_deref(), Some("acct-main"));
        assert_eq!(main.auth_account_label.as_deref(), Some("主弹幕号"));
        let inherit = danmaku_row_for(&snap, "dm-room-inherit");
        assert_eq!(inherit.auth, recording::DanmakuAuthMode::Anonymous);
        assert_eq!(inherit.auth_account_id, None);

        // Upload default untouched; nothing secret reached settings/store/snapshot.
        assert_eq!(snap.settings.biliup_account, "upload-only");
        let snap_json = serde_json::to_string(&snap).unwrap();
        let store_text =
            std::fs::read_to_string(recording::store_path(&b.inner.data_dir)).unwrap();
        let settings_text =
            std::fs::read_to_string(b.inner.data_dir.join("settings.json")).unwrap();
        for secret in [
            SESS_MAIN,
            SESS_ALT,
            "FIXTURE_DM_JCT",
            "FIXTURE_DM_ACCESS",
            "FIXTURE_DM_REFRESH",
        ] {
            assert!(!snap_json.contains(secret), "AppSnapshot leaked {secret}");
            assert!(!store_text.contains(secret), "recording store leaked {secret}");
            assert!(!settings_text.contains(secret), "settings leaked {secret}");
        }
        assert!(
            snap.recording.validate().is_empty(),
            "{:?}",
            snap.recording.validate()
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn danmaku_account_selection_is_frozen_for_the_live_session_and_applies_to_the_next_one() {
        let _env_lock = BILIUP_CONFIG_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const UID_MAIN: u64 = 33_333_333;
        const UID_ALT: u64 = 44_444_444;
        let (b, dir) = backend();
        let config = dir.join("biliup-config");
        write_danmaku_account_file(
            &config,
            "main",
            UID_MAIN,
            "FIXTURE_DM_FREEZE_MAIN_SECRET_1111",
        );
        write_danmaku_account_file(
            &config,
            "alt",
            UID_ALT,
            "FIXTURE_DM_FREEZE_ALT_SECRET_2222",
        );
        let _env = BiliupConfigDirGuard::set(&config);
        add_danmaku_account(&b, "acct-main", "main", UID_MAIN, "主弹幕号");
        add_danmaku_account(&b, "acct-alt", "alt", UID_ALT, "备用弹幕号");
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_account_id = "acct-main".into();
        });
        add_live_room(&b, 5610, Some(RecorderEngine::Ffmpeg), false);

        // Session 1 inherits the global acct-main.
        let (attempt1, media1, video1, records1) =
            begin_danmaku_attempt(&b, &dir, 5610, "dm-freeze-1", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let first = danmaku_row_for(&snap, "dm-freeze-1");
        assert_eq!(first.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(first.auth_account_id.as_deref(), Some("acct-main"));

        // Mid-session changes (global -> acct-alt, room -> explicit anonymous)
        // must not alter the current session's lease or persisted auth status.
        let mut settings = snap.settings.clone();
        settings.recorder_danmaku_account_id = "acct-alt".into();
        b.save_settings(settings).unwrap();
        let mut room_anonymous = b.room_overrides(5610).unwrap();
        room_anonymous.danmaku_account = Some(recording::DanmakuAccountSelection::Anonymous);
        b.set_room_overrides(5610, room_anonymous).unwrap();
        let snap = b.snapshot();
        let first_after = danmaku_row_for(&snap, "dm-freeze-1");
        assert_eq!(first_after.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(first_after.auth_account_id.as_deref(), Some("acct-main"));
        assert_eq!(first_after.auth_account_label.as_deref(), Some("主弹幕号"));
        assert_eq!(first_after.auth_degraded_reason, None);
        let proc = danmaku_proc(
            &attempt1,
            "dm-freeze-1",
            5610,
            &records1,
            &video1,
            &media1,
            RecorderEngine::Ffmpeg,
            RecorderSegmentMode::Off,
            now(),
            None,
        );
        assert!(b.recording_finish_ffmpeg_attempt(&proc, false, true));

        // Session 2 (a new LiveSession) uses the explicit room anonymous even
        // though the global selector now names acct-alt.
        let (attempt2, media2, video2, records2) =
            begin_danmaku_attempt(&b, &dir, 5610, "dm-freeze-2", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let second = danmaku_row_for(&snap, "dm-freeze-2");
        assert_eq!(second.auth, recording::DanmakuAuthMode::Anonymous);
        assert_eq!(second.auth_account_id, None);
        assert_eq!(second.auth_degraded_reason, None);
        let proc = danmaku_proc(
            &attempt2,
            "dm-freeze-2",
            5610,
            &records2,
            &video2,
            &media2,
            RecorderEngine::Ffmpeg,
            RecorderSegmentMode::Off,
            now(),
            None,
        );
        assert!(b.recording_finish_ffmpeg_attempt(&proc, false, true));

        // Session 3: a room account overrides a different global account.
        let mut room_main = b.room_overrides(5610).unwrap();
        room_main.danmaku_account =
            Some(recording::DanmakuAccountSelection::Account("acct-main".into()));
        b.set_room_overrides(5610, room_main).unwrap();
        begin_danmaku_attempt(&b, &dir, 5610, "dm-freeze-3", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let third = danmaku_row_for(&snap, "dm-freeze-3");
        assert_eq!(third.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(third.auth_account_id.as_deref(), Some("acct-main"));
        assert_eq!(snap.settings.recorder_danmaku_account_id, "acct-alt");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn danmaku_lease_uses_the_frozen_snapshot_selection_not_live_settings() {
        let _env_lock = BILIUP_CONFIG_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const UID_MAIN: u64 = 55_555_555;
        const UID_ALT: u64 = 66_666_666;
        let (b, dir) = backend();
        let config = dir.join("biliup-config");
        write_danmaku_account_file(
            &config,
            "main",
            UID_MAIN,
            "FIXTURE_DM_SNAPSHOT_MAIN_SECRET_3333",
        );
        write_danmaku_account_file(
            &config,
            "alt",
            UID_ALT,
            "FIXTURE_DM_SNAPSHOT_ALT_SECRET_4444",
        );
        let _env = BiliupConfigDirGuard::set(&config);
        add_danmaku_account(&b, "acct-main", "main", UID_MAIN, "主弹幕号");
        add_danmaku_account(&b, "acct-alt", "alt", UID_ALT, "备用弹幕号");
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_account_id = "acct-main".into();
        });
        add_live_room(&b, 5620, Some(RecorderEngine::Ffmpeg), false);
        // Live room config explicitly selects anonymous, but the session is
        // started with a frozen snapshot that names acct-alt.
        let mut anonymous = b.room_overrides(5620).unwrap();
        anonymous.danmaku_account = Some(recording::DanmakuAccountSelection::Anonymous);
        b.set_room_overrides(5620, anonymous).unwrap();

        let mut snapshot = recording::AttemptConfigSnapshot::default();
        snapshot.danmaku_enabled = true;
        snapshot.danmaku_account = "acct-alt".into();
        let records = dir.join("records");
        let room_dir = records.join("5620");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("dm-snapshot.flv");
        std::fs::write(&output, vec![5u8; 32]).unwrap();
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt_with_config(
                5620,
                "dm-snapshot",
                &output,
                Some(&output),
                &records,
                "主播",
                "标题",
                recording::AttemptTrigger::Manual,
                started,
                RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg,
                None,
                Some(snapshot.clone()),
            )
            .unwrap();
        let snap = b.snapshot();
        let row = danmaku_row_for(&snap, "dm-snapshot");
        assert_eq!(row.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(row.auth_account_id.as_deref(), Some("acct-alt"));
        assert_eq!(row.auth_account_label.as_deref(), Some("备用弹幕号"));
        assert_eq!(row.auth_degraded_reason, None);
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .unwrap();
        let stored = attempt
            .config
            .as_ref()
            .expect("attempt stores the frozen snapshot");
        assert_eq!(stored.danmaku_account, "acct-alt");
        assert!(stored.danmaku_enabled);
        assert!(!media_id.is_empty());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_expiry_or_deletion_mid_session_keeps_the_current_lease_and_next_session_degrades() {
        let _env_lock = BILIUP_CONFIG_DIR_ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        const UID_MAIN: u64 = 77_777_777;
        const UID_ALT: u64 = 88_888_888;
        let (b, dir) = backend();
        let config = dir.join("biliup-config");
        write_danmaku_account_file(
            &config,
            "main",
            UID_MAIN,
            "FIXTURE_DM_EXPIRY_MAIN_SECRET_5555",
        );
        write_danmaku_account_file(
            &config,
            "alt",
            UID_ALT,
            "FIXTURE_DM_EXPIRY_ALT_SECRET_6666",
        );
        let _env = BiliupConfigDirGuard::set(&config);
        add_danmaku_account(&b, "acct-main", "main", UID_MAIN, "主弹幕号");
        add_danmaku_account(&b, "acct-alt", "alt", UID_ALT, "备用弹幕号");
        enable_danmaku(&b, |settings| {
            settings.recorder_danmaku_account_id = "acct-main".into();
        });
        add_live_room(&b, 5611, Some(RecorderEngine::Ffmpeg), false);
        let mut room_account = b.room_overrides(5611).unwrap();
        room_account.danmaku_account =
            Some(recording::DanmakuAccountSelection::Account("acct-alt".into()));
        b.set_room_overrides(5611, room_account).unwrap();

        let (attempt1, media1, video1, records1) =
            begin_danmaku_attempt(&b, &dir, 5611, "dm-expiry-1", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        assert_eq!(
            danmaku_row_for(&snap, "dm-expiry-1").auth,
            recording::DanmakuAuthMode::Authenticated
        );
        // Expire the selected room account mid-session: the current lease and
        // persisted auth status stay authenticated until the session ends.
        {
            let mut accounts = lock(&b.inner.accounts);
            let account = accounts
                .accounts
                .iter_mut()
                .find(|account| account.id == "acct-alt")
                .unwrap();
            account.status = "expired".into();
        }
        let snap = b.snapshot();
        let current = danmaku_row_for(&snap, "dm-expiry-1");
        assert_eq!(current.auth, recording::DanmakuAuthMode::Authenticated);
        assert_eq!(current.auth_account_id.as_deref(), Some("acct-alt"));
        assert_eq!(current.auth_degraded_reason, None);
        let proc = danmaku_proc(
            &attempt1,
            "dm-expiry-1",
            5611,
            &records1,
            &video1,
            &media1,
            RecorderEngine::Ffmpeg,
            RecorderSegmentMode::Off,
            now(),
            None,
        );
        assert!(b.recording_finish_ffmpeg_attempt(&proc, false, true));

        // The next LiveSession degrades for that room and does not fall back
        // to the still-usable global account.
        let (attempt2, media2, video2, records2) =
            begin_danmaku_attempt(&b, &dir, 5611, "dm-expiry-2", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let expired = danmaku_row_for(&snap, "dm-expiry-2");
        assert_eq!(expired.auth, recording::DanmakuAuthMode::Degraded);
        assert_eq!(expired.auth_account_id.as_deref(), Some("acct-alt"));
        assert_eq!(expired.auth_account_label.as_deref(), Some("备用弹幕号"));
        assert_eq!(
            expired.auth_degraded_reason.as_deref(),
            Some(recording::DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        let proc = danmaku_proc(
            &attempt2,
            "dm-expiry-2",
            5611,
            &records2,
            &video2,
            &media2,
            RecorderEngine::Ffmpeg,
            RecorderSegmentMode::Off,
            now(),
            None,
        );
        assert!(b.recording_finish_ffmpeg_attempt(&proc, false, true));

        // Delete the selected account: the next session keeps the deleted id
        // for audit with no label and still does not use the global account.
        lock(&b.inner.accounts)
            .accounts
            .retain(|account| account.id != "acct-alt");
        begin_danmaku_attempt(&b, &dir, 5611, "dm-expiry-3", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let deleted = danmaku_row_for(&snap, "dm-expiry-3");
        assert_eq!(deleted.auth, recording::DanmakuAuthMode::Degraded);
        assert_eq!(deleted.auth_account_id.as_deref(), Some("acct-alt"));
        assert_eq!(deleted.auth_account_label, None);
        assert_eq!(
            deleted.auth_degraded_reason.as_deref(),
            Some(recording::DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE)
        );
        assert_eq!(snap.settings.recorder_danmaku_account_id, "acct-main");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_room_overrides_rejects_invalid_danmaku_account_ids() {
        let (b, dir) = backend();
        add_live_room(&b, 5630, Some(RecorderEngine::Ffmpeg), false);
        let mut valid = b.room_overrides(5630).unwrap();
        valid.danmaku_account =
            Some(recording::DanmakuAccountSelection::Account("acct-room".into()));
        b.set_room_overrides(5630, valid.clone()).unwrap();
        let invalid_ids = [
            String::new(),
            "   ".to_string(),
            "bad\u{0007}id".to_string(),
            "x".repeat(129),
        ];
        for invalid in invalid_ids {
            let mut candidate = valid.clone();
            candidate.danmaku_account =
                Some(recording::DanmakuAccountSelection::Account(invalid.clone()));
            let err = b.set_room_overrides(5630, candidate).unwrap_err();
            assert!(
                err.contains("danmaku_account") || err.contains("弹幕采集账户"),
                "{err}"
            );
            assert_eq!(
                b.room_overrides(5630),
                Some(valid.clone()),
                "invalid id {invalid:?} must not replace the saved overrides"
            );
        }
        // Explicit anonymous is a valid override and persists.
        let mut anonymous = valid;
        anonymous.danmaku_account = Some(recording::DanmakuAccountSelection::Anonymous);
        b.set_room_overrides(5630, anonymous.clone()).unwrap();
        assert_eq!(b.room_overrides(5630), Some(anonymous));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_and_mesio_time_segments_each_get_a_same_base_xml() {
        for engine in [RecorderEngine::Ffmpeg, RecorderEngine::Mesio] {
            let (b, dir) = backend();
            enable_danmaku(&b, |_| {});
            let records = dir.join("records");
            let room_dir = records.join("6600");
            std::fs::create_dir_all(&room_dir).unwrap();
            let output = room_dir.join("show.flv");
            let started = now();
            let (attempt_id, media_id) = b
                .recording_begin_ffmpeg_attempt(
                    6600, "dm-time-segments", &output, None, &records, "主播", "标题",
                    recording::AttemptTrigger::Manual, started, engine, engine, None,
                )
                .unwrap();
            assert!(media_id.is_empty(), "segmented attempts create rows per part");
            let part = |index: u32| room_dir.join(format!("show_part{index:03}.flv"));
            std::fs::write(part(0), vec![1u8; 40]).unwrap();
            std::fs::write(part(1), vec![2u8; 50]).unwrap();
            let proc = danmaku_proc(
                &attempt_id, "dm-time-segments", 6600, &records, &output, "",
                engine, RecorderSegmentMode::Time, started, None,
            );
            // First reconcile: part 0 is superseded (closed), part 1 is open.
            b.reconcile_recording_parts(&proc.part_context(), false, true);
            let snap = b.snapshot();
            let open_binding = snap.recording.danmaku_bindings.iter().find(|binding| binding.state == recording::DanmakuBindingState::Open).expect("part 1 is the open target");
            let anchor = open_binding.anchor_tick_ms;
            assert!(crate::danmaku_binding::push_transport_event(
                &b.inner,
                "dm-time-segments",
                danmaku_chat_event(anchor + 700, "in-part-1"),
            ));
            crate::danmaku_binding::tick_active_sessions(&b.inner);
            // A third part appears: part 1 closes and seals with its row, part 2 opens.
            std::fs::write(part(2), vec![3u8; 60]).unwrap();
            b.reconcile_recording_parts(&proc.part_context(), false, true);
            let sealed = b.finalize_recording_parts(&proc, true);
            assert_eq!(sealed.valid_count, 3);
            for index in 0..3 {
                let video = part(index);
                let xml = video.with_extension("xml");
                assert!(video.is_file() && xml.is_file(), "{} must have a same-base XML (engine {})", video.display(), engine.label());
                let text = std::fs::read_to_string(&xml).unwrap();
                assert!(text.trim_end().ends_with("</i>"), "{text}");
            }
            let text1 = std::fs::read_to_string(part(1).with_extension("xml")).unwrap();
            assert!(text1.contains("in-part-1"), "row is in the segment that was target: {text1}");
            assert!(text1.contains("p=\"0.700,"), "row offset is measured from the part's anchor tick (H1): {text1}");
            let snap = b.snapshot();
            let bindings: Vec<_> = snap.recording.danmaku_bindings.iter().filter(|binding| binding.session_id == "dm-time-segments").collect();
            assert_eq!(bindings.len(), 3, "one binding per accepted part");
            assert!(bindings.iter().all(|binding| binding.state == recording::DanmakuBindingState::Sealed), "{bindings:?}");
            let mut ordinals: Vec<u32> = bindings.iter().map(|binding| binding.ordinal).collect();
            ordinals.sort();
            assert_eq!(ordinals, vec![0, 1, 2]);
            let video_rows: Vec<_> = snap.recording.media_files.iter().filter(|media| media.owner == recording::MediaFileOwner::attempt(attempt_id.clone()) && media.kind == recording::MediaFileKind::Video).collect();
            assert_eq!(video_rows.len(), 3);
            let xml_rows: Vec<_> = snap.recording.media_files.iter().filter(|media| media.owner == recording::MediaFileOwner::attempt(attempt_id.clone()) && media.kind == recording::MediaFileKind::Danmaku).collect();
            assert_eq!(xml_rows.len(), 3);
            for xml in &xml_rows {
                assert_eq!(xml.state, recording::MediaFileState::Closed);
                assert!(xml.path.ends_with(".xml"));
            }
            assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
            b.recording_finish_ffmpeg_attempt(&proc, false, true);
            let snap = b.snapshot();
            let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
            assert_eq!(attempt.state, recording::AttemptState::Completed, "{engine:?}");
            assert_eq!(snap.recording.media_files.iter().filter(|m| m.owner == recording::MediaFileOwner::attempt(attempt_id.clone()) && m.kind == recording::MediaFileKind::Video).count(), 3);
            assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
            b.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn embedded_empty_part_gets_no_row_or_xml_and_discards_buffered_rows() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("embedded-empty");
        let room_dir = records.join("6601");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("show.flv");
        let started = now();
        let (attempt_id, _media_id) = b
            .recording_begin_ffmpeg_attempt(
                6601, "dm-embedded-empty", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv, None,
            )
            .unwrap();
        let part0 = room_dir.join("show_PART000.flv");
        let part1 = room_dir.join("show_PART001.flv");
        std::fs::write(&part0, vec![1u8; 32]).unwrap();
        std::fs::write(&part1, vec![2u8; 16]).unwrap();
        let proc_with = |closed: Vec<embedded_engine::NativePartRecord>| {
            danmaku_proc(
                &attempt_id, "dm-embedded-empty", 6601, &records, &output, "",
                RecorderEngine::BililiveFlv, RecorderSegmentMode::Size, started,
                Some(embedded_engine::NativeReportHandle::new(embedded_engine::NativeReport {
                    started: true,
                    closed_parts: closed,
                    ..Default::default()
                })),
            )
        };
        // First observe only the valid part: it becomes video+xml (sealed).
        let first = proc_with(vec![embedded_engine::NativePartRecord { path: part0.clone(), has_media: Some(true) }]);
        b.reconcile_recording_parts(&first.part_context(), false, true);
        let snap = b.snapshot();
        assert_eq!(snap.recording.danmaku_bindings.len(), 1);
        assert_eq!(snap.recording.danmaku_bindings[0].state, recording::DanmakuBindingState::Sealed);
        assert!(part0.with_extension("xml").is_file());
        // Rows while no target is open are buffered in the actor.
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-embedded-empty",
            danmaku_chat_event(bililiveloom_danmaku::host_tick_ms() + 50, "buffered-for-next"),
        ));
        // The engine reports duplicate valid records plus a metadata-only part
        // flagged has_media=false that was never observed open (not in
        // opened_parts). H3: that empty record must not open an ephemeral
        // target that drains the shared pre-open buffer, and it must not be
        // counted twice.
        let second = proc_with(vec![
            embedded_engine::NativePartRecord { path: part0.clone(), has_media: Some(true) },
            embedded_engine::NativePartRecord { path: part0.clone(), has_media: Some(true) },
            embedded_engine::NativePartRecord { path: part1.clone(), has_media: Some(false) },
        ]);
        // Recording events are published through the EventHub now that the
        // legacy live ledger is gone; capture them for the duplicate check.
        let captured = capture_events(&b);
        let summary = b.finalize_recording_parts(&second, true);
        assert_eq!(summary.valid_count, 1, "duplicate PartClosed records are counted once");
        assert_eq!(summary.total_bytes, 32);
        assert!(!part1.exists(), "metadata-only part removed");
        assert!(!part1.with_extension("xml").exists(), "no XML for an empty part");
        let snap = b.snapshot();
        let owned: Vec<_> = snap.recording.media_files.iter().filter(|media| media.owner == recording::MediaFileOwner::attempt(attempt_id.clone())).collect();
        assert_eq!(owned.iter().filter(|media| media.kind == recording::MediaFileKind::Video).count(), 1, "empty part has no video row");
        assert!(owned.iter().all(|media| Path::new(&media.path) != part1), "empty part never reaches media rows");
        assert_eq!(snap.recording.danmaku_bindings.len(), 1, "no binding for the empty part");
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.dropped_empty_segment_rows, 0, "a never-opened empty part must not drain the shared buffer: {stats:?}");
        assert_eq!(stats.buffered_rows, 1, "the row stays buffered for the next segment: {stats:?}");
        assert_eq!(stats.written_total, 0);
        let events_before = captured
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.event.event_type == "FileClosed")
            .count();
        b.recording_finish_ffmpeg_attempt(&second, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "at least one non-empty part succeeds the attempt");
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.dropped_unassigned_at_end_rows, 1, "post-roll buffer dropped at session end: {stats:?}");
        assert_eq!(stats.dropped_empty_segment_rows, 0);
        let events_after = captured
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.event.event_type == "FileClosed")
            .count();
        assert_eq!(events_after, events_before, "duplicate PartClosed records never emit extra FileClosed events");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ledger_test_payload(id: &str, room: u32, relative: &str) -> Value {
        json!({
            "version": 3, "id": id, "type": "recording.output.closed",
            "occurredAt": "2026-12-28T12:00:00Z",
            "room": {"number": room, "name": "测试主播", "title": "账本测试标题"},
            "data": {"SessionId": format!("{id}-session"), "RelativePath": relative, "FileSize": 64, "MediaDurationSeconds": 3.0}
        })
    }

    #[test]
    fn webhook_ledger_persists_across_reopen_and_replay_is_not_republished() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        let payload = ledger_test_payload("evt-ledger-reopen", 5440, "5440/ledger.flv");
        let first = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload.clone())
            .unwrap();
        assert_eq!(first, "事件已接收");
        assert_eq!(emitted.lock().unwrap().len(), 1);

        let ledger_path = dir.join(crate::webhook_ledger::LEDGER_FILE);
        assert!(ledger_path.is_file(), "the ledger must be persisted when an event is accepted");
        let text = std::fs::read_to_string(&ledger_path).unwrap();
        assert!(text.contains("evt-ledger-reopen"));
        // Only metadata: no raw payload, title, path or session id.
        for forbidden in ["raw", "测试主播", "账本测试标题", "ledger.flv", "evt-ledger-reopen-session"] {
            assert!(
                !text.contains(forbidden),
                "ledger must stay metadata-only, found {forbidden}: {text}"
            );
        }
        assert!(!dir.join("live.json").exists(), "legacy live.json must no longer be written");
        let sessions_before = b.snapshot().recording.sessions.len();
        b.shutdown();
        drop(b);

        // Reopen the same data directory: the ledger loads from disk, the
        // replay is rejected before domain mapping or EventHub publish, and
        // history is not duplicated.
        let b = Backend::open(&dir).unwrap();
        let emitted = capture_events(&b);
        let replay = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload)
            .unwrap();
        assert!(replay.contains("重复"), "replay after restart must be a duplicate: {replay}");
        assert!(emitted.lock().unwrap().is_empty(), "a duplicate must not be republished");
        assert_eq!(lock(&b.inner.webhook_ledger).entries.len(), 1);
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), sessions_before, "duplicate must not be re-mapped");
        assert_eq!(
            snap.recording
                .media_files
                .iter()
                .filter(|media| media.relative_path == "5440/ledger.flv")
                .count(),
            1
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bililive_domain_mapping_failure_does_not_mark_the_event_seen_and_retry_succeeds() {
        let (b, dir) = backend();
        let emitted = capture_events(&b);
        // Make the next recording-store save fail validation (duplicate rooms).
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            store.rooms.push(recording::Room::new(9997, true, now()));
            store.rooms.push(recording::Room::new(9997, true, now()));
        }
        let payload = ledger_test_payload("evt-domain-retry", 5440, "5440/domain-retry.flv");
        let error = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload.clone())
            .expect_err("a failed domain save must be reported to the provider");
        assert!(error.contains("录播姬"), "unexpected error: {error}");
        assert!(
            !lock(&b.inner.webhook_ledger).is_seen("bililive_recorder", "evt-domain-retry"),
            "a mapping/save failure must not permanently mark the event seen"
        );
        assert!(emitted.lock().unwrap().is_empty(), "the failed event is not published");
        assert!(b.snapshot().recording.sessions.is_empty());

        // Repair the store; the provider's retry must be accepted and mapped.
        {
            let mut guard = lock(&b.inner.recording_store);
            guard.as_mut().unwrap().rooms.retain(|room| room.room_id != 9997);
        }
        let message = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload.clone())
            .expect("retry after repair");
        assert_eq!(message, "事件已接收");
        assert!(lock(&b.inner.webhook_ledger).is_seen("bililive_recorder", "evt-domain-retry"));
        assert_eq!(emitted.lock().unwrap().len(), 1, "the retried event is published exactly once");
        let snap = b.snapshot();
        assert_eq!(snap.recording.sessions.len(), 1, "the retry maps the recording exactly once");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        // Once durably accepted, redelivery is an ordinary duplicate again.
        let again = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload)
            .unwrap();
        assert!(again.contains("重复"), "{again}");
        assert_eq!(emitted.lock().unwrap().len(), 1);
        assert_eq!(b.snapshot().recording.sessions.len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_case_variant_paths_dedupe_media_rows_and_anchor_from_callback() {
        if !cfg!(windows) {
            return;
        }
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("embedded-case");
        let room_dir = records.join("6602");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("show.flv");
        let on_disk = room_dir.join("Show_PART000.flv");
        std::fs::write(&on_disk, vec![9u8; 24]).unwrap();
        // A later attempt whose base differs only by case must not reuse the
        // existing parts' physical names (Windows names are case-insensitive).
        let base_with_suffix = embedded_engine::unique_output_path(&output);
        assert_ne!(base_with_suffix, output, "case-variant existing part must reserve the base");
        let started = now();
        let (attempt_id, _media_id) = b
            .recording_begin_ffmpeg_attempt(
                6602, "dm-embedded-case", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv, None,
            )
            .unwrap();
        // The engine callback reports the path with a different case spelling
        // twice; the opened fact uses yet another case. Only one media row,
        // one XML and one size count may result.
        let variant_upper = room_dir.join("SHOW_PART000.FLV");
        let proc = danmaku_proc(
            &attempt_id, "dm-embedded-case", 6602, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Size, started,
            Some(embedded_engine::NativeReportHandle::new(embedded_engine::NativeReport {
                started: true,
                opened_parts: vec![embedded_engine::NativeOpenPart {
                    path: on_disk.clone(),
                    session_id: Some("engine-session".into()),
                    opened_at: Some(started),
                }],
                closed_parts: vec![
                    embedded_engine::NativePartRecord { path: on_disk.clone(), has_media: Some(true) },
                    embedded_engine::NativePartRecord { path: variant_upper, has_media: Some(true) },
                    embedded_engine::NativePartRecord { path: on_disk.clone(), has_media: Some(true) },
                ],
                ..Default::default()
            })),
        );
        let summary = b.finalize_recording_parts(&proc, true);
        assert_eq!(summary.valid_count, 1, "case-variant duplicate reports must not double count");
        assert_eq!(summary.total_bytes, 24);
        let snap = b.snapshot();
        let owned: Vec<_> = snap.recording.media_files.iter().filter(|media| media.owner == recording::MediaFileOwner::attempt(attempt_id.clone()) && media.kind == recording::MediaFileKind::Video).collect();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].path, on_disk.to_string_lossy(), "the on-disk spelling is stored");
        assert_eq!(owned[0].size_bytes, 24);
        let binding = snap.recording.danmaku_bindings.iter().find(|binding| binding.attempt_id == attempt_id).unwrap();
        assert_eq!(binding.anchor_quality, recording::DanmakuAnchorQuality::Callback, "opened fact matched case-insensitively");
        assert!(on_disk.with_extension("xml").is_file());
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        assert!(b.snapshot().recording.validate().is_empty());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_ledger_is_backed_up_warned_and_does_not_block_ingest() {
        let (b, dir) = backend();
        b.shutdown();
        drop(b);
        let ledger_path = dir.join(crate::webhook_ledger::LEDGER_FILE);
        std::fs::write(&ledger_path, b"{ broken ledger").unwrap();

        let b = Backend::open(&dir).unwrap();
        let error = b
            .snapshot()
            .state_error
            .expect("a corrupt ledger must surface a backend warning");
        assert!(
            error.contains("WebHook 幂等账本") && error.contains("无法解析"),
            "unexpected warning: {error}"
        );
        assert!(lock(&b.inner.webhook_ledger).entries.is_empty());
        let backups = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("webhook-ledger.json.corrupt-")
            })
            .count();
        assert_eq!(backups, 1, "the corrupt ledger is backed up beside the original");
        assert_eq!(
            std::fs::read(&ledger_path).unwrap(),
            b"{ broken ledger",
            "the original corrupt bytes are preserved"
        );

        // Ingest still works and the next successful save replaces the bad file.
        let emitted = capture_events(&b);
        let message = b
            .inner
            .clone()
            .ingest_webhook(
                crate::webhook::WEBHOOK_PATH,
                ledger_test_payload("evt-after-corrupt", 5440, "5440/after-corrupt.flv"),
            )
            .unwrap();
        assert_eq!(message, "事件已接收");
        assert_eq!(emitted.lock().unwrap().len(), 1);
        assert!(lock(&b.inner.webhook_ledger).is_seen("bililive_recorder", "evt-after-corrupt"));
        let recovered = std::fs::read_to_string(&ledger_path).unwrap();
        assert!(recovered.contains("evt-after-corrupt"));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_fallback_keeps_the_same_danmaku_session_and_transport() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 5445, "dm-fallback", RecorderEngine::BililiveFlv);
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media_id,
            Some(1_700_000_000_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        close_video_row(&b, &media_id, 64);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        let before = b.snapshot();
        let danmaku_id = before
            .recording
            .sessions
            .iter()
            .find(|s| s.id == "dm-fallback")
            .unwrap()
            .danmaku_session
            .clone()
            .unwrap();
        // Preferred attempt ends; LiveSession and DanmakuSession stay open.
        let proc = danmaku_proc(
            &attempt_id, "dm-fallback", 5445, &records, &video, &media_id,
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, false);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed);
        let live = snap.recording.sessions.iter().find(|s| s.id == "dm-fallback").unwrap();
        assert_ne!(live.state, recording::LiveSessionState::Ended, "session stays live for fallback");
        let danmaku = snap.recording.danmaku_sessions.iter().find(|d| d.id == danmaku_id).unwrap();
        assert_ne!(danmaku.state, recording::DanmakuSessionState::Stopped, "danmaku session survives attempt end");
        assert_eq!(crate::danmaku_binding::active_session_ids(&b.inner), vec!["dm-fallback".to_string()]);

        // FFmpeg fallback attempt joins the same LiveSession.
        let output2 = records.join("5445").join("fallback.flv");
        std::fs::write(&output2, vec![5u8; 80]).unwrap();
        let (attempt2, media2) = b
            .recording_begin_fallback_attempt(
                5445, "dm-fallback", &output2, Some(&output2), &records, "主播", "标题",
                now(), RecorderEngine::BililiveFlv, "engine failed".into(),
                None,
            )
            .unwrap();
        let snap = b.snapshot();
        assert_eq!(snap.recording.danmaku_sessions.len(), 1, "fallback must not create a second danmaku session/socket");
        let live = snap.recording.sessions.iter().find(|s| s.id == "dm-fallback").unwrap();
        assert_eq!(live.danmaku_session.as_deref(), Some(danmaku_id.as_str()));
        assert_eq!(live.attempts.len(), 2);
        assert_eq!(crate::danmaku_binding::active_session_ids(&b.inner), vec!["dm-fallback".to_string()]);
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &media2,
            Some(1_700_000_001_000),
            recording::DanmakuAnchorQuality::Observed,
        );
        let snap = b.snapshot();
        let binding2 = snap.recording.danmaku_bindings.iter().find(|b| b.video_media_id == media2).unwrap();
        assert_eq!(binding2.attempt_id, attempt2);
        assert_eq!(binding2.danmaku_session_id, danmaku_id);
        assert_eq!(binding2.ordinal, 1, "ordinal is session-wide across attempts");
        close_video_row(&b, &media2, 80);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media2, true);
        let proc2 = danmaku_proc(
            &attempt2, "dm-fallback", 5445, &records, &output2, &media2,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc2, false, true);
        let snap = b.snapshot();
        let live = snap.recording.sessions.iter().find(|s| s.id == "dm-fallback").unwrap();
        assert_eq!(live.state, recording::LiveSessionState::Ended);
        let danmaku = snap.recording.danmaku_sessions.iter().find(|d| d.id == danmaku_id).unwrap();
        assert_eq!(danmaku.state, recording::DanmakuSessionState::Stopped);
        assert_eq!(snap.recording.danmaku_bindings.len(), 2);
        assert_eq!(snap.recording.danmaku_sessions.len(), 1);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn transport_overflow_drops_are_counted_in_visible_session_counters() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 5446, "dm-overflow", RecorderEngine::Ffmpeg);
        crate::danmaku_binding::record_ingress_drops(&b.inner, "dm-overflow", 3);
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let snap = b.snapshot();
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.dropped_transport_overflow_events, 3, "overflow drops are counted and visible: {stats:?}");
        let proc = danmaku_proc(
            &attempt_id, "dm-overflow", 5446, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.dropped_transport_overflow_events, 3, "counter survives the session stop checkpoint");
        assert_eq!(snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state, recording::AttemptState::Completed);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn embedded_engine_records_part000_video_and_same_base_xml() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .canonicalize()
            .unwrap();
        let candidates = [
            std::env::var_os("BILILIVELOOM_NATIVE_ENGINE_DIR")
                .map(PathBuf::from)
                .unwrap_or_default(),
            workspace
                .join("native")
                .join("dist")
                .join("engine")
                .join("win-x64")
                .join("hostfxr")
                .join("engine"),
            workspace
                .join("native")
                .join("BililiveFlvEngine")
                .join("bin")
                .join("Release")
                .join("net10.0"),
        ];
        let Some(_engine_dir) = candidates
            .into_iter()
            .find(|dir| !dir.as_os_str().is_empty() && dir.join("BililiveFlvEngine.dll").is_file())
        else {
            eprintln!("skipped: native embedded engine artifacts not built");
            return;
        };
        let fixture = workspace.join("native").join("fixtures").join("sample20s.flv");
        let Ok(data) = std::fs::read(&fixture) else {
            eprintln!("skipped: native fixture missing");
            return;
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buffer = [0u8; 1024];
                let mut request = Vec::new();
                loop {
                    let read = stream.read(&mut buffer).unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&data);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });
        let (b, dir) = backend();
        let records = dir.join("embedded-real");
        let mut settings = b.snapshot().settings;
        settings.recorder_engine = RecorderEngine::BililiveFlv;
        settings.records_dir = records.to_string_lossy().into_owned();
        settings.recorder_segment_mode = RecorderSegmentMode::Off;
        settings.recorder_danmaku = true;
        settings.recorder_danmaku_gift = true;
        b.save_settings(settings).unwrap();
        lock(&b.inner.ffmpeg_rooms).push(FfmpegManagedRoom {
            room_id: 8801,
            auto_record: false,
            name: "主播".into(),
            title: "标题".into(),
            ..Default::default()
        });
        b.recording_adopt_engine_rooms();
        let mut overrides = b.room_overrides(8801).unwrap_or_default();
        overrides.engine = Some(RecorderEngine::BililiveFlv);
        b.set_room_overrides(8801, overrides).unwrap();
        let mut info = LiveRoomInfo::default();
        info.room_id = 8801;
        info.live_status = 1;
        info.uname = "主播".into();
        info.title = "标题".into();
        lock(&b.inner.room_cache).insert(8801, info);
        *lock(&b.inner.test_play_info) = Some(json!({
            "playurl_info": {"playurl": {"stream": [{
                "protocol_name": "http_stream",
                "format": [{"format_name": "flv", "codec": [{
                    "codec_name": "avc",
                    "current_qn": 10000,
                    "base_url": "/live.flv",
                    "url_info": [{"host": format!("http://127.0.0.1:{port}"), "extra": ""}]
                }]}]
            }]}}
        }));
        b.start_room_recording(8801).expect("embedded recording start");
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            b.reconcile_active_parts(true);
            b.ffmpeg_reap_finished();
            let terminal = b
                .snapshot()
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.room_id == 8801)
                .is_some_and(|attempt| attempt.state.is_terminal());
            if terminal {
                break;
            }
            if Instant::now() > deadline {
                let _ = b.stop_room_recording(8801);
                panic!("embedded recording did not finish within 60s");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.room_id == 8801).unwrap();
        assert_eq!(
            attempt.state,
            recording::AttemptState::Completed,
            "embedded attempt failed: {:?}",
            attempt.error
        );
        let videos: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| {
                media.owner == recording::MediaFileOwner::attempt(attempt.id.clone())
                    && media.kind == recording::MediaFileKind::Video
            })
            .collect();
        assert!(!videos.is_empty(), "no embedded media rows");
        for video in &videos {
            let path = PathBuf::from(&video.path);
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            assert!(name.contains("_PART000") && name.ends_with(".flv"), "unexpected embedded part name: {name}");
            assert!(path.is_file(), "embedded part missing on disk: {}", path.display());
            let xml = path.with_extension("xml");
            assert!(xml.is_file(), "embedded part has no same-base XML: {}", xml.display());
            let text = std::fs::read_to_string(&xml).unwrap();
            assert!(text.trim_end().ends_with("</i>"), "XML not closed: {text}");
            assert!(text.contains("session_id=\""), "{text}");
            let binding = snap
                .recording
                .danmaku_bindings
                .iter()
                .find(|binding| binding.video_media_id == video.id)
                .expect("every accepted embedded part has a binding");
            assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
            assert_eq!(binding.xml_media_id, snap.recording.media_files.iter().find(|media| media.path == xml.to_string_lossy()).unwrap().id);
            // H1: the persisted anchor tick tracks the anchor wall time (a
            // PartOpened callback observed a tick later must not shift rows).
            let now_tick = bililiveloom_danmaku::host_tick_ms();
            let now_wall = chrono::Utc::now().timestamp_millis();
            let tick_age = now_tick.saturating_sub(binding.anchor_tick_ms);
            let wall_age = (now_wall - binding.anchor_unix_ms).max(0) as u64;
            assert!(
                tick_age.abs_diff(wall_age) <= 2_000,
                "H1: embedded anchor tick age {tick_age}ms must track anchor wall age {wall_age}ms"
            );
        }
        let session = snap.recording.sessions.iter().find(|session| session.id == attempt.session_id).unwrap();
        assert!(!session.danmaku_session.as_deref().is_some_and(|id| id.is_empty()));
        let danmaku = snap.recording.danmaku_sessions.iter().find(|d| d.session_id == attempt.session_id).unwrap();
        assert_eq!(danmaku.state, recording::DanmakuSessionState::Stopped);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_ledger_is_preserved_and_ingest_keeps_working() {
        let (b, dir) = backend();
        b.shutdown();
        drop(b);
        // A directory in place of the ledger file makes load hit an I/O error.
        std::fs::create_dir_all(dir.join(crate::webhook_ledger::LEDGER_FILE)).unwrap();
        let b = Backend::open(&dir).unwrap();
        // Startup preserved the unreadable path (moved aside) so the next save
        // cannot silently replace it.
        let preserved: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("webhook-ledger.json.corrupt-"))
            .collect();
        assert_eq!(preserved.len(), 1, "{preserved:?}");
        let load_warning = b.snapshot().state_error.unwrap_or_default();
        assert!(load_warning.contains("无法读取 WebHook 幂等账本"), "{load_warning}");
        let emitted = capture_events(&b);
        let payload = ledger_test_payload("evt-ledger-io", 5440, "5440/ledger-io.flv");
        let message = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload.clone())
            .unwrap();
        assert_eq!(message, "事件已接收", "ledger I/O must not block ingest");
        assert_eq!(emitted.lock().unwrap().len(), 1, "the event is still published");
        assert!(lock(&b.inner.webhook_ledger).is_seen("bililive_recorder", "evt-ledger-io"));
        // The ledger path is now free, so the event is durably recorded.
        assert!(dir.join(crate::webhook_ledger::LEDGER_FILE).is_file());
        // In-memory dedupe still prevents a second publish in this process.
        let again = b
            .inner
            .clone()
            .ingest_webhook(crate::webhook::WEBHOOK_PATH, payload)
            .unwrap();
        assert!(again.contains("重复"), "{again}");
        assert_eq!(emitted.lock().unwrap().len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_live_history_is_imported_once_and_old_ids_seed_the_ledger() {
        let dir = std::env::temp_dir().join(format!("blt-legacy-backend-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        write_json(&settings_path(&dir), &settings).unwrap();
        let fixture = include_str!("../tests/fixtures/legacy-live.json");
        std::fs::write(dir.join("live.json"), fixture).unwrap();

        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert!(!dir.join("live.json").exists(), "live.json is archived after a successful import");
        let archives = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("live.legacy-"))
            .count();
        assert_eq!(archives, 1);
        assert!(snap.recording.legacy_live_imported);
        let legacy_sessions: Vec<_> = snap
            .recording
            .sessions
            .iter()
            .filter(|session| session.id.starts_with("legacy-live:"))
            .collect();
        assert_eq!(
            legacy_sessions.len(),
            8,
            "every fixture session that adds new media is imported (all-duplicate rows are dropped)"
        );
        assert!(legacy_sessions.iter().all(|session| {
            session.state == recording::LiveSessionState::Ended
                && session.end_reason == Some(recording::LiveEndReason::LegacyImport)
        }));
        assert!(snap.recording.rooms.is_empty(), "the import is history only and never upserts rooms");
        assert!(
            snap.inbox.items.iter().any(|item| item.title == "旧版直播记录已导入"),
            "a successful import is announced in the inbox"
        );
        let startup = snap.state_error.clone().unwrap_or_default();
        assert!(!startup.contains("尚未完成"), "the fixture must import cleanly: {startup}");
        assert!(!startup.contains("无法解析"), "{startup}");
        assert!(
            startup.contains("直播间号为 0"),
            "skipped legacy rows are surfaced as backend warnings: {startup}"
        );

        // Old raw event ids (migrated as source "legacy") dedupe from any provider.
        let emitted = capture_events(&b);
        let records_dir = std::path::PathBuf::from(&snap.settings.records_dir);
        let old_path = records_dir.join("custom").join("old.flv");
        std::fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        std::fs::write(&old_path, b"old").unwrap();
        let replay = b
            .inner
            .clone()
            .ingest_webhook(
                crate::webhook::CUSTOM_WEBHOOK_PATH,
                json!({
                    "id": "old-event-closed", "event": "FileClosed",
                    "filePath": old_path.to_string_lossy(), "roomId": "5440",
                    "time": "2026-12-28T12:00:00Z", "title": "旧事件重投", "username": "主播"
                }),
            )
            .unwrap();
        assert!(replay.contains("重复"), "an old live.json event id must dedupe: {replay}");
        assert!(emitted.lock().unwrap().is_empty(), "an old migrated id must not be republished");

        // A genuinely new BililiveRecorder event is accepted, recorded in the
        // ledger, mapped into the domain store and published to EventHub.
        let message = b
            .inner
            .clone()
            .ingest_webhook(
                crate::webhook::WEBHOOK_PATH,
                json!({
                    "version": 3, "id": "evt-new-after-upgrade", "type": "recording.output.closed",
                    "occurredAt": "2026-12-28T12:00:00Z",
                    "room": {"number": 5440, "name": "主播", "title": "升级后的直播"},
                    "data": {"SessionId": "post-upgrade-session", "RelativePath": "5440/after.flv", "FileSize": 10, "MediaDurationSeconds": 2.0}
                }),
            )
            .unwrap();
        assert_eq!(message, "事件已接收");
        {
            let seen = emitted.lock().unwrap();
            assert_eq!(seen.len(), 1, "the new event is published once");
            assert_eq!(seen[0].event.id, "evt-new-after-upgrade");
            assert_eq!(seen[0].source, EventSource::BililiveRecorder);
        }
        assert!(lock(&b.inner.webhook_ledger).is_seen("bililive_recorder", "evt-new-after-upgrade"));
        let snap = b.snapshot();
        let media = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.relative_path == "5440/after.flv")
            .expect("the new BililiveRecorder event still maps into the domain store");
        assert_eq!(media.kind, recording::MediaFileKind::Video);
        assert_eq!(media.state, recording::MediaFileState::Closed);
        assert_eq!(media.size_bytes, 10);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_domain_store_load_skips_legacy_live_import_and_retries_later() {
        let dir = std::env::temp_dir().join(format!("blt-legacy-no-store-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("recording")).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        write_json(&settings_path(&dir), &settings).unwrap();
        let fixture = include_str!("../tests/fixtures/legacy-live.json");
        std::fs::write(dir.join("live.json"), fixture).unwrap();
        let store_path = dir.join("recording").join("store.json");
        std::fs::write(&store_path, b"{ broken store").unwrap();

        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert!(snap.recording.sessions.is_empty(), "the domain store failed to load");
        assert!(dir.join("live.json").is_file(), "live.json must stay untouched without a domain store");
        assert_eq!(
            std::fs::read(&store_path).unwrap(),
            b"{ broken store",
            "an unreadable domain store is never overwritten by the import"
        );
        let archives = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("live.legacy-"))
            .count();
        assert_eq!(archives, 0, "no archive while the domain store is unavailable");
        assert!(
            lock(&b.inner.webhook_ledger).entries.is_empty(),
            "ledger seeding is skipped together with the domain import"
        );
        assert!(!dir.join(crate::webhook_ledger::LEDGER_FILE).exists());
        assert!(
            snap.state_error
                .as_deref()
                .unwrap_or("")
                .contains("录制领域存储未加载"),
            "unexpected state_error: {:?}",
            snap.state_error
        );
        b.shutdown();
        drop(b);

        // Once the domain store can be created again, the next startup imports
        // the still-untouched legacy file.
        std::fs::remove_file(&store_path).unwrap();
        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert!(snap.recording.legacy_live_imported);
        assert!(snap
            .recording
            .sessions
            .iter()
            .any(|session| session.id == "legacy-live:ended-session"));
        assert!(!dir.join("live.json").exists());
        assert!(lock(&b.inner.webhook_ledger)
            .entries
            .iter()
            .any(|entry| entry.source == "legacy" && entry.id == "old-event-closed"));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dashboard_recording_stats_come_from_the_domain_store_only() {
        let (b, dir) = backend();
        let before = b.snapshot().stats;
        assert_eq!(
            (before.recordings, before.active_recordings, before.recorded_bytes),
            (0, 0, 0),
            "a fresh domain store starts with zero recording figures"
        );
        // Two domain sessions: one live (Video Closed + Cover media) and one
        // ended. The non-video row must never affect counts or totals, and the
        // runtime recorder cache must not either.
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            let now = now();
            let attempt_id = "stats-session:attempt:1".to_string();
            let mut session = recording::LiveSession::start("stats-session", 5440, now);
            session.attempts.push(attempt_id.clone());
            session.media_files.push(format!("{attempt_id}:media:1"));
            session.media_files.push(format!("{attempt_id}:media:2"));
            let mut attempt = recording::RecordingAttempt::new(
                attempt_id.clone(),
                "stats-session",
                5440,
                1,
                recording::AttemptTrigger::Auto,
                recording::EngineKind::Ffmpeg,
                now,
            );
            attempt.state = recording::AttemptState::Running;
            attempt.started_at = Some(now);
            attempt.media_files.push(format!("{attempt_id}:media:1"));
            attempt.media_files.push(format!("{attempt_id}:media:2"));
            let mut video = recording::MediaFile::new(
                format!("{attempt_id}:media:1"),
                "stats-session",
                recording::MediaFileOwner::attempt(attempt_id.clone()),
                recording::MediaFileKind::Video,
                "C:/rec/5440/stats.flv",
                "5440/stats.flv",
                now,
            );
            video.state = recording::MediaFileState::Closed;
            video.size_bytes = 4096;
            video.duration_seconds = Some(65.0);
            video.closed_at = Some(now);
            let mut cover = recording::MediaFile::new(
                format!("{attempt_id}:media:2"),
                "stats-session",
                recording::MediaFileOwner::attempt(attempt_id.clone()),
                recording::MediaFileKind::Cover,
                "C:/rec/5440/stats.jpg",
                "5440/stats.jpg",
                now,
            );
            cover.state = recording::MediaFileState::Closed;
            cover.size_bytes = 999_999;
            cover.duration_seconds = Some(999.0);
            cover.closed_at = Some(now);
            store.sessions.push(session);
            store.attempts.push(attempt);
            store.media_files.push(video);
            store.media_files.push(cover);
            let mut ended = recording::LiveSession::start("stats-ended", 6000, now);
            ended.state = recording::LiveSessionState::Ended;
            ended.ended_at = Some(now);
            ended.end_reason = Some(recording::LiveEndReason::UserStopped);
            ended.updated_at = now;
            store.sessions.push(ended);
            assert!(store.validate().is_empty(), "{:?}", store.validate());
        }
        {
            // Runtime recorder state claims a recording room; stats ignore it.
            let mut rec = lock(&b.inner.recorder);
            rec.cached.rooms.push(RecorderRoom {
                id: "runtime-recording-room".into(),
                room_id: 7777,
                is_streaming: true,
                is_recording: true,
                ..RecorderRoom::default()
            });
        }
        let stats = b.snapshot().stats;
        assert_eq!(stats.recordings, 2, "one per domain session, including the ended one");
        assert_eq!(stats.active_recordings, 1, "only the non-ended session is active");
        assert_eq!(stats.recorded_bytes, 4096, "video media only");
        assert_eq!(stats.recordings_duration, 65.0, "video media only");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Review fixes: H1-H4, M1/M2, L1/L4 ---------------------------------

    /// Create a video media row (Writing) for an attempt/session that was
    /// started without an eager media row (used by the anchor/retry tests).
    #[allow(clippy::too_many_arguments)]
    fn attach_manual_video_row(
        b: &Backend,
        session_id: &str,
        attempt_id: &str,
        room_id: u32,
        records: &Path,
        file_name: &str,
        bytes: &[u8],
        opened_at: chrono::DateTime<chrono::Utc>,
    ) -> (String, PathBuf) {
        let room_dir = records.join(room_id.to_string());
        std::fs::create_dir_all(&room_dir).unwrap();
        let path = room_dir.join(file_name);
        std::fs::write(&path, bytes).unwrap();
        let media_id = uuid::Uuid::new_v4().to_string();
        let relative = path
            .strip_prefix(records)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            let mut next = store.clone();
            let mut media = recording::MediaFile::new(
                media_id.clone(),
                session_id,
                recording::MediaFileOwner::attempt(attempt_id.to_string()),
                recording::MediaFileKind::Video,
                path.to_string_lossy().into_owned(),
                relative,
                opened_at,
            );
            media.mark_writing().unwrap();
            next.media_files.push(media);
            next.attempts
                .iter_mut()
                .find(|attempt| attempt.id == attempt_id)
                .unwrap()
                .media_files
                .push(media_id.clone());
            next.sessions
                .iter_mut()
                .find(|session| session.id == session_id)
                .unwrap()
                .media_files
                .push(media_id.clone());
            next.save(&b.inner.data_dir).unwrap();
            *store = next;
        }
        (media_id, path)
    }

    fn first_danmaku_row_offset(text: &str) -> String {
        text.split("<d p=\"")
            .nth(1)
            .expect("a <d> row")
            .split(',')
            .next()
            .unwrap()
            .to_string()
    }

    fn expected_offset_ms(ms: u64) -> String {
        format!("{}.{:03}", ms / 1000, ms % 1000)
    }

    #[test]
    fn h1_anchor_tick_is_derived_from_anchor_wall_time_for_row_offsets() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("h1-records");
        let room_dir = records.join("5440");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("anchor.flv");
        let started = now();
        let (attempt_id, _) = b
            .recording_begin_ffmpeg_attempt(
                5440, "dm-anchor", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let (video_id, video_path) = attach_manual_video_row(
            &b, "dm-anchor", &attempt_id, 5440, &records, "anchor.flv", &[4u8; 40], started,
        );
        // The anchor wall time is 3.5 s old when the binding is opened (for
        // example an embedded PartOpened observed a tick later, or a time part
        // whose creation time precedes the first observation).
        let anchor_wall = chrono::Utc::now().timestamp_millis() - 3_500;
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &video_id,
            Some(anchor_wall),
            recording::DanmakuAnchorQuality::FileCreation,
        );
        let binding = b
            .snapshot()
            .recording
            .danmaku_bindings
            .into_iter()
            .find(|binding| binding.video_media_id == video_id)
            .unwrap();
        let now_tick = bililiveloom_danmaku::host_tick_ms();
        let now_wall = chrono::Utc::now().timestamp_millis();
        let tick_age = now_tick.saturating_sub(binding.anchor_tick_ms);
        let wall_age = (now_wall - binding.anchor_unix_ms).max(0) as u64;
        assert!(
            tick_age.abs_diff(wall_age) <= 500,
            "H1: anchor tick age {tick_age}ms must match the anchor wall age {wall_age}ms"
        );
        assert!(tick_age >= 3_000, "H1: the old anchor must back-date the tick, got {tick_age}ms");
        let recv_tick = bililiveloom_danmaku::host_tick_ms();
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-anchor",
            danmaku_chat_event(recv_tick, "anchored-row"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        close_video_row(&b, &video_id, 40);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &video_id, true);
        let text = std::fs::read_to_string(video_path.with_extension("xml")).unwrap();
        let expected_ms = recv_tick.saturating_sub(binding.anchor_tick_ms);
        assert_eq!(
            first_danmaku_row_offset(&text),
            expected_offset_ms(expected_ms),
            "H1: row position must be recv_tick - anchor_tick: {text}"
        );
        assert!(
            expected_ms >= 3_000,
            "H1: the row must keep its ~3.5 s offset instead of collapsing to 0.000: {text}"
        );
        let proc = danmaku_proc(
            &attempt_id, "dm-anchor", 5440, &records, &video_path, "",
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, started, None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        assert!(b.snapshot().recording.validate().is_empty(), "{:?}", b.snapshot().recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h1_h2_embedded_part_opened_creates_row_and_binding_and_routes_rows() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("h2-records");
        let room_dir = records.join("6700");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("show.flv");
        let part0 = room_dir.join("show_PART000.flv");
        std::fs::write(&part0, vec![3u8; 24]).unwrap();
        let started = now();
        let (attempt_id, _) = b
            .recording_begin_ffmpeg_attempt(
                6700, "dm-emb-open", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv, None,
            )
            .unwrap();
        let part_opened_wall = chrono::Utc::now() - chrono::Duration::milliseconds(3_200);
        let report_open = embedded_engine::NativeReportHandle::new(embedded_engine::NativeReport {
            started: true,
            opened_parts: vec![embedded_engine::NativeOpenPart {
                path: part0.clone(),
                session_id: Some("native-session".into()),
                opened_at: Some(part_opened_wall),
            }],
            ..Default::default()
        });
        let proc_open = danmaku_proc(
            &attempt_id, "dm-emb-open", 6700, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, started, Some(report_open),
        );
        b.reconcile_recording_parts(&proc_open.part_context(), false, true);
        let snap = b.snapshot();
        let video = snap
            .recording
            .media_files
            .iter()
            .find(|media| {
                media.owner == recording::MediaFileOwner::attempt(attempt_id.clone())
                    && media.kind == recording::MediaFileKind::Video
            })
            .expect("H2: PartOpened must create the video row");
        assert_eq!(video.path, part0.to_string_lossy());
        assert_eq!(video.state, recording::MediaFileState::Writing, "an open part is not closed yet");
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video.id)
            .expect("H2: PartOpened must open a binding");
        assert_eq!(binding.state, recording::DanmakuBindingState::Open);
        assert_eq!(binding.anchor_quality, recording::DanmakuAnchorQuality::Callback);
        let now_tick = bililiveloom_danmaku::host_tick_ms();
        let now_wall = chrono::Utc::now().timestamp_millis();
        let tick_age = now_tick.saturating_sub(binding.anchor_tick_ms);
        let wall_age = (now_wall - binding.anchor_unix_ms).max(0) as u64;
        assert!(
            tick_age.abs_diff(wall_age) <= 500,
            "H1: embedded anchor tick age {tick_age}ms vs PartOpened wall age {wall_age}ms"
        );
        assert!(tick_age >= 2_700, "H1: PartOpened wall time must back-date the anchor tick: {tick_age}ms");
        let temp = PathBuf::from(binding.temp_path.clone().unwrap());
        assert!(temp.is_file(), "temp XML exists while the part is open");
        assert!(!part0.with_extension("xml").exists(), "final XML waits for PartClosed");
        // A row received while the part is open is assigned to its temp XML
        // instead of waiting in the pre-open FIFO until PartClosed.
        let recv_tick = bililiveloom_danmaku::host_tick_ms();
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-emb-open",
            danmaku_chat_event(recv_tick, "during-open-part"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let temp_text = std::fs::read_to_string(&temp).unwrap();
        assert!(temp_text.contains("during-open-part"), "row routed to the open part immediately: {temp_text}");
        // PartClosed with media closes the row and seals the XML.
        let report_closed = embedded_engine::NativeReportHandle::new(embedded_engine::NativeReport {
            started: true,
            opened_parts: vec![embedded_engine::NativeOpenPart {
                path: part0.clone(),
                session_id: Some("native-session".into()),
                opened_at: Some(part_opened_wall),
            }],
            closed_parts: vec![embedded_engine::NativePartRecord {
                path: part0.clone(),
                has_media: Some(true),
            }],
            ..Default::default()
        });
        let proc_closed = danmaku_proc(
            &attempt_id, "dm-emb-open", 6700, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, started, Some(report_closed),
        );
        let summary = b.finalize_recording_parts(&proc_closed, true);
        assert_eq!(summary.valid_count, 1);
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video.id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        let text = std::fs::read_to_string(part0.with_extension("xml")).unwrap();
        assert!(text.contains("during-open-part") && text.trim_end().ends_with("</i>"), "{text}");
        let expected_ms = recv_tick.saturating_sub(binding.anchor_tick_ms);
        assert_eq!(
            first_danmaku_row_offset(&text),
            expected_offset_ms(expected_ms),
            "H1: embedded row offset is recv_tick - PartOpened anchor tick: {text}"
        );
        b.recording_finish_ffmpeg_attempt(&proc_closed, false, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h2_h3_embedded_opened_empty_part_is_retracted_without_stealing_buffered_rows() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("h3-records");
        let room_dir = records.join("6701");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("show.flv");
        let part_empty = room_dir.join("show_PART000.flv");
        let part_valid = room_dir.join("show_PART001.flv");
        std::fs::write(&part_empty, Vec::<u8>::new()).unwrap();
        let started = now();
        let (attempt_id, _) = b
            .recording_begin_ffmpeg_attempt(
                6701, "dm-emb-empty2", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::BililiveFlv,
                RecorderEngine::BililiveFlv, None,
            )
            .unwrap();
        let opened_wall = chrono::Utc::now();
        let report = |opened: Vec<PathBuf>, closed: Vec<embedded_engine::NativePartRecord>| {
            embedded_engine::NativeReportHandle::new(embedded_engine::NativeReport {
                started: true,
                opened_parts: opened
                    .into_iter()
                    .map(|path| embedded_engine::NativeOpenPart {
                        path,
                        session_id: Some("native-session".into()),
                        opened_at: Some(opened_wall),
                    })
                    .collect(),
                closed_parts: closed,
                ..Default::default()
            })
        };
        // 1. PartOpened for an empty part (its emptiness is only known at
        // PartClosed): row + binding + temp XML are created, it is the target.
        let proc_a = danmaku_proc(
            &attempt_id, "dm-emb-empty2", 6701, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, started,
            Some(report(vec![part_empty.clone()], Vec::new())),
        );
        b.reconcile_recording_parts(&proc_a.part_context(), false, true);
        let snap = b.snapshot();
        assert_eq!(snap.recording.danmaku_bindings.len(), 1, "empty part is provisionally bound while open");
        assert_eq!(snap.recording.danmaku_bindings[0].state, recording::DanmakuBindingState::Open);
        assert!(!part_empty.with_extension("xml").exists());
        let recv_tick = bililiveloom_danmaku::host_tick_ms();
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-emb-empty2",
            danmaku_chat_event(recv_tick, "row-for-empty-part"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        // 2. PartClosed with hasMedia=false: no media row, no binding, no XML;
        // the row assigned to it is discarded with the empty-segment counter.
        let proc_b = danmaku_proc(
            &attempt_id, "dm-emb-empty2", 6701, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, started,
            Some(report(
                vec![part_empty.clone()],
                vec![embedded_engine::NativePartRecord { path: part_empty.clone(), has_media: Some(false) }],
            )),
        );
        b.finalize_recording_parts(&proc_b, true);
        let snap = b.snapshot();
        assert!(!part_empty.exists(), "metadata-only part removed");
        assert!(!part_empty.with_extension("xml").exists(), "no XML for the empty part");
        assert!(snap.recording.danmaku_bindings.is_empty(), "binding retracted for the empty part");
        assert!(
            snap.recording.media_files.iter().all(|media| {
                media.owner != recording::MediaFileOwner::attempt(attempt_id.clone())
            }),
            "no video/XML media row survives for an empty part"
        );
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.dropped_empty_segment_rows, 1, "row routed to the empty target is discarded: {stats:?}");
        assert_eq!(stats.written_total, 0);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        // 3. A new row arrives while no target is open → buffered. The empty
        // PartClosed record is replayed (recorded_parts is cumulative) and must
        // not open a target that drains this shared buffer.
        let next_tick = bililiveloom_danmaku::host_tick_ms();
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-emb-empty2",
            danmaku_chat_event(next_tick, "row-for-next-part"),
        ));
        std::fs::write(&part_valid, vec![5u8; 20]).unwrap();
        let proc_c = danmaku_proc(
            &attempt_id, "dm-emb-empty2", 6701, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, started,
            Some(report(
                vec![part_empty.clone(), part_valid.clone()],
                vec![
                    embedded_engine::NativePartRecord { path: part_empty.clone(), has_media: Some(false) },
                    embedded_engine::NativePartRecord { path: part_empty.clone(), has_media: Some(false) },
                    embedded_engine::NativePartRecord { path: part_valid.clone(), has_media: Some(true) },
                ],
            )),
        );
        // Replay once while the valid part is not yet reported (only empty
        // replay + buffered row): the buffer must survive.
        let proc_replay = danmaku_proc(
            &attempt_id, "dm-emb-empty2", 6701, &records, &output, "",
            RecorderEngine::BililiveFlv, RecorderSegmentMode::Off, started,
            Some(report(
                vec![part_empty.clone()],
                vec![embedded_engine::NativePartRecord { path: part_empty.clone(), has_media: Some(false) }],
            )),
        );
        b.reconcile_recording_parts(&proc_replay.part_context(), false, true);
        let snap = b.snapshot();
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.buffered_rows, 1, "replayed empty record must not drain the shared buffer (H3): {stats:?}");
        assert_eq!(stats.dropped_empty_segment_rows, 1, "replayed empty record is not counted again (H3): {stats:?}");
        // Now the valid part is reported closed: it becomes the next target and
        // receives the preserved buffered row.
        let summary = b.finalize_recording_parts(&proc_c, true);
        assert_eq!(summary.valid_count, 1);
        let snap = b.snapshot();
        let bindings: Vec<_> = snap.recording.danmaku_bindings.iter().collect();
        assert_eq!(bindings.len(), 1, "only the valid part has a binding");
        assert_eq!(bindings[0].state, recording::DanmakuBindingState::Sealed);
        let text = std::fs::read_to_string(part_valid.with_extension("xml")).unwrap();
        assert!(text.contains("row-for-next-part"), "buffered row went to the next valid part: {text}");
        assert!(!text.contains("row-for-empty-part"), "row of the empty part was discarded, not re-homed: {text}");
        let stats = &snap.recording.danmaku_sessions.first().unwrap().stats;
        assert_eq!(stats.dropped_empty_segment_rows, 1);
        assert_eq!(stats.written_total, 1);
        b.recording_finish_ffmpeg_attempt(&proc_c, false, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h4_off_single_file_attempt_binds_at_start_and_early_stop_seals_xml() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 6710, "dm-off-early", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .expect("H4: the Off attempt must be bound at attempt start");
        assert_eq!(binding.state, recording::DanmakuBindingState::Open);
        let anchor_tick = binding.anchor_tick_ms;
        let temp = PathBuf::from(binding.temp_path.clone().unwrap());
        assert!(temp.is_file(), "temp XML already exists at attempt start");
        assert!(!video.with_extension("xml").exists());
        let recv_tick = bililiveloom_danmaku::host_tick_ms();
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-off-early",
            danmaku_chat_event(recv_tick, "early-row"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let proc = danmaku_proc(
            &attempt_id, "dm-off-early", 6710, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        // User stop / room offline before any supervisor tick observed
        // `started_now`: the attempt must still complete with its XML.
        b.recording_finish_ffmpeg_attempt(&proc, true, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        let text = std::fs::read_to_string(video.with_extension("xml")).unwrap();
        assert!(text.contains("early-row") && text.trim_end().ends_with("</i>"), "{text}");
        assert!(text.contains(&format!("recording_start_time_ms=\"{}\"", binding.anchor_unix_ms)));
        assert_eq!(
            first_danmaku_row_offset(&text),
            expected_offset_ms(recv_tick.saturating_sub(anchor_tick)),
            "H1: Off row offset is recv_tick - attempt-start anchor tick: {text}"
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h4_short_off_attempt_without_bytes_fails_binding_and_publishes_no_xml() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("off-short");
        let room_dir = records.join("6711");
        std::fs::create_dir_all(&room_dir).unwrap();
        let video = room_dir.join("never.flv");
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                6711, "dm-off-short", &video, Some(&video), &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .expect("H4: Off attempt is bound at start even before the file exists");
        assert_eq!(binding.state, recording::DanmakuBindingState::Open);
        let proc = danmaku_proc(
            &attempt_id, "dm-off-short", 6711, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, started, None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Failed,
            "no valid media means the attempt fails"
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Failed);
        assert!(
            binding.error.as_deref().unwrap_or_default().contains("无媒体"),
            "visible failure reason: {:?}",
            binding.error
        );
        let xml_media = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.id == binding.xml_media_id)
            .unwrap();
        assert_eq!(xml_media.state, recording::MediaFileState::Failed);
        assert!(!video.with_extension("xml").exists(), "no XML for a video that never existed");
        assert!(
            binding.temp_path.as_deref().is_none_or(|path| !Path::new(path).exists()),
            "temp removed for the rejected video"
        );
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "terminal XML failure is signalled");
        assert_eq!(recorded[0].state, recording::DanmakuBindingState::Failed);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn off_single_file_anchor_uses_file_creation_when_created_after_attempt_start() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("off-deferred-anchor");
        let room_dir = records.join("6712");
        std::fs::create_dir_all(&room_dir).unwrap();
        let video = room_dir.join("late.flv");
        let started = now();
        let (attempt_id, media_id) = b
            .recording_begin_ffmpeg_attempt(
                6712, "dm-off-late", &video, Some(&video), &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let initial = b.snapshot();
        let binding0 = initial
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .expect("H4: the durable binding row still exists from attempt start")
            .clone();
        assert_eq!(binding0.state, recording::DanmakuBindingState::Open);
        let temp = PathBuf::from(binding0.temp_path.clone().unwrap());
        assert!(!video.exists(), "fixture: the output file does not exist at attempt start");
        assert!(
            !temp.exists(),
            "the actor open (and its temp XML) is deferred until the file exists"
        );
        // The recorder creates the file noticeably after the attempt started.
        std::thread::sleep(std::time::Duration::from_millis(80));
        std::fs::write(&video, vec![9u8; 64]).unwrap();
        let created_ms = std::fs::metadata(&video)
            .unwrap()
            .created()
            .map(|time| chrono::DateTime::<chrono::Utc>::from(time).timestamp_millis())
            .expect("fixture filesystem provides a creation time");
        assert!(created_ms > started.timestamp_millis(), "fixture: file created after attempt start");

        // First non-empty bytes: the tick path re-anchors and opens the actor.
        b.recording_mark_ffmpeg_writing(&media_id);
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .unwrap()
            .clone();
        assert_eq!(
            binding.anchor_quality,
            recording::DanmakuAnchorQuality::FileCreation,
            "the anchor comes from file creation"
        );
        assert_eq!(
            binding.anchor_unix_ms, created_ms,
            "recording_start_time_ms must be the file creation time, not the attempt start"
        );
        assert!(binding.anchor_unix_ms > started.timestamp_millis());
        assert!(temp.is_file(), "temp XML exists once the file is observed");

        let recv_tick = bililiveloom_danmaku::host_tick_ms();
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-off-late",
            danmaku_chat_event(recv_tick, "late-row"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let proc = danmaku_proc(
            &attempt_id, "dm-off-late", 6712, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, started, None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let text = std::fs::read_to_string(video.with_extension("xml")).unwrap();
        assert!(
            text.contains(&format!("recording_start_time_ms=\"{created_ms}\"")),
            "XML root must carry the file-creation anchor: {text}"
        );
        assert_eq!(
            first_danmaku_row_offset(&text),
            expected_offset_ms(recv_tick.saturating_sub(binding.anchor_tick_ms)),
            "row offset must be relative to the re-anchored (file creation) tick: {text}"
        );
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_stays_retryable_when_terminal_xml_record_saves_keep_failing() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 6713, "dm-finish-retry", RecorderEngine::Ffmpeg);
        let anchor = b.snapshot().recording.danmaku_bindings[0].anchor_tick_ms;
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-finish-retry",
            danmaku_chat_event(anchor + 300, "retry-finish-row"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });
        close_video_row(&b, &media_id, 64);
        // Every drained terminal-record store write fails through the close and
        // finish paths (simulating a transiently failing/rejecting store).
        crate::danmaku_binding::fail_next_record_applies(&b.inner, 32);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &media_id, true);
        let proc = danmaku_proc(
            &attempt_id, "dm-finish-retry", 6713, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        assert!(
            !b.recording_finish_ffmpeg_attempt(&proc, false, true),
            "a finish with unsaved terminal records must not report completion"
        );
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap();
        assert_ne!(
            attempt.state,
            recording::AttemptState::Completed,
            "the attempt must not wedge as Completed while XML records are unsaved"
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .unwrap();
        assert!(!binding.state.is_terminal(), "the terminal record is still pending");
        assert!(events.lock().unwrap().is_empty(), "no event before the terminal state is saved");
        assert!(!lock(&b.inner.pending_terminal_records).is_empty(), "records are retained after stop_session");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        // The runtime was already removed by stop_session, yet the pending
        // record and the queued finish survive and recover on the next retry.
        assert!(crate::danmaku_binding::active_session_ids(&b.inner).is_empty());
        crate::danmaku_binding::fail_next_record_applies(&b.inner, 0);
        b.retry_pending_finishes();
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert_eq!(binding.rows, 1);
        assert!(video.with_extension("xml").is_file());
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "the terminal event is published once after recovery");
        assert_eq!(recorded[0].state, recording::DanmakuBindingState::Sealed);
        assert!(lock(&b.inner.pending_terminal_records).is_empty());
        assert!(lock(&b.inner.pending_finishes).is_empty());
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retried_finish_backfills_a_terminal_binding_after_the_runtime_is_gone() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        // A store write failure while the binding would be persisted (as in
        // Phase 2 of a finish) leaves the accepted video row without a binding.
        crate::danmaku_binding::fail_next_binding_persists(&b.inner, 1);
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 6715, "dm-finish-backfill", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        assert!(
            !snap
                .recording
                .danmaku_bindings
                .iter()
                .any(|binding| binding.video_media_id == media_id),
            "the attempt-start binding persistence was dropped"
        );
        // The closed non-empty video row (the accepted state a finish sees).
        close_video_row(&b, &media_id, 64);
        // The runtime goes away (what stop_session does in Phase 3) before the
        // finish retry runs; no runtime can create/seal a binding any more.
        crate::danmaku_binding::stop_session(
            &b.inner,
            "dm-finish-backfill",
            recording::DanmakuSessionStopReason::SessionEnded,
        );
        assert!(
            crate::danmaku_binding::active_session_ids(&b.inner).is_empty(),
            "the runtime is gone before the finish retry"
        );
        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> =
            Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });
        let _ = &records;
        b.queue_pending_finish(PendingFinish {
            room_id: 6715,
            attempt_id: attempt_id.clone(),
            session_id: "dm-finish-backfill".to_string(),
            user_stopped: false,
            end_session: true,
        });
        assert!(!video.with_extension("xml").exists(), "no XML was created");

        // The next tick retries the queued finish with a healthy store and no
        // runtime. It must backfill a durable terminal Failed binding +
        // same-base Failed XML media row (never a fabricated file, never a
        // false Sealed) so the attempt and session can complete.
        b.ffmpeg_tick().unwrap();
        let snap = b.snapshot();
        assert!(
            lock(&b.inner.pending_finishes).is_empty(),
            "the retried finish completed"
        );
        assert_eq!(
            snap
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.id == attempt_id)
                .unwrap()
                .state,
            recording::AttemptState::Completed
        );
        assert_eq!(
            snap
                .recording
                .sessions
                .iter()
                .find(|session| session.id == "dm-finish-backfill")
                .unwrap()
                .state,
            recording::LiveSessionState::Ended
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .expect("a terminal binding was backfilled");
        assert_eq!(
            binding.state,
            recording::DanmakuBindingState::Failed,
            "the missing binding must be recorded as Failed, never sealed"
        );
        assert!(
            binding.error.as_deref().unwrap_or_default().contains("未生成 XML"),
            "{:?}",
            binding.error
        );
        let xml = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.id == binding.xml_media_id)
            .expect("the backfilled XML media row");
        assert_eq!(xml.kind, recording::MediaFileKind::Danmaku);
        assert_eq!(xml.state, recording::MediaFileState::Failed);
        assert_eq!(std::path::Path::new(&xml.path), video.with_extension("xml").as_path());
        assert!(
            !video.with_extension("xml").exists(),
            "repair records missing XML evidence; it never fabricates an XML file"
        );
        let attempt = snap
            .recording
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .unwrap();
        assert!(attempt.media_files.contains(&xml.id));
        assert!(
            snap
                .recording
                .sessions
                .iter()
                .find(|session| session.id == "dm-finish-backfill")
                .unwrap()
                .media_files
                .contains(&xml.id)
        );
        let danmaku = snap
            .recording
            .danmaku_sessions
            .iter()
            .find(|row| row.id == binding.danmaku_session_id)
            .expect("the DanmakuSession row");
        assert!(danmaku.bindings.contains(&binding.id));
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        assert!(lock(&b.inner.pending_finishes).is_empty());
        assert!(
            events.lock().unwrap().is_empty(),
            "a backfilled Failed binding must not emit a sealed XML event"
        );
        // Idempotent: another retry/reconcile adds no duplicate rows.
        let bindings_before = snap.recording.danmaku_bindings.len();
        let media_before = snap.recording.media_files.len();
        b.retry_pending_finishes();
        let after = b.snapshot();
        assert_eq!(after.recording.danmaku_bindings.len(), bindings_before);
        assert_eq!(after.recording.media_files.len(), media_before);
        assert!(after.recording.validate().is_empty(), "{:?}", after.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn danmaku_actor_spawn_failure_turns_the_session_into_a_completable_non_danmaku_one() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        // Force the same path as a failed actor-thread spawn in `start_session`.
        b.inner.fail_danmaku_actor_spawn.store(true, Ordering::SeqCst);
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 6714, "dm-spawn-fail", RecorderEngine::Ffmpeg);
        let snap = b.snapshot();
        let session = snap.recording.sessions.iter().find(|s| s.id == "dm-spawn-fail").unwrap();
        assert_eq!(session.danmaku_session, None, "M4: the session is converted to non-danmaku");
        assert!(snap.recording.danmaku_sessions.is_empty());
        assert!(snap.recording.danmaku_bindings.is_empty());
        assert!(crate::danmaku_binding::active_session_ids(&b.inner).is_empty());
        let proc = danmaku_proc(
            &attempt_id, "dm-spawn-fail", 6714, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        assert!(b.recording_finish_ffmpeg_attempt(&proc, false, true));
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed,
            "M4: the attempt must still be completable"
        );
        assert_eq!(
            snap.recording.sessions.iter().find(|s| s.id == "dm-spawn-fail").unwrap().state,
            recording::LiveSessionState::Ended
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        assert!(
            !video.with_extension("xml").exists(),
            "no danmaku runtime means no XML (the session behaves as danmaku-off)"
        );
        b.inner.fail_danmaku_actor_spawn.store(false, Ordering::SeqCst);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn m2_drained_terminal_record_survives_a_failed_store_write_and_is_retried() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("m2-records");
        let room_dir = records.join("6720");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("retry.flv");
        let started = now();
        let (attempt_id, _) = b
            .recording_begin_ffmpeg_attempt(
                6720, "dm-retry", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let (video_id, video_path) = attach_manual_video_row(
            &b, "dm-retry", &attempt_id, 6720, &records, "retry.flv", &[6u8; 64], started,
        );
        crate::danmaku_binding::open_binding_for_video(
            &b.inner,
            &video_id,
            Some(chrono::Utc::now().timestamp_millis()),
            recording::DanmakuAnchorQuality::Observed,
        );
        let anchor = b
            .snapshot()
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video_id)
            .unwrap()
            .anchor_tick_ms;
        assert!(crate::danmaku_binding::push_transport_event(
            &b.inner,
            "dm-retry",
            danmaku_chat_event(anchor + 400, "retry-row"),
        ));
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let events: Arc<Mutex<Vec<crate::events::DanmakuFileClosed>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let sub = b.subscribe_events(move |event| {
            if let LoomEvent::Danmaku(closed) = event {
                sink.lock().unwrap().push(closed.clone());
            }
        });
        // Force every store save to fail validation (duplicate rooms) while the
        // actor seals the XML.
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            store.rooms.push(recording::Room::new(9999, true, now()));
            store.rooms.push(recording::Room::new(9999, true, now()));
        }
        close_video_row_ignoring_save(&b, &video_id, 64);
        crate::danmaku_binding::close_binding_for_video(&b.inner, &video_id, true);
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video_id)
            .unwrap();
        assert!(!binding.state.is_terminal(), "the store write failed, so the terminal state is not persisted yet: {:?}", binding.state);
        assert_ne!(
            binding.state,
            recording::DanmakuBindingState::Failed,
            "M2: a known sealed XML must not be overwritten as Failed while its record waits for a retry"
        );
        assert!(binding.error.is_none());
        assert!(events.lock().unwrap().is_empty(), "no event before the terminal state is persisted");
        assert!(
            lock(&b.inner.state_error)
                .as_deref()
                .unwrap_or_default()
                .contains("保存弹幕绑定终结状态失败"),
            "the save failure is visible"
        );
        assert!(video_path.with_extension("xml").is_file(), "the actor already sealed the XML");
        // Repair the store; the dispatcher retries the retained record and
        // publishes the event exactly once.
        {
            let mut guard = lock(&b.inner.recording_store);
            guard.as_mut().unwrap().rooms.retain(|room| room.room_id != 9999);
        }
        crate::danmaku_binding::tick_active_sessions(&b.inner);
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video_id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert!(binding.error.is_none());
        assert_eq!(binding.rows, 1);
        let recorded = events.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1, "terminal event published exactly once after the retry");
        assert_eq!(recorded[0].state, recording::DanmakuBindingState::Sealed);
        assert!(!lock(&b.inner.state_error).as_deref().unwrap_or_default().contains("没有收到终结记录"));
        let proc = danmaku_proc(
            &attempt_id, "dm-retry", 6720, &records, &output, "",
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, started, None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Close a video row even while the store validation is intentionally
    /// broken (the in-memory store is updated directly so the M2 test can make
    /// the subsequent terminal-record save fail).
    fn close_video_row_ignoring_save(b: &Backend, media_id: &str, size: u64) {
        let mut guard = lock(&b.inner.recording_store);
        let store = guard.as_mut().unwrap();
        let media = store.media_files.iter_mut().find(|m| m.id == media_id).unwrap();
        if matches!(media.state, recording::MediaFileState::Opening | recording::MediaFileState::Writing) {
            media.begin_finalizing().unwrap();
        }
        if media.state == recording::MediaFileState::Finalizing {
            media.close(now(), size.max(1), None).unwrap();
        }
    }

    #[test]
    fn m1_stop_session_always_removes_the_runtime_even_on_missing_row_or_save_error() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("m1-records");
        let room_dir = records.join("6730");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("s.flv");
        let started = now();
        // Case A: the DanmakuSession row is missing when the LiveSession ends.
        let (_attempt_a, _) = b
            .recording_begin_ffmpeg_attempt(
                6730, "dm-m1a", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            let mut next = store.clone();
            next.danmaku_sessions.clear();
            for session in &mut next.sessions {
                session.danmaku_session = None;
            }
            next.save(&b.inner.data_dir).unwrap();
            *store = next;
        }
        crate::danmaku_binding::stop_session(
            &b.inner,
            "dm-m1a",
            recording::DanmakuSessionStopReason::SessionEnded,
        );
        assert!(lock(&b.inner.danmaku_runtimes).is_empty(), "M1: map entry removed when the row is missing");
        assert!(crate::danmaku_binding::active_session_ids(&b.inner).is_empty());

        // Case B: the final save in stop_session fails (invalid store state).
        let output_b = room_dir.join("s2.flv");
        let (_attempt_b, _) = b
            .recording_begin_ffmpeg_attempt(
                6731, "dm-m1b", &output_b, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        {
            let mut guard = lock(&b.inner.recording_store);
            let store = guard.as_mut().unwrap();
            store.rooms.push(recording::Room::new(9998, true, now()));
            store.rooms.push(recording::Room::new(9998, true, now()));
        }
        crate::danmaku_binding::stop_session(
            &b.inner,
            "dm-m1b",
            recording::DanmakuSessionStopReason::SessionEnded,
        );
        assert!(
            lock(&b.inner.danmaku_runtimes).is_empty(),
            "M1: map entry removed even when the stopping save fails"
        );
        assert!(crate::danmaku_binding::active_session_ids(&b.inner).is_empty());
        {
            let mut guard = lock(&b.inner.recording_store);
            guard.as_mut().unwrap().rooms.retain(|room| room.room_id != 9998);
        }
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l4_danmaku_event_publish_failures_are_surfaced() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 6740, "dm-pubfail", RecorderEngine::Ffmpeg);
        let sub = b.subscribe_events(|event| {
            if matches!(event, LoomEvent::Danmaku(_)) {
                panic!("subscriber exploded");
            }
        });
        let proc = danmaku_proc(
            &attempt_id, "dm-pubfail", 6740, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, true, true);
        let snap = b.snapshot();
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed, "a panicking subscriber cannot change the seal");
        let error = lock(&b.inner.state_error).clone().unwrap_or_default();
        assert!(
            error.contains("弹幕文件关闭事件有 1 个订阅者处理失败"),
            "L4: publish failure must be surfaced: {error}"
        );
        assert!(error.contains("subscriber exploded"), "{error}");
        b.unsubscribe_events(sub);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn l1_barrier_terminates_while_a_transport_producer_keeps_pushing_rows() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let (attempt_id, media_id, video, records) =
            begin_danmaku_attempt(&b, &dir, 6741, "dm-barrier-live", RecorderEngine::Ffmpeg);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_writer = stop.clone();
        let inner = b.inner.clone();
        let producer = std::thread::spawn(move || {
            let mut tick = bililiveloom_danmaku::host_tick_ms();
            while !stop_writer.load(Ordering::SeqCst) {
                tick = tick.saturating_add(1);
                let _ = crate::danmaku_binding::push_transport_event(
                    &inner,
                    "dm-barrier-live",
                    danmaku_chat_event(tick.max(bililiveloom_danmaku::host_tick_ms()), "continuous"),
                );
            }
        });
        std::thread::sleep(Duration::from_millis(60));
        let started = Instant::now();
        for _ in 0..5 {
            crate::danmaku_binding::tick_active_sessions(&b.inner);
        }
        let elapsed = started.elapsed();
        stop.store(true, Ordering::SeqCst);
        producer.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(5),
            "L1: barriers must terminate under a continuous producer, took {elapsed:?}"
        );
        let proc = danmaku_proc(
            &attempt_id, "dm-barrier-live", 6741, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, true, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h4_completion_barrier_backfills_a_binding_for_a_closed_video_without_one() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let records = dir.join("h4-backfill");
        let room_dir = records.join("6750");
        std::fs::create_dir_all(&room_dir).unwrap();
        let output = room_dir.join("backfill.flv");
        let started = now();
        // Start without an eager media row (segmented-shaped); then add a
        // Closed non-empty video row with NO binding, as if the binding had
        // never been opened for it (the H4 pre-fix state).
        let (attempt_id, _) = b
            .recording_begin_ffmpeg_attempt(
                6750, "dm-backfill", &output, None, &records, "主播", "标题",
                recording::AttemptTrigger::Manual, started, RecorderEngine::Ffmpeg,
                RecorderEngine::Ffmpeg, None,
            )
            .unwrap();
        let (media_id, video) = attach_manual_video_row(
            &b, "dm-backfill", &attempt_id, 6750, &records, "backfill.flv", &[8u8; 48], started,
        );
        close_video_row(&b, &media_id, 48);
        assert!(b.snapshot().recording.danmaku_bindings.is_empty(), "no binding exists before finish");
        // Finish without any tick: the backfilled binding is created, opened
        // and sealed before the attempt may complete.
        let proc = danmaku_proc(
            &attempt_id, "dm-backfill", 6750, &records, &video, &media_id,
            RecorderEngine::Ffmpeg, RecorderSegmentMode::Off, now(), None,
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        assert_eq!(
            snap.recording.attempts.iter().find(|a| a.id == attempt_id).unwrap().state,
            recording::AttemptState::Completed
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == media_id)
            .expect("H4: Phase 2 must backfill the binding for the Closed non-empty video");
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        let text = std::fs::read_to_string(video.with_extension("xml")).unwrap();
        assert!(text.trim_end().ends_with("</i>"), "{text}");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Size segmentation: supervisor integration over the real splitter ----

    #[test]
    fn size_split_pump_registers_parts_events_and_same_base_xml() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let (proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6700,
            "size-split-pump",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(std::io::Cursor::new(split_test_flv(3, 4, 500))),
            4000,
            PathBuf::from("ffmpeg-not-used"),
        );
        assert!(wait_split_handle(&proc), "splitter finishes");
        let snapshot = proc.split.as_ref().unwrap().snapshot();
        assert!(snapshot.fatal_error.is_none(), "{:?}", snapshot.fatal_error);
        let part_count = snapshot.parts.iter().filter(|p| p.outcome.is_closed()).count();
        assert!(part_count >= 2, "small threshold must rotate: {snapshot:?}");
        let room_dir = dir.join("records").join("6700");
        let snap = b.snapshot();
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let mut rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .collect();
        rows.sort_by_key(|media| media.segment_index);
        assert_eq!(rows.len(), part_count);
        for (index, row) in rows.iter().enumerate() {
            let path = room_dir.join(format!("show_part{index:03}.flv"));
            assert_eq!(row.segment_index, Some(index as u32));
            assert_eq!(row.state, recording::MediaFileState::Closed);
            assert_eq!(row.path, path.to_string_lossy());
            assert_eq!(row.relative_path, format!("6700/show_part{index:03}.flv"));
            assert_eq!(row.size_bytes, std::fs::metadata(&path).unwrap().len());
        }
        assert!(!room_dir.join("show.flv").exists(), "Size never creates the single-file base");
        // Same-base XML per accepted part: bound at open, sealed at close.
        let bindings: Vec<_> = snap
            .recording
            .danmaku_bindings
            .iter()
            .filter(|binding| binding.session_id == "size-split-pump")
            .collect();
        assert_eq!(bindings.len(), part_count, "{bindings:?}");
        assert!(
            bindings
                .iter()
                .all(|binding| binding.state == recording::DanmakuBindingState::Sealed),
            "{bindings:?}"
        );
        for index in 0..part_count {
            let xml = room_dir.join(format!("show_part{index:03}.xml"));
            assert!(xml.is_file(), "XML for part {index}");
            let text = std::fs::read_to_string(&xml).unwrap();
            assert!(text.trim_end().ends_with("</i>"), "{text}");
        }
        // Exactly one FileOpening and one FileClosed per part with its final size.
        let events = emitted.lock().unwrap().clone();
        for index in 0..part_count {
            let relative = format!("6700/show_part{index:03}.flv");
            let opened: Vec<_> = events
                .iter()
                .filter(|record| {
                    record.event.relative_path.as_deref() == Some(relative.as_str())
                        && record.event.event_type == "FileOpening"
                })
                .collect();
            let closed: Vec<_> = events
                .iter()
                .filter(|record| {
                    record.event.relative_path.as_deref() == Some(relative.as_str())
                        && record.event.event_type == "FileClosed"
                })
                .collect();
            assert_eq!(opened.len(), 1, "one opening event for {relative}");
            assert_eq!(closed.len(), 1, "one closing event for {relative}");
            assert_eq!(
                closed[0].event.file_size,
                Some(std::fs::metadata(room_dir.join(format!("show_part{index:03}.flv"))).unwrap().len())
            );
        }
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Running);
        // A tick reconcile racing the pump must not duplicate rows or events.
        b.reconcile_recording_parts(&proc.part_context(), false, true);
        let closed_count = |events: &Arc<Mutex<Vec<crate::events::RecordingEvent>>>| {
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "FileClosed")
                .count()
        };
        assert_eq!(closed_count(&emitted), part_count, "tick must not double-emit closes");
        let summary = b.finalize_recording_parts(&proc, true);
        assert_eq!(summary.valid_count, part_count);
        assert_eq!(closed_count(&emitted), part_count, "finalize must be idempotent");
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        assert_eq!(attempt.media_files.len(), part_count * 2, "video + XML rows linked");
        let session = snap.recording.sessions.iter().find(|session| session.id == "size-split-pump").unwrap();
        assert!(session.state.is_terminal());
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Per-room auto-record switch, canonical room ids and config snapshots ----

    fn install_poll_seam(b: &Backend, rooms: Vec<LiveRoomInfo>) {
        *lock(&b.inner.test_room_info) =
            Some(rooms.into_iter().map(|info| (info.room_id, info)).collect());
    }

    fn live_poll_info(room_id: u32, live_started_at: Option<chrono::DateTime<chrono::Utc>>) -> LiveRoomInfo {
        LiveRoomInfo {
            room_id,
            live_status: 1,
            uname: format!("主播{room_id}"),
            title: format!("标题{room_id}"),
            live_started_at,
            ..Default::default()
        }
    }

    #[test]
    fn tick_polls_every_room_notifies_and_only_auto_record_rooms_auto_start() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.notify_live_start = true;
        settings.notify_webhook_url.clear();
        settings.notification_channels.clear();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7701, Some(RecorderEngine::Ffmpeg), false);
        add_live_room(&b, 7702, Some(RecorderEngine::Ffmpeg), true);
        add_live_room(&b, 7703, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        // The boolean switch is the only per-room mode: off still polls/notifies.
        b.set_room_auto_record(7702, false).unwrap();
        {
            let mut cache = lock(&b.inner.room_cache);
            for id in [7701u32, 7702, 7703] {
                cache.insert(
                    id,
                    LiveRoomInfo { room_id: id, live_status: 0, ..Default::default() },
                );
            }
        }
        install_poll_seam(
            &b,
            vec![
                live_poll_info(7701, Some(now())),
                live_poll_info(7702, Some(now())),
                live_poll_info(7703, Some(now())),
            ],
        );
        lock(&b.inner.polled_rooms).clear();
        lock(&b.inner.recorder).cached.running = true;
        b.ffmpeg_tick().unwrap();

        let polled = lock(&b.inner.polled_rooms).clone();
        for id in [7701u32, 7702, 7703] {
            assert!(polled.contains(&id), "every room is always polled: {polled:?}");
        }
        let snap = b.snapshot();
        assert!(snap.recording.attempts.iter().all(|a| a.room_id != 7701), "auto_record=false never auto-starts");
        assert!(snap.recording.attempts.iter().all(|a| a.room_id != 7702), "turned-off room never auto-starts");
        let active = lock(&b.inner.ffmpeg_active);
        assert!(active.get(&7703).is_some_and(|p| p.trigger == recording::AttemptTrigger::Auto));
        assert!(!active.contains_key(&7701) && !active.contains_key(&7702));
        drop(active);

        let inbox = snap.inbox.items;
        assert!(
            inbox.iter().any(|item| item.body.contains("7701")),
            "polled rooms are notified even with auto_record off: {:?}",
            inbox.iter().map(|item| &item.body).collect::<Vec<_>>()
        );
        assert!(inbox.iter().any(|item| item.body.contains("7702")));
        assert!(
            !b.snapshot().recording.rooms.iter().find(|r| r.room_id == 7702).unwrap().auto_record,
            "the store keeps the off switch"
        );

        // RecorderRoom projection follows the boolean switch and the poll
        // status for every room (there is no Off mode that hides liveness).
        let rooms = b.snapshot().recorder.rooms;
        let manual = rooms.iter().find(|r| r.room_id == 7701).unwrap();
        assert!(!manual.auto_record && manual.is_streaming);
        let off = rooms.iter().find(|r| r.room_id == 7702).unwrap();
        assert!(!off.auto_record && off.is_streaming, "off-switch rooms are still polled");
        let auto = rooms.iter().find(|r| r.room_id == 7703).unwrap();
        assert!(auto.auto_record && auto.is_streaming);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_room_auto_record_is_authoritative_persists_and_keeps_cache_and_cover() {
        let (b, dir) = backend();
        add_live_room(&b, 7707, Some(RecorderEngine::Ffmpeg), false);
        let stored_room = |b: &Backend| {
            b.snapshot()
                .recording
                .rooms
                .into_iter()
                .find(|r| r.room_id == 7707)
                .unwrap()
        };
        let mirror_room = || -> FfmpegManagedRoom {
            let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
            mirror.into_iter().find(|r| r.room_id == 7707).unwrap()
        };
        assert!(!stored_room(&b).auto_record);
        assert!(!mirror_room().auto_record);

        // A successful live poll with a cover persists title, live status and
        // cover, and projects them into the desktop RecorderRoom view.
        let cover = "https://example.invalid/cover-7707.jpg".to_string();
        let mut info = live_poll_info(7707, Some(now()));
        info.cover = cover.clone();
        install_poll_seam(&b, vec![info]);
        lock(&b.inner.recorder).cached.running = true;
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert_eq!(lock(&b.inner.room_cache).get(&7707).unwrap().cover, cover);
        assert_eq!(stored_room(&b).cover, cover, "store persists the cover");
        let view = b.snapshot().recorder.rooms.into_iter().find(|r| r.room_id == 7707).unwrap();
        assert_eq!(view.cover, cover);

        // Toggling on/off keeps room_cache (title, live status, cover) and the
        // RecorderRoom cover instead of dropping the card back to a placeholder.
        lock(&b.inner.room_last_poll).insert(7707, Instant::now());
        let generation = b.monitor_generation(7707);
        b.set_room_auto_record(7707, true).unwrap();
        assert!(b.room_auto_record(7707));
        {
            let cache = lock(&b.inner.room_cache);
            let cached = cache.get(&7707).expect("enabling keeps the poll cache");
            assert_eq!(cached.live_status, 1);
            assert_eq!(cached.title, "标题7707");
            assert_eq!(cached.cover, cover);
        }
        assert!(b.auto_start_pending_poll(7707), "enabling arms the fresh-poll gate");
        assert!(lock(&b.inner.room_last_poll).get(&7707).is_none());
        assert!(stored_room(&b).auto_record && mirror_room().auto_record);
        let view = b.snapshot().recorder.rooms.into_iter().find(|r| r.room_id == 7707).unwrap();
        assert_eq!(view.cover, cover);
        assert!(view.auto_record);

        b.set_room_auto_record(7707, false).unwrap();
        assert!(!b.room_auto_record(7707));
        assert!(
            lock(&b.inner.room_cache).get(&7707).is_some_and(|info| info.live_status == 1 && info.cover == cover),
            "turning auto-record off keeps the display cache"
        );
        assert!(!b.auto_start_pending_poll(7707), "turning off clears the gate");
        assert!(b.monitor_generation(7707) > generation);
        assert!(!stored_room(&b).auto_record && !mirror_room().auto_record);
        assert_eq!(stored_room(&b).cover, cover, "toggling never clears Room.cover");
        assert_eq!(mirror_room().skip_live, None);
        let view = b.snapshot().recorder.rooms.into_iter().find(|r| r.room_id == 7707).unwrap();
        assert_eq!(view.cover, cover);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorder_room_cover_falls_back_to_stored_room_cover() {
        let (b, dir) = backend();
        add_live_room(&b, 7709, Some(RecorderEngine::Ffmpeg), false);
        let cover = "https://example.invalid/cover-7709.jpg".to_string();
        let mut info = live_poll_info(7709, None);
        info.cover = cover.clone();
        install_poll_seam(&b, vec![info]);
        lock(&b.inner.recorder).cached.running = true;
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert_eq!(
            b.snapshot().recording.rooms.iter().find(|r| r.room_id == 7709).unwrap().cover,
            cover
        );

        // Running supervisor view builder: cache without a cover (or no cache
        // entry at all) still projects the stored Room.cover.
        lock(&b.inner.room_cache).remove(&7709);
        b.ffmpeg_update_cached();
        let view = b.snapshot().recorder.rooms.into_iter().find(|r| r.room_id == 7709).unwrap();
        assert_eq!(view.cover, cover);

        // Stopped-room refresh builder does the same.
        lock(&b.inner.recorder).cached.running = false;
        lock(&b.inner.room_cache).remove(&7709);
        b.refresh_stopped_room_view(7709);
        let view = b.snapshot().recorder.rooms.into_iter().find(|r| r.room_id == 7709).unwrap();
        assert_eq!(view.cover, cover);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_record_off_never_stops_an_active_recording() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7712, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7712, recording::AttemptTrigger::Auto).unwrap();
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7712));
        b.set_room_auto_record(7712, false).unwrap();
        assert!(
            lock(&b.inner.ffmpeg_active).contains_key(&7712),
            "turning auto-record off must not stop the active recording"
        );
        assert!(!b.room_auto_record(7712));
        let snap = b.snapshot();
        assert!(!snap.recording.rooms.iter().find(|r| r.room_id == 7712).unwrap().auto_record);
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert!(!mirror.iter().find(|r| r.room_id == 7712).unwrap().auto_record);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_room_recording_keeps_auto_record_and_skips_only_the_current_live() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7604, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        let live_a = now() - chrono::Duration::minutes(30);
        let live_b = now();
        let cover = "https://example.invalid/cover-7604.jpg".to_string();
        let mut live_a_info = live_poll_info(7604, Some(live_a));
        live_a_info.cover = cover.clone();
        live_a_info.title = "本场标题".into();
        lock(&b.inner.room_cache).insert(7604, live_a_info.clone());
        let stored_room = |b: &Backend| {
            b.snapshot()
                .recording
                .rooms
                .into_iter()
                .find(|r| r.room_id == 7604)
                .unwrap()
        };
        let mirror_room = || -> FfmpegManagedRoom {
            let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
            mirror.into_iter().find(|r| r.room_id == 7604).unwrap()
        };
        // The supervisor is running in production while a recording is active;
        // it projects the desktop RecorderRoom views (badges, cover).
        lock(&b.inner.recorder).cached.running = true;

        // A stop cancels an in-flight automatic start, installs the barrier,
        // and persists only a current-live skip marker. Auto-record stays on.
        let gate = StartProbe::new();
        *lock(&b.inner.test_start_gate) = Some(gate.clone());
        let starter = {
            let worker = b.clone();
            thread::spawn(move || {
                worker.ffmpeg_start_recording(7604, recording::AttemptTrigger::Auto)
            })
        };
        gate.wait_entered();
        assert!(b.start_in_flight(7604));
        b.stop_room_recording(7604).unwrap();
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7604));
        *lock(&b.inner.test_start_gate) = None;
        gate.release();
        let err = starter.join().unwrap().unwrap_err();
        assert!(err.contains("取消"), "{err}");
        assert!(!b.start_in_flight(7604));
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        assert!(
            b.snapshot().recording.attempts.iter().all(|a| a.room_id != 7604),
            "a stop-cancelled start must not fabricate an attempt"
        );
        assert!(b.room_auto_record(7604), "stopping never turns auto-record off");
        assert!(stored_room(&b).auto_record && mirror_room().auto_record);
        let skip = stored_room(&b).skip_live.expect("current-live skip persisted in store");
        assert_eq!(skip.live_started_at, Some(live_a));
        assert_eq!(
            mirror_room().skip_live.and_then(|skip| skip.live_started_at),
            Some(live_a),
            "current-live skip persisted in mirror"
        );
        let view = b.snapshot().recorder.rooms.into_iter().find(|r| r.room_id == 7604).unwrap();
        assert!(view.auto_record, "the 自动录制 badge stays after stopping");
        assert!(!view.is_recording);
        assert_eq!(view.cover, cover, "the card keeps its cover");
        assert_eq!(view.title, "本场标题");

        // A successful poll of the same live is skipped: no auto-restart.
        install_poll_seam(&b, vec![live_a_info]);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7604));
        assert!(
            b.snapshot().recording.attempts.iter().all(|a| a.room_id != 7604),
            "stopping the switch must skip the rest of this live"
        );
        assert!(stored_room(&b).skip_live.is_some());
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7604));

        // A poll that shows a different live_started_at clears the skip and
        // the barrier, and auto-record starts the new live again.
        install_poll_seam(&b, vec![live_poll_info(7604, Some(live_b))]);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7604));
        assert!(stored_room(&b).skip_live.is_none());
        assert!(mirror_room().skip_live.is_none());
        assert!(!lock(&b.inner.ffmpeg_manual_stop).contains_key(&7604));
        assert!(b.snapshot().recording.attempts.iter().any(|attempt| {
            attempt.room_id == 7604 && attempt.trigger == recording::AttemptTrigger::Auto
        }));
        assert!(stored_room(&b).auto_record, "new live auto-start keeps auto_record on");

        // Stopping again skips this live too. One non-live poll is not enough
        // to confirm the live ended; two consecutive successful non-live polls
        // clear the skip and the barrier.
        b.stop_room_recording(7604).unwrap();
        assert_eq!(
            stored_room(&b).skip_live.and_then(|skip| skip.live_started_at),
            Some(live_b)
        );
        let offline = LiveRoomInfo { room_id: 7604, live_status: 0, ..Default::default() };
        install_poll_seam(&b, vec![offline.clone()]);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(stored_room(&b).skip_live.is_some(), "one non-live poll is not enough");
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7604));
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(stored_room(&b).skip_live.is_none(), "two non-live polls clear the skip");
        assert!(mirror_room().skip_live.is_none());
        assert!(!lock(&b.inner.ffmpeg_manual_stop).contains_key(&7604));
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7604));
        assert!(stored_room(&b).auto_record, "offline clearing never changes auto_record");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skip_live_marker_persists_across_restart_and_manual_start_clears_it() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7606, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        let live_a = now() - chrono::Duration::minutes(10);
        lock(&b.inner.room_cache).insert(7606, live_poll_info(7606, Some(live_a)));
        b.start_room_recording(7606).unwrap();
        b.stop_room_recording(7606).unwrap();
        assert!(b.room_auto_record(7606));
        assert_eq!(
            b.snapshot()
                .recording
                .rooms
                .iter()
                .find(|r| r.room_id == 7606)
                .unwrap()
                .skip_live
                .as_ref()
                .and_then(|skip| skip.live_started_at),
            Some(live_a)
        );

        b.shutdown();
        drop(b);
        let b = Backend::open(&dir).unwrap();
        let room = b.snapshot().recording.rooms.into_iter().find(|r| r.room_id == 7606).unwrap();
        assert!(room.auto_record, "auto-record survives restart");
        assert_eq!(
            room.skip_live.as_ref().and_then(|skip| skip.live_started_at),
            Some(live_a),
            "current-live skip survives restart"
        );
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert_eq!(
            mirror
                .iter()
                .find(|r| r.room_id == 7606)
                .unwrap()
                .skip_live
                .as_ref()
                .and_then(|skip| skip.live_started_at),
            Some(live_a)
        );

        // The same live is still skipped after the restart.
        install_play_info_seam(&b);
        lock(&b.inner.recorder).cached.running = true;
        install_poll_seam(&b, vec![live_poll_info(7606, Some(live_a))]);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&7606),
            "a persisted skip blocks auto-start after restart"
        );

        // A manual start clears the skip and barrier without changing
        // auto_record.
        b.start_room_recording(7606).unwrap();
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7606));
        assert!(!lock(&b.inner.ffmpeg_manual_stop).contains_key(&7606));
        let room = b.snapshot().recording.rooms.into_iter().find(|r| r.room_id == 7606).unwrap();
        assert!(room.skip_live.is_none());
        assert!(room.auto_record);
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert!(mirror.iter().find(|r| r.room_id == 7606).unwrap().skip_live.is_none());
        lock(&b.inner.recorder).cached.running = false;
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enabling_auto_record_clears_skip_and_barrier_but_needs_a_fresh_poll() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7607, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        let live_a = now() - chrono::Duration::minutes(10);
        let cover = "https://example.invalid/cover-7607.jpg".to_string();
        let mut live_info = live_poll_info(7607, Some(live_a));
        live_info.cover = cover.clone();
        lock(&b.inner.room_cache).insert(7607, live_info.clone());
        b.start_room_recording(7607).unwrap();
        b.stop_room_recording(7607).unwrap();
        assert!(b.room_skip_live(7607).is_some());
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7607));

        b.set_room_auto_record(7607, true).unwrap();
        assert!(b.room_auto_record(7607));
        assert!(b.room_skip_live(7607).is_none(), "enabling clears the persisted skip");
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert!(mirror.iter().find(|r| r.room_id == 7607).unwrap().skip_live.is_none());
        assert!(!lock(&b.inner.ffmpeg_manual_stop).contains_key(&7607));
        assert!(b.auto_start_pending_poll(7607), "enabling requires a fresh poll");
        assert!(
            lock(&b.inner.room_cache).get(&7607).is_some_and(|info| info.live_status == 1 && info.cover == cover),
            "enabling keeps the cache and cover for display"
        );
        b.ffmpeg_start_recording_checked(
            7607,
            recording::AttemptTrigger::Auto,
            Some(b.monitor_generation(7607)),
        )
        .unwrap();
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&7607),
            "the cleared skip does not bypass the fresh-poll gate"
        );

        lock(&b.inner.recorder).cached.running = true;
        install_poll_seam(&b, vec![live_info]);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(!b.auto_start_pending_poll(7607));
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7607));
        assert!(b.room_auto_record(7607), "manual re-enable keeps auto_record on");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discarded_stale_poll_does_not_clear_the_fresh_poll_gate() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7710, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        // Arm the gate as if the user had just turned auto-record on.
        b.set_room_auto_record(7710, true).unwrap();
        assert!(b.auto_start_pending_poll(7710));
        install_poll_seam(&b, vec![live_poll_info(7710, Some(now()))]);
        lock(&b.inner.recorder).cached.running = true;
        // Let the tick capture the room's generation and enter the poll, then
        // hold the poll seam so the observation cannot return yet.
        let poll_guard = lock(&b.inner.test_room_info);
        let b2 = b.clone();
        let tick = thread::spawn(move || b2.ffmpeg_tick());
        for _ in 0..600 {
            if lock(&b.inner.polled_rooms).contains(&7710) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(lock(&b.inner.polled_rooms).contains(&7710), "tick reached the poll");
        // The user switches auto-record while the poll is in flight: the
        // generation bumps and the gate is armed again.
        b.set_room_auto_record(7710, true).unwrap();
        drop(poll_guard);
        tick.join().unwrap().unwrap();
        assert!(
            b.auto_start_pending_poll(7710),
            "the discarded in-flight poll must not clear the newer fresh-poll gate"
        );
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&7710),
            "a stale poll must not auto-start the room"
        );
        // A later successful poll under the current generation clears the gate.
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(!b.auto_start_pending_poll(7710));
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7710));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_record_switch_during_automatic_start_preparation_wins_and_stale_generation_is_rejected() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7711, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        let gate = StartProbe::new();
        *lock(&b.inner.test_start_gate) = Some(gate.clone());
        let b2 = b.clone();
        let handle = thread::spawn(move || {
            b2.ffmpeg_start_recording(7711, recording::AttemptTrigger::Auto)
        });
        gate.wait_entered();
        // The user turns auto-record off while the automatic start is blocked
        // in stream selection; the reservation is cancelled and commit must
        // not insert a runtime even after preparation completes.
        b.set_room_auto_record(7711, false).unwrap();
        gate.release();
        let _ = handle.join().unwrap();
        *lock(&b.inner.test_start_gate) = None;
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7711));
        let snap = b.snapshot();
        assert!(snap.recording.attempts.iter().all(|attempt| attempt.room_id != 7711));
        assert!(snap.recording.sessions.is_empty());
        assert!(!b.room_auto_record(7711));

        // Off→on keeps the cached live info for display but arms the
        // fresh-poll gate and bumps the monitor generation. The stale cache
        // alone cannot auto-start; an automatic start approved before that
        // transition is refused even though auto-record is on again.
        b.set_room_auto_record(7711, true).unwrap();
        assert!(
            lock(&b.inner.room_cache).get(&7711).is_some_and(|info| info.live_status == 1),
            "turning auto-record on keeps the cached live info for display"
        );
        assert!(b.auto_start_pending_poll(7711), "enabling arms the fresh-poll gate");
        let stale_generation = b.monitor_generation(7711) - 1;
        assert!(
            !b.https_retry_auto_gate_allows(7711),
            "the preserved stale cache must not satisfy the fresh-poll gate"
        );
        b.ffmpeg_start_recording_checked(
            7711,
            recording::AttemptTrigger::Auto,
            Some(b.monitor_generation(7711)),
        )
        .unwrap();
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&7711),
            "an automatic start before any fresh poll must not start"
        );
        // A successful poll after the toggle clears the gate.
        install_poll_seam(&b, vec![live_poll_info(7711, Some(now()))]);
        b.refresh_room(7711).unwrap();
        assert!(!b.auto_start_pending_poll(7711));
        assert!(b.https_retry_auto_gate_allows(7711));
        let _ = b
            .ffmpeg_start_recording_checked(
                7711,
                recording::AttemptTrigger::Auto,
                Some(stale_generation),
            )
            .unwrap();
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&7711),
            "a stale monitor generation must not start"
        );
        let current = b.monitor_generation(7711);
        b.ffmpeg_start_recording_checked(
            7711,
            recording::AttemptTrigger::Auto,
            Some(current),
        )
        .unwrap();
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7711));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_record_off_to_on_requires_a_fresh_poll_before_auto_start() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7715, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        // The add left a live observation in the cache.
        assert!(lock(&b.inner.room_cache).get(&7715).is_some_and(|i| i.live_status == 1));
        b.set_room_auto_record(7715, false).unwrap();
        b.set_room_auto_record(7715, true).unwrap();
        assert!(
            lock(&b.inner.room_cache).get(&7715).is_some_and(|info| info.live_status == 1),
            "off→on keeps the pre-switch live observation for display"
        );
        assert!(
            b.auto_start_pending_poll(7715),
            "off→on must require a fresh successful poll before auto-start"
        );
        lock(&b.inner.recorder).cached.running = true;
        // A tick whose poll fails must neither auto-start from the preserved
        // cache nor clear the fresh-poll gate.
        install_poll_seam(&b, Vec::new());
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        let snap = b.snapshot();
        assert!(
            snap.recording.attempts.iter().all(|attempt| attempt.room_id != 7715),
            "no auto-start may use a stale pre-switch observation"
        );
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7715));
        assert!(b.auto_start_pending_poll(7715), "a failed poll keeps the gate armed");

        // A fresh live poll is what auto-starts the room again.
        install_poll_seam(&b, vec![live_poll_info(7715, Some(now()))]);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(lock(&b.inner.ffmpeg_active).contains_key(&7715));
        assert!(b
            .snapshot()
            .recording
            .attempts
            .iter()
            .any(|attempt| attempt.room_id == 7715 && attempt.trigger == recording::AttemptTrigger::Auto));
        lock(&b.inner.recorder).cached.running = false;
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_blocked_while_auto_record_changes_writes_no_stale_skip_marker() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        for room_id in [7720u32, 7721, 7722] {
            add_live_room(&b, room_id, Some(RecorderEngine::Ffmpeg), room_id != 7722);
        }
        install_play_info_seam(&b);
        for room_id in [7720u32, 7721, 7722] {
            b.ffmpeg_start_recording(room_id, recording::AttemptTrigger::Manual).unwrap();
        }
        let stored_room = |b: &Backend, room_id: u32| {
            b.snapshot()
                .recording
                .rooms
                .into_iter()
                .find(|r| r.room_id == room_id)
                .unwrap()
        };
        let mirror_room = |room_id: u32| -> FfmpegManagedRoom {
            let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
            mirror.into_iter().find(|r| r.room_id == room_id).unwrap()
        };

        // 1. Re-enabling auto-record (even when already on) during the blocking
        // stop clears the barrier, arms a fresh poll and bumps the generation.
        // The old stop must not write its stale skip marker afterwards.
        let gate = StartProbe::new();
        *lock(&b.inner.test_stop_gate) = Some(gate.clone());
        let b2 = b.clone();
        let stop = thread::spawn(move || b2.stop_room_recording(7720));
        gate.wait_entered();
        b.set_room_auto_record(7720, true).unwrap();
        gate.release();
        stop.join().unwrap().unwrap();
        *lock(&b.inner.test_stop_gate) = None;
        assert!(b.room_auto_record(7720), "the newer re-enable wins over the stale stop");
        assert!(!lock(&b.inner.ffmpeg_manual_stop).contains_key(&7720));
        assert!(stored_room(&b, 7720).skip_live.is_none(), "no stale store skip marker");
        assert!(mirror_room(7720).skip_live.is_none(), "no stale mirror skip marker");
        assert!(b.auto_start_pending_poll(7720), "the newer re-enable still requires a fresh poll");

        // 2. Turning auto-record off during the blocking stop also changes the
        // generation; the stop must not write a skip marker for the now
        // manual room, and the barrier stays installed.
        let gate = StartProbe::new();
        *lock(&b.inner.test_stop_gate) = Some(gate.clone());
        let b2 = b.clone();
        let stop = thread::spawn(move || b2.stop_room_recording(7721));
        gate.wait_entered();
        b.set_room_auto_record(7721, false).unwrap();
        gate.release();
        stop.join().unwrap().unwrap();
        *lock(&b.inner.test_stop_gate) = None;
        assert!(!b.room_auto_record(7721));
        assert!(stored_room(&b, 7721).skip_live.is_none(), "no stale store skip marker");
        assert!(mirror_room(7721).skip_live.is_none(), "no stale mirror skip marker");
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7721));

        // 3. Control: with auto-record off, an ordinary stop is purely manual:
        // auto_record stays false and no skip marker is created.
        b.stop_room_recording(7722).unwrap();
        assert!(!b.room_auto_record(7722));
        assert!(stored_room(&b, 7722).skip_live.is_none());
        assert!(mirror_room(7722).skip_live.is_none());
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7722));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn runtime_fallback_reservation_is_protected_from_auto_off_but_automatic_is_cancelled() {
        let (b, dir) = backend();
        add_live_room(&b, 7712, Some(RecorderEngine::Ffmpeg), true);
        add_live_room(&b, 7716, Some(RecorderEngine::Ffmpeg), true);
        // A runtime fallback continuing an active chain (non-manual, fallback).
        let fallback = b.begin_start_protected(7712, false, true).unwrap();
        // An ordinary automatic start reservation.
        let automatic = b.begin_start(7716, false).unwrap();
        b.set_room_auto_record(7712, false).unwrap();
        b.set_room_auto_record(7716, false).unwrap();
        assert!(
            !fallback.is_cancelled(),
            "turning auto-record off must not cancel the in-flight runtime fallback of the active chain"
        );
        assert!(
            automatic.is_cancelled(),
            "turning auto-record off still cancels an ordinary automatic start preparation"
        );
        // Stop still cancels the protected fallback.
        assert!(b.cancel_start(7712));
        assert!(fallback.is_cancelled());
        drop(fallback);
        drop(automatic);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn https_retry_gate_obeys_auto_record_live_and_stop_barrier() {
        let (b, dir) = backend();
        add_live_room(&b, 7714, Some(RecorderEngine::Ffmpeg), true);
        lock(&b.inner.room_cache)
            .insert(7714, live_poll_info(7714, Some(now())));
        assert!(b.https_retry_auto_gate_allows(7714));
        // auto_record off never allows a new LiveSession retry.
        b.set_room_auto_record(7714, false).unwrap();
        lock(&b.inner.room_cache)
            .insert(7714, live_poll_info(7714, Some(now())));
        assert!(!b.https_retry_auto_gate_allows(7714));
        // On but not live: no retry from a stale cache.
        b.set_room_auto_record(7714, true).unwrap();
        lock(&b.inner.room_cache)
            .insert(7714, live_poll_info(7714, Some(now())));
        assert!(
            !b.https_retry_auto_gate_allows(7714),
            "enabling auto-record requires a fresh successful poll first"
        );
        // Simulate a successful poll under the current generation.
        lock(&b.inner.auto_start_pending_poll).remove(&7714);
        lock(&b.inner.room_cache).insert(
            7714,
            LiveRoomInfo { room_id: 7714, live_status: 0, ..Default::default() },
        );
        assert!(!b.https_retry_auto_gate_allows(7714));
        // Live again: allowed.
        lock(&b.inner.room_cache)
            .insert(7714, live_poll_info(7714, Some(now())));
        assert!(b.https_retry_auto_gate_allows(7714));
        // A stop barrier blocks it too.
        lock(&b.inner.ffmpeg_manual_stop).insert(7714, ());
        assert!(!b.https_retry_auto_gate_allows(7714));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The HTTPS→HTTP retry creates a new LiveSession, so it must capture a
    /// fresh AttemptConfigSnapshot from the settings effective at retry time.
    /// The failed parent attempt keeps its own frozen snapshot. The Auto/live/
    /// no-skip gate for this path is covered by
    /// `https_retry_gate_obeys_auto_live_skip_and_stop_barrier` above.
    #[cfg(windows)]
    #[test]
    fn https_http_retry_snapshots_fresh_settings_and_keeps_parent_snapshot() {
        let (b, dir) = backend();
        let old_dir = dir.join("https-retry-old");
        let new_dir = dir.join("https-retry-new");
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.recorder_quality = 8000;
        settings.recorder_output_format = RecorderOutputFormat::Mkv;
        settings.recorder_segment_mode = RecorderSegmentMode::Time;
        settings.recorder_segment_minutes = 45;
        settings.recorder_save_cover = true;
        settings.recorder_record_retry_immediately = false;
        settings.records_dir = old_dir.to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7760, Some(RecorderEngine::Ffmpeg), true);
        // Negative gate scenario: same TLS failure, but the room is switched to
        // Manual before its finish is reaped.
        add_live_room(&b, 7761, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7760, recording::AttemptTrigger::Auto).unwrap();
        b.ffmpeg_start_recording(7761, recording::AttemptTrigger::Auto).unwrap();
        let (parent_config, parent_session) = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7760).expect("primary FFmpeg attempt active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.config.records_dir, old_dir.to_string_lossy());
            assert!(proc.config.save_cover);
            assert_eq!(proc.config.output_format, RecorderOutputFormat::Mkv);
            (proc.config.clone(), proc.session_id.clone())
        };
        wait_until_child_exited(&b, 7760);
        wait_until_child_exited(&b, 7761);
        // The fake recorder writes no media and exits non-zero. The HTTPS→HTTP
        // retry is triggered by a zero-byte FFmpeg quick failure whose log tail
        // mentions a TLS/SSL credential failure; write exactly that evidence.
        for room_id in [7760u32, 7761] {
            let log = dir.join("logs").join(format!("ffmpeg-recorder-{room_id}.log"));
            std::fs::write(&log, "Unable to acquire security credentials: tls handshake failed")
                .unwrap();
        }

        // Change content settings after the failed attempt started but before
        // its finish is reaped and the retry is resolved.
        let mut changed = b.snapshot().settings.clone();
        changed.recorder_quality = 9000;
        changed.recorder_output_format = RecorderOutputFormat::Flv;
        changed.recorder_segment_mode = RecorderSegmentMode::Off;
        changed.recorder_segment_minutes = 15;
        changed.recorder_save_cover = false;
        changed.records_dir = new_dir.to_string_lossy().into_owned();
        b.save_settings(changed).unwrap();
        b.set_room_auto_record(7761, false).unwrap();

        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        let attempts: Vec<_> = snap.recording.attempts.iter().filter(|a| a.room_id == 7760).collect();
        assert_eq!(
            attempts.len(),
            2,
            "HTTPS→HTTP retry starts a new attempt: {:?}; error={:?}",
            attempts,
            b.recorder_cached().error
        );
        let parent = attempts
            .iter()
            .find(|a| a.trigger == recording::AttemptTrigger::Auto)
            .expect("parent attempt");
        let retry = attempts
            .iter()
            .find(|a| a.trigger == recording::AttemptTrigger::Fallback)
            .expect("HTTPS→HTTP retry attempt");
        assert_eq!(parent.config, Some(parent_config.clone()), "parent keeps its frozen snapshot");
        let parent_config = parent.config.as_ref().unwrap();
        assert!(parent_config.save_cover);
        assert_eq!(parent_config.output_format, RecorderOutputFormat::Mkv);
        assert_eq!(parent_config.records_dir, old_dir.to_string_lossy());
        let retry_config = retry.config.as_ref().expect("retry captures a fresh snapshot");
        assert!(!retry_config.save_cover, "retry snapshots current settings, not the parent's");
        assert_eq!(retry_config.output_format, RecorderOutputFormat::Flv);
        assert_eq!(retry_config.segment_mode, RecorderSegmentMode::Off);
        assert_eq!(retry_config.segment_minutes, 15);
        assert_eq!(retry_config.quality, 9000);
        assert_eq!(retry_config.records_dir, new_dir.to_string_lossy());
        assert_ne!(
            retry.session_id, parent.session_id,
            "HTTPS→HTTP retry creates a new LiveSession"
        );
        assert_eq!(retry.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(retry.requested_engine, Some(recording::EngineKind::Ffmpeg));
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7760).expect("HTTPS→HTTP retry is active");
            assert_eq!(proc.trigger, recording::AttemptTrigger::Fallback);
            assert!(proc.http_fallback, "retry uses the HTTP host fallback");
            assert_eq!(proc.config, *retry_config);
            assert_eq!(proc.session_id, retry.session_id);
            assert_ne!(proc.session_id, parent_session);
            assert!(proc.records_root.starts_with(&new_dir), "{:?}", proc.records_root);
        }
        let manual_attempts: Vec<_> =
            snap.recording.attempts.iter().filter(|a| a.room_id == 7761).collect();
        assert_eq!(
            manual_attempts.len(),
            1,
            "Manual at retry time must block the HTTPS→HTTP retry: {:?}",
            manual_attempts
        );
        assert!(
            !lock(&b.inner.ffmpeg_active).contains_key(&7761),
            "no runtime may be started for the blocked retry"
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_hydrates_a_store_only_room_into_the_managed_mirror() {
        let (b, dir) = backend();
        add_live_room(&b, 7715, Some(RecorderEngine::Ffmpeg), true);
        // Remove the mirror file: the authoritative store still has the room.
        b.shutdown();
        let _ = std::fs::remove_file(ffmpeg_rooms_path(&dir));
        drop(b);
        let b = Backend::open(&dir).unwrap();
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        let room = mirror.iter().find(|room| room.room_id == 7715);
        assert!(room.is_some(), "store-only room must be hydrated into the mirror");
        let room = room.unwrap();
        assert!(room.auto_record);
        assert!(b.snapshot().recording.rooms.iter().any(|room| room.room_id == 7715));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_split_remux_failure_marks_part_failed_without_xml() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let (proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6701,
            "size-split-remux-fail",
            ffmpeg_recorder::OutputContainer::Mp4,
            Box::new(std::io::Cursor::new(split_test_flv(1, 3, 200))),
            16 * 1024 * 1024,
            PathBuf::from("missing-ffmpeg-for-remux"),
        );
        assert!(wait_split_handle(&proc));
        let snapshot = proc.split.as_ref().unwrap().snapshot();
        assert!(snapshot.fatal_error.is_none(), "{:?}", snapshot.fatal_error);
        assert_eq!(snapshot.parts.len(), 1);
        assert!(
            matches!(
                snapshot.parts[0].outcome,
                crate::split_recording::SplitPartOutcome::Failed { .. }
            ),
            "{snapshot:?}"
        );
        let room_dir = dir.join("records").join("6701");
        let snap = b.snapshot();
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, recording::MediaFileState::Failed);
        assert!(
            rows[0].error.as_deref().is_some_and(|error| error.contains("转封装失败")),
            "{:?}",
            rows[0].error
        );
        let bindings: Vec<_> = snap
            .recording
            .danmaku_bindings
            .iter()
            .filter(|binding| binding.session_id == "size-split-remux-fail")
            .collect();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].state, recording::DanmakuBindingState::Failed);
        assert!(!room_dir.join("show_part000.xml").exists(), "no XML for a failed part");
        assert!(!room_dir.join("show_part000.mp4").exists(), "no final file on remux failure");
        assert!(
            !room_dir.parent().unwrap().join(".loom-split").exists(),
            "intermediates removed after drain"
        );
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert!(
            attempt
                .warnings
                .iter()
                .any(|warning| warning.contains("分段 0 转封装失败")),
            "{:?}",
            attempt.warnings
        );
        let events = emitted.lock().unwrap().clone();
        assert!(events.iter().any(|record| record.event.event_type == "FileOpening"));
        assert!(
            !events.iter().any(|record| record.event.event_type == "FileClosed"),
            "no closing event for a failed part"
        );
        assert_eq!(b.finalize_recording_parts(&proc, true).valid_count, 0);
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Failed);
        assert_eq!(attempt.end_cause, Some(recording::AttemptEndCause::NoMedia));
        let xml_rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Danmaku)
            .collect();
        assert!(xml_rows.iter().all(|media| media.state == recording::MediaFileState::Failed));
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offline_polls_clear_skip_after_confirmation_without_auto_starting() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7708, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7708, recording::AttemptTrigger::Auto).unwrap();
        b.stop_room_recording(7708).unwrap();
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7708));
        assert!(b.room_auto_record(7708), "stop keeps auto-record on");
        assert!(b.room_skip_live(7708).is_some(), "stop skips this live");
        let attempts_after_stop = b
            .snapshot()
            .recording
            .attempts
            .iter()
            .filter(|a| a.room_id == 7708)
            .count();

        // A failed poll must not clear the skip or the barrier.
        lock(&b.inner.recorder).cached.running = true;
        install_poll_seam(&b, Vec::new());
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(b.room_skip_live(7708).is_some(), "a failed poll keeps the skip");
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7708));

        // One successful non-live poll is not yet confirmation.
        install_poll_seam(
            &b,
            vec![LiveRoomInfo { room_id: 7708, live_status: 0, ..Default::default() }],
        );
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert!(b.room_skip_live(7708).is_some(), "one non-live poll is not enough");
        assert!(lock(&b.inner.ffmpeg_manual_stop).contains_key(&7708));

        // A second consecutive successful non-live poll confirms the live
        // ended: skip and barrier clear, but auto_record stays on and the
        // offline room is not auto-started.
        for _ in 0..2 {
            lock(&b.inner.room_last_poll).clear();
            b.ffmpeg_tick().unwrap();
        }
        assert!(b.room_skip_live(7708).is_none(), "confirmed offline clears the skip");
        assert!(!lock(&b.inner.ffmpeg_manual_stop).contains_key(&7708));
        let snap = b.snapshot();
        assert!(b.room_auto_record(7708), "offline clearing never re-enables or disables auto-record");
        assert_eq!(
            snap.recording.attempts.iter().filter(|a| a.room_id == 7708).count(),
            attempts_after_stop,
            "offline polls must not start a new attempt after the stop"
        );
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7708));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_split_zero_media_stream_creates_no_rows_events_or_xml() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let mut flv = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        flv.extend(split_test_tag(9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF]));
        flv.extend(split_test_tag(9, 40, &[0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, 1]));
        flv.extend(split_test_tag(9, 80, &[0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, 2]));
        let (proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6702,
            "size-split-zero",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(std::io::Cursor::new(flv)),
            1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        assert!(wait_split_handle(&proc));
        let snapshot = proc.split.as_ref().unwrap().snapshot();
        assert!(snapshot.fatal_error.is_none(), "{:?}", snapshot.fatal_error);
        assert!(snapshot.parts.is_empty(), "no keyframe ever opened a part");
        let snap = b.snapshot();
        assert!(snap.recording.media_files.is_empty());
        assert!(snap.recording.danmaku_bindings.is_empty());
        assert!(emitted.lock().unwrap().is_empty());
        let room_dir = dir.join("records").join("6702");
        for entry in std::fs::read_dir(&room_dir).unwrap().flatten() {
            assert!(
                !entry.file_name().to_string_lossy().starts_with("show_part"),
                "no media-less part file: {}",
                entry.path().display()
            );
        }
        b.reconcile_recording_parts(&proc.part_context(), false, true);
        assert_eq!(b.finalize_recording_parts(&proc, true).valid_count, 0);
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Failed);
        assert_eq!(attempt.end_cause, Some(recording::AttemptEndCause::NoMedia));
        assert!(snap.recording.attempts.iter().all(|attempt| attempt.warnings.is_empty()));
        assert!(emitted.lock().unwrap().is_empty(), "no rows means no events");
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_split_reap_waits_for_splitter_drain_then_closes_the_final_part() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (mut proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6703,
            "size-split-reap",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(SplitGateReader {
                prefix: std::io::Cursor::new(split_test_flv(1, 3, 100)),
                gate: gate.clone(),
            }),
            1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        proc.runtime = ActiveRuntime::Process(
            Command::new("cmd").args(["/C", "exit", "0"]).spawn().unwrap(),
        );
        lock(&b.inner.ffmpeg_active).insert(6703, proc);
        // The child exits immediately but the splitter is blocked at EOF, so
        // the single part is still open: reap must keep the runtime active.
        wait_until_child_exited(&b, 6703);
        // The pump registers the open part row and its Open binding
        // asynchronously. Wait for both (rather than a fixed delay) so a loaded
        // CI runner cannot observe the row before its binding exists. While the
        // splitter is blocked at EOF reap must keep the runtime active.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            assert_eq!(b.ffmpeg_reap_finished(), 0, "child exit alone must not finish a split runtime");
            assert!(lock(&b.inner.ffmpeg_active).contains_key(&6703));
            let snap = b.snapshot();
            let row_open = snap.recording.media_files.iter().any(|media| {
                media.owner == recording::MediaFileOwner::attempt(attempt_id.clone())
                    && media.kind == recording::MediaFileKind::Video
                    && media.state == recording::MediaFileState::Writing
            });
            let binding_open = snap.recording.danmaku_bindings.iter().any(|binding| {
                binding.session_id == "size-split-reap"
                    && binding.state == recording::DanmakuBindingState::Open
            });
            if row_open && binding_open {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the open part row and its Open binding were not registered within 10s"
            );
            thread::sleep(Duration::from_millis(20));
        }
        let snap = b.snapshot();
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .collect();
        assert_eq!(rows.len(), 1, "the open part already has a row");
        assert_eq!(rows[0].state, recording::MediaFileState::Writing);
        let bindings: Vec<_> = snap
            .recording
            .danmaku_bindings
            .iter()
            .filter(|binding| binding.session_id == "size-split-reap")
            .collect();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].state, recording::DanmakuBindingState::Open);
        assert!(!emitted.lock().unwrap().iter().any(|record| record.event.event_type == "FileClosed"));
        // Release EOF: the splitter closes the final part and the pump closes
        // the row/seals the XML; only then can reap finish the attempt.
        open_split_gate(&gate);
        wait_until_split_finished(&b, 6703);
        assert_eq!(b.ffmpeg_reap_finished(), 1);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let row = snap.recording.media_files.iter().find(|media| media.id == rows[0].id).unwrap();
        assert_eq!(row.state, recording::MediaFileState::Closed);
        assert!(row.size_bytes > 0);
        let binding = snap.recording.danmaku_bindings.iter().find(|binding| binding.id == bindings[0].id).unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert!(dir.join("records").join("6703").join("show_part000.xml").is_file());
        let events = emitted.lock().unwrap().clone();
        assert_eq!(events.iter().filter(|record| record.event.event_type == "FileOpening").count(), 1);
        assert_eq!(events.iter().filter(|record| record.event.event_type == "FileClosed").count(), 1);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_stop_active_drains_the_splitter_and_finalizes_the_open_part() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let (mut proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6704,
            "size-split-stop",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(SplitGateReader {
                prefix: std::io::Cursor::new(split_test_flv(1, 3, 100)),
                gate: gate.clone(),
            }),
            1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        proc.runtime = ActiveRuntime::Process(
            Command::new("cmd").args(["/C", "exit", "0"]).spawn().unwrap(),
        );
        lock(&b.inner.ffmpeg_active).insert(6704, proc);
        wait_until_child_exited(&b, 6704);
        let release = {
            let gate = gate.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(250));
                open_split_gate(&gate);
            })
        };
        assert_eq!(b.ffmpeg_stop_active(Some(6704)), 1);
        release.join().unwrap();
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let rows: Vec<_> = snap
            .recording
            .media_files
            .iter()
            .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, recording::MediaFileState::Closed);
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.session_id == "size-split-stop")
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert!(dir.join("records").join("6704").join("show_part000.xml").is_file());
        let session = snap.recording.sessions.iter().find(|session| session.id == "size-split-stop").unwrap();
        assert!(session.state.is_terminal());
        let events = emitted.lock().unwrap().clone();
        assert_eq!(events.iter().filter(|record| record.event.event_type == "FileClosed").count(), 1);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        assert!(lock(&b.inner.ffmpeg_active).is_empty());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_split_uses_media_duration_for_row_and_closed_event() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        // One part whose media timeline is 600 s long (keyframe at 1 s, last
        // inter frame at 601 s). The test finishes in well under a second, so
        // wall-clock open/close would be ~0 s: only the splitter's media
        // duration can produce 600 s.
        let mut flv = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        flv.extend(split_test_tag(
            9,
            0,
            &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF],
        ));
        flv.extend(split_test_tag(8, 0, &[0xAF, 0x00, 0x12, 0x10]));
        flv.extend(split_test_tag(
            9,
            1_000,
            &[0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x65, 0x88],
        ));
        flv.extend(split_test_tag(
            9,
            601_000,
            &[0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, 0x01],
        ));
        let (proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6710,
            "size-split-media-duration",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(std::io::Cursor::new(flv)),
            16 * 1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        assert!(wait_split_handle(&proc));
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let snap = b.snapshot();
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap();
        assert_eq!(row.state, recording::MediaFileState::Closed);
        assert_eq!(
            row.duration_seconds,
            Some(600.0),
            "stored duration must be the splitter's media duration, not wall-clock"
        );
        let events = emitted.lock().unwrap().clone();
        let closed: Vec<_> = events
            .iter()
            .filter(|record| record.event.event_type == "FileClosed")
            .collect();
        assert_eq!(closed.len(), 1, "{events:?}");
        assert_eq!(
            closed[0].event.duration_seconds,
            Some(600.0),
            "closed event duration must use the same media duration"
        );
        assert_eq!(closed[0].event.file_size, Some(row.size_bytes));
        // A later tick observes the same closed snapshot and must not replace
        // the media duration with a wall-clock recomputation or re-emit.
        let summary = b.reconcile_recording_parts(&proc.part_context(), false, true);
        assert_eq!(summary.valid_count, 1);
        let snap = b.snapshot();
        let row = snap.recording.media_files.iter().find(|media| media.id == row.id).unwrap();
        assert_eq!(row.duration_seconds, Some(600.0));
        assert_eq!(
            emitted
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "FileClosed")
                .count(),
            1
        );
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_split_first_part_row_and_xml_anchor_include_preroll() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        // 5.08 s of pre-rolled audio before the first keyframe. PTS 0 of the
        // first part is the earliest audio frame, not the keyframe.
        let mut flv = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        flv.extend(split_test_tag(
            9,
            0,
            &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF],
        ));
        flv.extend(split_test_tag(8, 0, &[0xAF, 0x00, 0x12, 0x10]));
        for seq in 1..=3u8 {
            flv.extend(split_test_tag(8, (seq as u32 - 1) * 40, &[0xAF, 0x01, seq, 1, 2, 3]));
        }
        flv.extend(split_test_tag(
            9,
            5080,
            &[0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x65, 0x88],
        ));
        flv.extend(split_test_tag(
            9,
            5120,
            &[0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, 0x01],
        ));
        let before = now().timestamp_millis();
        let (proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6711,
            "size-split-preroll-anchor",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(std::io::Cursor::new(flv)),
            16 * 1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        assert!(wait_split_handle(&proc));
        let after = now().timestamp_millis();
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let snap = b.snapshot();
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap();
        let opened_ms = row.opened_at.timestamp_millis();
        let age_ms = after - opened_ms;
        assert!(
            (5000..6000).contains(&age_ms),
            "row opened_at must be the part's media start (~5.08 s before the keyframe callback), age={age_ms} ms (before={before}, after={after})"
        );
        assert!(
            opened_ms >= before - 5080 - 100,
            "media start cannot predate the pre-roll by more than its duration"
        );
        assert_eq!(
            row.duration_seconds,
            Some(5.12),
            "first-part duration covers pre-roll through the last frame"
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == row.id)
            .expect("XML binding for the first part");
        assert_eq!(
            binding.anchor_unix_ms, opened_ms,
            "XML anchor must be the same pre-roll-aware media start as the row"
        );
        assert_eq!(binding.anchor_quality, recording::DanmakuAnchorQuality::Callback);
        b.recording_finish_ffmpeg_attempt(&proc, false, true);
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let xml = dir.join("records").join("6711").join("show_part000.xml");
        assert!(xml.is_file(), "accepted first part gets its same-base XML");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_split_closed_part_is_restatted_and_a_missing_final_is_marked_missing() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let (proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6712,
            "size-split-restat",
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(std::io::Cursor::new(split_test_flv(1, 3, 200))),
            16 * 1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        assert!(wait_split_handle(&proc));
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let final_path = dir.join("records").join("6712").join("show_part000.flv");
        let snap = b.snapshot();
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap()
            .clone();
        assert_eq!(row.state, recording::MediaFileState::Closed);
        let original_len = std::fs::metadata(&final_path).unwrap().len();
        assert_eq!(row.size_bytes, original_len);

        // The Closed part is re-stat'ed on the next observation: a changed
        // actual length is used for the summary and kept on the row.
        {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new().append(true).open(&final_path).unwrap();
            file.write_all(b"extra").unwrap();
        }
        let summary = b.reconcile_recording_parts(&proc.part_context(), false, true);
        assert_eq!(summary.valid_count, 1);
        assert_eq!(
            summary.total_bytes,
            original_len + 5,
            "PartSummary must use the actual final length, not the snapshot"
        );
        let snap = b.snapshot();
        let row = snap.recording.media_files.iter().find(|media| media.id == row.id).unwrap().clone();
        assert_eq!(row.size_bytes, original_len + 5);

        // The published final is removed before the next tick/finalize: the
        // already-Closed row must become Missing and stop being counted.
        std::fs::remove_file(&final_path).unwrap();
        let summary = b.reconcile_recording_parts(&proc.part_context(), false, true);
        assert_eq!(summary.valid_count, 0, "a missing final must not be counted as valid output");
        assert_eq!(summary.total_bytes, 0);
        let snap = b.snapshot();
        let row = snap.recording.media_files.iter().find(|media| media.id == row.id).unwrap().clone();
        assert_eq!(
            row.state,
            recording::MediaFileState::Missing,
            "Closed row whose final disappeared must become Missing"
        );
        assert_eq!(row.size_bytes, 0);
        assert!(
            row.error.as_deref().is_some_and(|error| error.contains("丢失")),
            "{:?}",
            row.error
        );
        // The part had already been sealed (video Closed + XML published). A
        // Missing video cannot keep a Sealed binding: the same transaction
        // invalidates the binding and its XML row, while the physical XML file
        // is retained for manual recovery.
        let xml_media_id = {
            let snap = b.snapshot();
            let binding = snap
                .recording
                .danmaku_bindings
                .iter()
                .find(|binding| binding.video_media_id == row.id)
                .expect("binding for the lost part")
                .clone();
            assert_eq!(
                binding.state,
                recording::DanmakuBindingState::Failed,
                "a lost video invalidates its sealed XML binding"
            );
            assert!(
                binding
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("丢失")),
                "{:?}",
                binding.error
            );
            let xml_media = snap
                .recording
                .media_files
                .iter()
                .find(|media| media.id == binding.xml_media_id)
                .unwrap();
            assert_eq!(xml_media.state, recording::MediaFileState::Failed);
            assert_ne!(xml_media.state, recording::MediaFileState::Closed);
            binding.xml_media_id
        };
        assert!(!xml_media_id.is_empty());
        assert!(
            dir.join("records").join("6712").join("show_part000.xml").is_file(),
            "the sealed XML file is retained for manual recovery"
        );
        assert_eq!(
            emitted
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "FileClosed")
                .count(),
            1,
            "the original close event stays; disappearance adds no second close event"
        );
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert!(
            attempt.warnings.iter().any(|warning| warning.contains("Missing")),
            "{:?}",
            attempt.warnings
        );
        let warnings_before = attempt.warnings.len();
        // Finalization and repeated ticks keep the row Missing and do not
        // resurrect it or count its snapshot size.
        let summary = b.finalize_recording_parts(&proc, true);
        assert_eq!(summary.valid_count, 0);
        let summary = b.reconcile_recording_parts(&proc.part_context(), true, true);
        assert_eq!(summary.valid_count, 0);
        let snap = b.snapshot();
        let row = snap.recording.media_files.iter().find(|media| media.id == row.id).unwrap();
        assert_eq!(row.state, recording::MediaFileState::Missing);
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.warnings.len(), warnings_before, "the loss is reported once, not every tick");
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn size_stop_timeout_keeps_rows_open_until_a_delayed_final_remux_completes() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let settings = use_split_records_dir(&b, &dir);
        let helper = slow_fake_remux_binary(&dir);
        let _drain = SplitFinishWaitOverride::set(Duration::from_millis(250));
        let session = "size-split-slow-remux";
        let (mut proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6713,
            session,
            ffmpeg_recorder::OutputContainer::Mp4,
            Box::new(std::io::Cursor::new(split_test_flv(1, 3, 200))),
            16 * 1024 * 1024,
            helper,
        );
        proc.runtime = ActiveRuntime::Reaped;
        lock(&b.inner.ffmpeg_active).insert(6713, proc);
        // Wait until the pump has opened the part row, so stop begins while
        // the part is live and its (slow) final remux is still ahead.
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let opened = b.snapshot().recording.media_files.iter().any(|media| {
                media.owner == owner
                    && media.kind == recording::MediaFileKind::Video
                    && matches!(
                        media.state,
                        recording::MediaFileState::Writing | recording::MediaFileState::Finalizing
                    )
            });
            if opened {
                break;
            }
            assert!(Instant::now() < deadline, "open part row did not appear");
            thread::sleep(Duration::from_millis(10));
        }
        // A legacy nested leftover planted now must survive cleanup while the
        // detached pipeline is unfinished.
        let legacy_session = PathBuf::from(&settings.records_dir)
            .join("主播")
            .join(".loom-split")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&legacy_session).unwrap();
        std::fs::write(legacy_session.join("leftover.flv"), b"leftover").unwrap();

        let stop_started = Instant::now();
        assert_eq!(b.ffmpeg_stop_active(Some(6713)), 1);
        assert!(
            stop_started.elapsed() < Duration::from_secs(3),
            "a slow final remux must not hold the stop call for its whole duration"
        );
        {
            let snap = b.snapshot();
            let row = snap
                .recording
                .media_files
                .iter()
                .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
                .unwrap();
            assert!(
                matches!(
                    row.state,
                    recording::MediaFileState::Writing | recording::MediaFileState::Finalizing
                ),
                "the drain timeout must leave the open part non-terminal, not Failed: {:?}",
                row.state
            );
            let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
            assert_eq!(
                attempt.state,
                recording::AttemptState::Running,
                "the attempt must stay open until the final part is registered"
            );
            let live = snap.recording.sessions.iter().find(|s| s.id == session).unwrap();
            assert!(!live.state.is_terminal(), "the LiveSession must stay open until completion");
            assert!(
                !emitted
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|record| record.event.event_type == "FileClosed"),
                "no closed event may be emitted before the final MP4 exists"
            );
        }
        assert!(lock(&b.inner.ffmpeg_active).is_empty(), "the stopped runtime left the active map");
        assert!(
            lock(&b.inner.split_pipelines)
                .values()
                .any(|pipeline| !pipeline.snapshot.is_finished()),
            "the detached pipeline stays registered while it finishes"
        );
        // Cleanup must be vetoed by the registered detached pipeline and must
        // not consume its once-per-process attempt.
        b.recover_split_intermediates(&settings);
        assert!(legacy_session.exists(), "cleanup must respect a detached size-splitter pipeline");
        assert!(!b.inner.split_recovery_done.load(Ordering::SeqCst));

        // Background completion finalizes the attempt once the slow final remux
        // has published the MP4.
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let terminal = b
                .snapshot()
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.id == attempt_id)
                .is_some_and(|attempt| attempt.state.is_terminal());
            if terminal {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "background completion did not finalize the delayed final remux"
            );
            thread::sleep(Duration::from_millis(25));
        }
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let live = snap.recording.sessions.iter().find(|s| s.id == session).unwrap();
        assert!(live.state.is_terminal(), "the background completion ends the LiveSession");
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap()
            .clone();
        assert_eq!(row.state, recording::MediaFileState::Closed, "the delayed final part is Closed, not Failed");
        let final_path = PathBuf::from(&row.path);
        assert!(final_path.is_file(), "the delayed remux published the final MP4: {}", final_path.display());
        assert_eq!(row.size_bytes, std::fs::metadata(&final_path).unwrap().len());
        assert_eq!(
            row.duration_seconds,
            Some(0.102),
            "duration comes from the splitter timeline, not the slow remux wall time"
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == row.id)
            .expect("XML binding for the delayed part");
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert!(final_path.with_extension("xml").is_file());
        let events = emitted.lock().unwrap().clone();
        assert_eq!(
            events.iter().filter(|record| record.event.event_type == "FileClosed").count(),
            1,
            "the delayed final part gets its closing event exactly once"
        );
        let closed = events
            .iter()
            .find(|record| record.event.event_type == "FileClosed")
            .unwrap();
        assert_eq!(closed.event.duration_seconds, Some(0.102));
        assert_eq!(closed.event.file_size, Some(row.size_bytes));
        assert!(
            !dir.join("records").join(".loom-split").exists(),
            "the worker drain removed intermediates and remux temps"
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        // With the detached pipeline finished, a later cleanup pass runs.
        b.recover_split_intermediates(&settings);
        assert!(!legacy_session.exists(), "cleanup proceeds once no pipeline is unfinished");
        assert!(b.inner.split_recovery_done.load(Ordering::SeqCst));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_stop_timeout_with_blocked_reader_keeps_the_open_flv_row_until_drain() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let _drain = SplitFinishWaitOverride::set(Duration::from_millis(200));
        let session = "size-split-blocked-drain";
        let (mut proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6714,
            session,
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(SplitGateReader {
                prefix: std::io::Cursor::new(split_test_flv(1, 3, 100)),
                gate: gate.clone(),
            }),
            16 * 1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        proc.runtime = ActiveRuntime::Reaped;
        lock(&b.inner.ffmpeg_active).insert(6714, proc);
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let opened = b.snapshot().recording.media_files.iter().any(|media| {
                media.owner == owner && media.kind == recording::MediaFileKind::Video
            });
            if opened {
                break;
            }
            assert!(Instant::now() < deadline, "open FLV part row did not appear");
            thread::sleep(Duration::from_millis(10));
        }
        // Reader is blocked at EOF for longer than the drain timeout.
        assert_eq!(b.ffmpeg_stop_active(Some(6714)), 1);
        {
            let snap = b.snapshot();
            let row = snap
                .recording
                .media_files
                .iter()
                .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
                .unwrap();
            assert_eq!(
                row.state,
                recording::MediaFileState::Writing,
                "a timed-out direct-FLV part must stay Writing with its stale size, not be closed/failed early"
            );
            let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
            assert_eq!(attempt.state, recording::AttemptState::Running);
            let live = snap.recording.sessions.iter().find(|s| s.id == session).unwrap();
            assert!(!live.state.is_terminal());
            assert!(
                !emitted
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|record| record.event.event_type == "FileClosed"),
                "no early FileClosed while the direct-FLV part is still owned by the splitter"
            );
        }
        // Release the reader: the real pipeline closes the final FLV, the pump
        // registers it, and the background completion finishes the attempt.
        open_split_gate(&gate);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let terminal = b
                .snapshot()
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.id == attempt_id)
                .is_some_and(|attempt| attempt.state.is_terminal());
            if terminal {
                break;
            }
            assert!(Instant::now() < deadline, "background completion did not finalize the drained FLV part");
            thread::sleep(Duration::from_millis(25));
        }
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap()
            .clone();
        let final_path = PathBuf::from(&row.path);
        assert_eq!(row.state, recording::MediaFileState::Closed);
        assert!(final_path.is_file());
        assert_eq!(row.size_bytes, std::fs::metadata(&final_path).unwrap().len());
        assert_eq!(
            emitted
                .lock()
                .unwrap()
                .iter()
                .filter(|record| record.event.event_type == "FileClosed")
                .count(),
            1,
            "the drained final part gets its closing event exactly once"
        );
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == row.id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_shutdown_timeout_defers_attempt_and_rows_until_the_splitter_drains() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let _drain = SplitFinishWaitOverride::set(Duration::from_millis(200));
        let session = "size-split-shutdown-drain";
        let (mut proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            6715,
            session,
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(SplitGateReader {
                prefix: std::io::Cursor::new(split_test_flv(1, 3, 100)),
                gate: gate.clone(),
            }),
            16 * 1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        proc.runtime = ActiveRuntime::Reaped;
        lock(&b.inner.ffmpeg_active).insert(6715, proc);
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let opened = b.snapshot().recording.media_files.iter().any(|media| {
                media.owner == owner && media.kind == recording::MediaFileKind::Video
            });
            if opened {
                break;
            }
            assert!(Instant::now() < deadline, "open FLV part row did not appear");
            thread::sleep(Duration::from_millis(10));
        }
        b.shutdown();
        {
            let snap = b.snapshot();
            let row = snap
                .recording
                .media_files
                .iter()
                .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
                .unwrap();
            assert_eq!(
                row.state,
                recording::MediaFileState::Writing,
                "shutdown drain timeout must not finalize the open part from stale files"
            );
            let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
            assert_eq!(attempt.state, recording::AttemptState::Running);
            let live = snap.recording.sessions.iter().find(|s| s.id == session).unwrap();
            assert!(!live.state.is_terminal());
            assert!(
                !emitted
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|record| record.event.event_type == "FileClosed"),
                "shutdown emits no part close event"
            );
        }
        open_split_gate(&gate);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let terminal = b
                .snapshot()
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.id == attempt_id)
                .is_some_and(|attempt| attempt.state.is_terminal());
            if terminal {
                break;
            }
            assert!(Instant::now() < deadline, "background completion after shutdown did not finalize");
            thread::sleep(Duration::from_millis(25));
        }
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let live = snap.recording.sessions.iter().find(|s| s.id == session).unwrap();
        assert!(live.state.is_terminal());
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap()
            .clone();
        assert_eq!(row.state, recording::MediaFileState::Closed);
        let final_path = PathBuf::from(&row.path);
        assert!(final_path.is_file());
        assert_eq!(row.size_bytes, std::fs::metadata(&final_path).unwrap().len());
        let binding = snap
            .recording
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == row.id)
            .unwrap();
        assert_eq!(binding.state, recording::DanmakuBindingState::Sealed);
        assert!(
            !emitted
                .lock()
                .unwrap()
                .iter()
                .any(|record| record.event.event_type == "FileClosed"),
            "no FileClosed event while shutting down"
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn size_commit_cancel_timeout_defers_attempt_finalization_until_drain() {
        let (b, dir) = backend();
        enable_danmaku(&b, |_| {});
        let emitted = capture_events(&b);
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let _drain = SplitFinishWaitOverride::set(Duration::from_millis(200));
        let session = "size-split-commit-cancel";
        let room_id = 6716u32;
        let (mut proc, attempt_id) = split_test_proc(
            &b,
            &dir,
            room_id,
            session,
            ffmpeg_recorder::OutputContainer::Flv,
            Box::new(SplitGateReader {
                prefix: std::io::Cursor::new(split_test_flv(1, 3, 100)),
                gate: gate.clone(),
            }),
            16 * 1024 * 1024,
            PathBuf::from("ffmpeg-not-used"),
        );
        proc.runtime = ActiveRuntime::Reaped;
        let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let opened = b.snapshot().recording.media_files.iter().any(|media| {
                media.owner == owner && media.kind == recording::MediaFileKind::Video
            });
            if opened {
                break;
            }
            assert!(Instant::now() < deadline, "open FLV part row did not appear");
            thread::sleep(Duration::from_millis(10));
        }
        let mut guard = b.begin_start(room_id, true).unwrap();
        guard.cancelled.store(true, Ordering::SeqCst);
        let err = b.commit_start(&mut guard, proc).unwrap_err();
        assert!(err.contains("取消"), "{err}");
        assert!(lock(&b.inner.ffmpeg_active).is_empty(), "a cancelled start is not promoted");
        {
            let snap = b.snapshot();
            let row = snap
                .recording
                .media_files
                .iter()
                .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
                .unwrap();
            assert_eq!(
                row.state,
                recording::MediaFileState::Writing,
                "cancel drain timeout must not close/fail the open part early"
            );
            let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
            assert_eq!(attempt.state, recording::AttemptState::Running);
            let live = snap.recording.sessions.iter().find(|s| s.id == session).unwrap();
            assert!(!live.state.is_terminal());
        }
        open_split_gate(&gate);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let terminal = b
                .snapshot()
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.id == attempt_id)
                .is_some_and(|attempt| attempt.state.is_terminal());
            if terminal {
                break;
            }
            assert!(Instant::now() < deadline, "background completion after cancelled start did not finalize");
            thread::sleep(Duration::from_millis(25));
        }
        let snap = b.snapshot();
        let attempt = snap.recording.attempts.iter().find(|attempt| attempt.id == attempt_id).unwrap();
        assert_eq!(attempt.state, recording::AttemptState::Completed, "{:?}", attempt.error);
        let row = snap
            .recording
            .media_files
            .iter()
            .find(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
            .unwrap()
            .clone();
        assert_eq!(row.state, recording::MediaFileState::Closed);
        let final_path = PathBuf::from(&row.path);
        assert!(final_path.is_file());
        assert_eq!(row.size_bytes, std::fs::metadata(&final_path).unwrap().len());
        let events = emitted.lock().unwrap().clone();
        assert_eq!(
            events
                .iter()
                .filter(|record| record.event.event_type == "FileClosed")
                .count(),
            1,
            "the drained part gets its single closing event when it is actually final"
        );
        assert!(snap.recording.validate().is_empty(), "{:?}", snap.recording.validate());
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftover_split_intermediates_are_removed_without_touching_final_parts() {
        let (b, dir) = backend();
        let settings = b.snapshot().settings;
        assert!(
            settings.recorder_name_rule.starts_with("{owner}/"),
            "fixture must exercise the default owner subdirectory rule: {}",
            settings.recorder_name_rule
        );
        let recordings = PathBuf::from(&settings.records_dir);
        // New production layout: the private session lives directly under the
        // records root, regardless of the owner subdirectory in the name rule.
        let root_session = uuid::Uuid::new_v4().to_string();
        let hidden = recordings.join(".loom-split").join(&root_session);
        std::fs::create_dir_all(&hidden).unwrap();
        std::fs::write(hidden.join("show_part000.flv"), b"intermediate").unwrap();
        // A killed remux leaves its temp inside the session directory.
        std::fs::write(
            hidden.join(format!(".show_part000.mp4.{}.tmp", uuid::Uuid::new_v4())),
            b"remux-temp",
        )
        .unwrap();
        // A literal `.loom-split` component in a user name rule may put final
        // files directly into the hidden root: they must survive.
        let user_file_in_hidden_root = recordings.join(".loom-split").join("keep-user-final.flv");
        std::fs::write(&user_file_in_hidden_root, b"user-final").unwrap();

        // Legacy layout from the previous release: intermediates lived under
        // the name-rule output parent (`records/<owner>/.loom-split/<session>`).
        let owner_dir = recordings.join("主播");
        let legacy_session = uuid::Uuid::new_v4().to_string();
        let legacy_hidden = owner_dir.join(".loom-split").join(&legacy_session);
        std::fs::create_dir_all(&legacy_hidden).unwrap();
        std::fs::write(legacy_hidden.join("show_part001.flv"), b"legacy-intermediate").unwrap();

        let final_part = owner_dir.join("2026-12-28 23-00-00-标题_part000.flv");
        std::fs::create_dir_all(final_part.parent().unwrap()).unwrap();
        std::fs::write(&final_part, b"final-part").unwrap();

        // A user name rule with a non-session (non-UUID) directory below a
        // literal `.loom-split` is not splitter state and must never be removed.
        let user_literal = recordings.join("literal").join(".loom-split");
        let user_final = user_literal.join("my-finals").join("show_part000.flv");
        std::fs::create_dir_all(user_final.parent().unwrap()).unwrap();
        std::fs::write(&user_final, b"user-literal-final").unwrap();

        b.recover_split_intermediates(&settings);
        assert!(!hidden.exists(), "root session directory (intermediate + remux temp) removed");
        assert!(!legacy_hidden.exists(), "nested owner-subdirectory session removed");
        assert!(
            !owner_dir.join(".loom-split").exists(),
            "empty legacy hidden parent removed"
        );
        assert_eq!(
            std::fs::read(&user_file_in_hidden_root).unwrap(),
            b"user-final",
            "non-session files in a literal .loom-split are never touched"
        );
        assert_eq!(
            std::fs::read(&user_final).unwrap(),
            b"user-literal-final",
            "user finals under a literal .loom-split directory survive"
        );
        assert_eq!(std::fs::read(&final_part).unwrap(), b"final-part", "final parts are never touched");
        // The once-per-process flag is set after this actual pass.
        assert!(b.inner.split_recovery_done.load(Ordering::SeqCst));
        let later_session = recordings.join(".loom-split").join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&later_session).unwrap();
        b.recover_split_intermediates(&settings);
        assert!(later_session.exists(), "recovery runs at most once per process after a pass");
        let _ = std::fs::remove_dir_all(&later_session);

        // Guard: while a start reservation exists, cleanup is skipped and does
        // NOT consume the once-per-process flag; a later supervisor start (after
        // the manual Size recording finishes) still cleans the leftovers.
        let (b2, dir2) = backend();
        let settings2 = b2.snapshot().settings;
        let recordings2 = PathBuf::from(&settings2.records_dir);
        let hidden2 = recordings2
            .join(".loom-split")
            .join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir_all(&hidden2).unwrap();
        std::fs::write(hidden2.join("part.flv"), b"x").unwrap();
        lock(&b2.inner.start_reservations).insert(
            9,
            StartReservation {
                token: 1,
                cancelled: Arc::new(AtomicBool::new(false)),
                manual: false,
                fallback: false,
            },
        );
        b2.recover_split_intermediates(&settings2);
        assert!(hidden2.exists(), "cleanup skipped while a start/runtime may be writing");
        assert!(
            !b2.inner.split_recovery_done.load(Ordering::SeqCst),
            "a skipped guard check must not consume the once-per-process flag"
        );
        lock(&b2.inner.start_reservations).clear();
        b2.recover_split_intermediates(&settings2);
        assert!(!hidden2.exists(), "the later pass cleans what the skipped call left alone");
        assert!(!recordings2.join(".loom-split").exists(), "empty hidden root removed");
        assert!(b2.inner.split_recovery_done.load(Ordering::SeqCst));
        b.shutdown();
        b2.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// Real-tool supervisor pass (gated by BLT_E2E=1): a real FFmpeg and a real
    /// mesio read a generated FLV from a loopback HTTP server, the supervisor
    /// spawns them with the Size argv, the host splitter drains their stdout,
    /// and reap/finalize completes the attempt with `_partNNN.flv` rows.
    /// Rotation thresholds in settings are MiB-granular (16 MiB minimum), so
    /// this short source produces one part per engine; multi-part rotation is
    /// covered by the splitter/E2E tests with small targets.
    #[test]
    fn real_engine_size_supervisor_run_completes() {
        if std::env::var("BLT_E2E").ok().as_deref() != Some("1") {
            eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
            return;
        }
        let resolved = tools::resolve(&Settings::default());
        let (Some(ffmpeg), Some(ffprobe)) = (resolved.ffmpeg.clone(), resolved.ffprobe.clone()) else {
            eprintln!("skip: ffmpeg/ffprobe not resolvable (BLT_FFMPEG/BLT_FFPROBE or .dev-toolchains)");
            return;
        };
        let mesio = resolved.mesio.clone();
        // Generated 8 s FLV source (1 s GOP) served over loopback HTTP.
        let source_dir = std::env::temp_dir().join(format!("blt-size-supervisor-src-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("source.flv");
        let mut generator = Command::new(&ffmpeg);
        generator
            .args([
                "-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "testsrc2=size=160x120:rate=12",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-g", "12", "-keyint_min", "12", "-sc_threshold", "0", "-bf", "0",
                "-c:a", "aac", "-b:a", "64k", "-t", "8",
            ])
            .arg(&source)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let generated = generator.status().expect("spawn source generator");
        assert!(generated.success(), "source generation failed");
        let bytes = std::sync::Arc::new(std::fs::read(&source).unwrap());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let bytes = bytes.clone();
                std::thread::spawn(move || {
                    use std::io::{Read as _, Write as _};
                    let mut request = [0u8; 4096];
                    let count = stream.read(&mut request).unwrap_or(0);
                    if String::from_utf8_lossy(&request[..count]).starts_with("GET ") {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bytes.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(&bytes);
                        let _ = stream.flush();
                    }
                });
            }
        });
        for engine in [RecorderEngine::Ffmpeg, RecorderEngine::Mesio] {
            if engine == RecorderEngine::Mesio && mesio.is_none() {
                eprintln!("skip mesio: BLT_MESIO/.dev-toolchains mesio not resolvable");
                continue;
            }
            let (b, dir) = backend();
            let mut settings = b.snapshot().settings;
            settings.ffmpeg_path = ffmpeg.to_string_lossy().into_owned();
            if let Some(mesio) = &mesio {
                settings.mesio_path = mesio.to_string_lossy().into_owned();
            }
            settings.records_dir = dir.join("records").to_string_lossy().into_owned();
            b.save_settings(settings).unwrap();
            let room = 6800u32;
            add_live_room(&b, room, Some(engine), false);
            let mut overrides = b.room_overrides(room).unwrap();
            overrides.segment_mode = Some(RecorderSegmentMode::Size);
            overrides.segment_size_mb = Some(16);
            b.set_room_overrides(room, overrides).unwrap();
            let mut info = fake_play_info();
            info["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"][0]["base_url"] =
                json!("/source.flv");
            info["playurl_info"]["playurl"]["stream"][0]["format"][0]["codec"][0]["url_info"][0]
                ["host"] = json!(format!("http://127.0.0.1:{port}"));
            *lock(&b.inner.test_play_info) = Some(info);
            b.ffmpeg_start_recording(room, recording::AttemptTrigger::Manual)
                .unwrap_or_else(|err| panic!("{engine:?}: start failed: {err}"));
            {
                let active = lock(&b.inner.ffmpeg_active);
                let proc = active.get(&room).expect("active size runtime");
                assert_eq!(proc.engine, engine);
                assert_eq!(proc.segment_mode, RecorderSegmentMode::Size);
                assert!(proc.split.is_some());
            }
            // The loopback source ends after ~8 s: wait for the child, the
            // splitter pipeline and the reaped terminal attempt.
            let deadline = Instant::now() + Duration::from_secs(90);
            let attempt_id = loop {
                let finished = {
                    let mut active = lock(&b.inner.ffmpeg_active);
                    active.get_mut(&room).is_some_and(|proc| {
                        let child_done = match &mut proc.runtime {
                            ActiveRuntime::Process(child) => matches!(child.try_wait(), Ok(Some(_))),
                            _ => true,
                        };
                        child_done && proc.split.as_ref().is_none_or(|split| split.is_finished())
                    })
                };
                if finished {
                    b.ffmpeg_reap_finished();
                }
                let snap = b.snapshot();
                if let Some(attempt) = snap
                    .recording
                    .attempts
                    .iter()
                    .find(|attempt| attempt.room_id == room && attempt.state.is_terminal())
                {
                    break attempt.id.clone();
                }
                assert!(
                    Instant::now() < deadline,
                    "{engine:?}: supervisor size run did not finish in time; active={}",
                    lock(&b.inner.ffmpeg_active).len()
                );
                thread::sleep(Duration::from_millis(100));
            };
            let snap = b.snapshot();
            let attempt = snap
                .recording
                .attempts
                .iter()
                .find(|attempt| attempt.id == attempt_id)
                .unwrap();
            assert_eq!(attempt.state, recording::AttemptState::Completed, "{engine:?}: {:?}", attempt.error);
            assert_eq!(attempt.engine, recording::EngineKind::from(engine));
            let owner = recording::MediaFileOwner::attempt(attempt_id.clone());
            let rows: Vec<_> = snap
                .recording
                .media_files
                .iter()
                .filter(|media| media.owner == owner && media.kind == recording::MediaFileKind::Video)
                .collect();
            assert!(!rows.is_empty(), "{engine:?}: at least one final Size part row");
            for row in &rows {
                assert_eq!(row.state, recording::MediaFileState::Closed, "{engine:?}");
                assert!(row.size_bytes > 0);
                let name = Path::new(&row.path).file_name().unwrap().to_string_lossy().into_owned();
                assert!(
                    name.contains("_part") && name.ends_with(".flv") && row.segment_index.is_some(),
                    "{engine:?}: Size part naming/index: {name} ({:?})",
                    row.segment_index
                );
                let part = Path::new(&row.path);
                assert!(part.is_file(), "{engine:?}: part exists: {}", part.display());
                // The published part is a complete, decodable FLV whose first
                // video packet is a keyframe.
                let first_flags = Command::new(&ffprobe)
                    .args([
                        "-v", "error", "-select_streams", "v:0", "-read_intervals", "%+#1",
                        "-show_entries", "packet=flags", "-of", "csv=p=0",
                    ])
                    .arg(part)
                    .output()
                    .expect("ffprobe part");
                let flags = String::from_utf8_lossy(&first_flags.stdout);
                assert!(
                    flags.lines().next().unwrap_or("").trim().starts_with('K'),
                    "{engine:?}: first video packet keyframe: {flags:?}"
                );
                let decode = Command::new(&ffmpeg)
                    .args(["-hide_banner", "-v", "error", "-i"])
                    .arg(part)
                    .args(["-f", "null", "-"])
                    .output()
                    .expect("decode part");
                assert!(
                    decode.status.success() && decode.stderr.is_empty(),
                    "{engine:?}: part decode: {}",
                    String::from_utf8_lossy(&decode.stderr)
                );
            }
            // No base single file and no hidden intermediates remain.
            let session = snap
                .recording
                .sessions
                .iter()
                .find(|session| session.id == attempt.session_id)
                .unwrap();
            assert!(session.state.is_terminal());
            let session_dir = Path::new(&rows[0].path).parent().unwrap();
            assert!(!session_dir.join(".loom-split").exists(), "{engine:?}: hidden dirs cleaned");
            for entry in std::fs::read_dir(session_dir).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                assert!(
                    name.ends_with(".flv") || name.ends_with(".xml") || name.ends_with(".log"),
                    "{engine:?}: unexpected file left in records dir: {name}"
                );
            }
            assert!(snap.recording.validate().is_empty(), "{engine:?}: {:?}", snap.recording.validate());
            eprintln!(
                "size-supervisor {engine:?}: attempt {attempt_id} completed with {} part row(s)",
                rows.len()
            );
            b.shutdown();
            let _ = std::fs::remove_dir_all(&dir);
        }
        let _ = std::fs::remove_dir_all(&source_dir);
    }

    #[cfg(windows)]
    #[test]
    fn auto_record_off_keeps_active_recording_completes_it_on_reap_and_still_allows_runtime_fallback() {
        let (b, dir) = backend();
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7560, Some(RecorderEngine::Mesio), true);
        add_live_room(&b, 7561, Some(RecorderEngine::Ffmpeg), true);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(7560, recording::AttemptTrigger::Auto).unwrap();
        b.ffmpeg_start_recording(7561, recording::AttemptTrigger::Auto).unwrap();
        let (out_mesio, session_id, out_ffmpeg) = {
            let active = lock(&b.inner.ffmpeg_active);
            (
                active.get(&7560).unwrap().output.clone(),
                active.get(&7560).unwrap().session_id.clone(),
                active.get(&7561).unwrap().output.clone(),
            )
        };

        // Turn auto-record off for both while their attempts are active.
        b.set_room_auto_record(7560, false).unwrap();
        b.set_room_auto_record(7561, false).unwrap();
        // A switch change drops the cached poll observation; the supervisor
        // refreshes it on the next poll. Restore a live observation so the
        // runtime fallback's liveness confirmation (test seam = cache) sees
        // the still-running chains as live.
        for id in [7560u32, 7561] {
            lock(&b.inner.room_cache).insert(id, live_poll_info(id, Some(now())));
        }
        {
            let active = lock(&b.inner.ffmpeg_active);
            assert!(
                active.contains_key(&7560) && active.contains_key(&7561),
                "turning auto-record off must not stop active attempts"
            );
        }
        assert!(!b.room_auto_record(7560));
        let stored: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        let mirror = stored.iter().find(|r| r.room_id == 7560).unwrap();
        assert!(!mirror.auto_record);
        assert_eq!(
            b.snapshot().recording.attempts.iter().filter(|a| !a.state.is_terminal()).count(),
            2
        );

        std::fs::write(&out_mesio, vec![7u8; 256]).unwrap();
        std::fs::write(&out_ffmpeg, vec![8u8; 128]).unwrap();
        wait_until_child_exited(&b, 7560);
        wait_until_child_exited(&b, 7561);
        b.ffmpeg_reap_finished();

        let snap = b.snapshot();
        let primary = snap.recording.attempts.iter().find(|a| a.room_id == 7560 && a.session_id == session_id).unwrap();
        assert_eq!(primary.state, recording::AttemptState::Completed);
        let fallback = snap
            .recording
            .attempts
            .iter()
            .find(|a| a.room_id == 7560 && a.trigger == recording::AttemptTrigger::Fallback)
            .expect("the one-shot runtime fallback still runs while auto-record is off");
        assert_eq!(fallback.engine, recording::EngineKind::Ffmpeg);
        assert_eq!(fallback.session_id, session_id);
        assert_eq!(fallback.config, primary.config, "fallback copies the parent snapshot");
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7560).expect("fallback process is active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::Mesio);
            assert_eq!(proc.trigger, recording::AttemptTrigger::Fallback);
        }

        // An explicit-FFmpeg room finishes Completed with auto-record off and
        // gets no fallback; automatic retry is also blocked (switch is off).
        let completed = snap.recording.attempts.iter().find(|a| a.room_id == 7561).unwrap();
        assert_eq!(completed.state, recording::AttemptState::Completed);
        assert_eq!(snap.recording.attempts.iter().filter(|a| a.room_id == 7561).count(), 1);
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7561));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn immediate_retry_requires_current_auto_record_and_snapshots_fresh_settings() {
        let (b, dir) = backend();
        let fresh_dir = dir.join("retry-fresh");
        let fresh_dir_2 = dir.join("retry-fresh-2");
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.recorder_quality = 8000;
        settings.recorder_output_format = RecorderOutputFormat::Mkv;
        settings.recorder_segment_mode = RecorderSegmentMode::Time;
        settings.recorder_segment_minutes = 45;
        settings.recorder_save_cover = true;
        settings.recorder_record_retry_immediately = true;
        settings.records_dir = fresh_dir.to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7720, Some(RecorderEngine::Ffmpeg), true); // auto on: retry allowed
        add_live_room(&b, 7721, Some(RecorderEngine::Ffmpeg), true); // switched off
        add_live_room(&b, 7722, Some(RecorderEngine::Ffmpeg), true); // switched off
        install_play_info_seam(&b);
        for id in [7720u32, 7721, 7722] {
            b.ffmpeg_start_recording(id, recording::AttemptTrigger::Auto).unwrap();
        }
        let outputs: Vec<(PathBuf, ffmpeg_recorder::OutputContainer)> = {
            let active = lock(&b.inner.ffmpeg_active);
            [7720u32, 7721, 7722]
                .iter()
                .map(|id| {
                    let proc = active.get(id).unwrap();
                    // The primary snapshot requests Time segments, so the fake
                    // process's media is the first part file, not the base.
                    (
                        ffmpeg_recorder::segment_output_path(
                            &proc.output,
                            proc.output_container,
                            0,
                        ),
                        proc.output_container,
                    )
                })
                .collect()
        };
        for (output, _) in &outputs {
            std::fs::write(output, vec![6u8; 128]).unwrap();
        }
        for id in [7720u32, 7721, 7722] {
            wait_until_child_exited(&b, id);
        }

        // Change both scheduling (auto-record off) and content settings after
        // the attempts started but before they are reaped.
        b.set_room_auto_record(7721, false).unwrap();
        b.set_room_auto_record(7722, false).unwrap();
        let mut next = b.snapshot().settings.clone();
        next.recorder_quality = 9000;
        next.recorder_output_format = RecorderOutputFormat::Flv;
        next.recorder_segment_mode = RecorderSegmentMode::Off;
        next.recorder_segment_minutes = 15;
        next.recorder_save_cover = false;
        next.recorder_quality_retry = 2;
        next.records_dir = fresh_dir_2.to_string_lossy().into_owned();
        b.save_settings(next).unwrap();

        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        let attempts_for = |id: u32| -> Vec<&recording::RecordingAttempt> {
            snap.recording.attempts.iter().filter(|a| a.room_id == id).collect()
        };

        let retry_room = attempts_for(7720);
        assert_eq!(
            retry_room.len(),
            2,
            "auto-record on retries immediately: attempts={:?}; supervisor_error={:?}",
            snap.recording.attempts,
            b.recorder_cached().error
        );
        let primary = retry_room.iter().find(|a| a.trigger == recording::AttemptTrigger::Auto).unwrap();
        let retry = retry_room.iter().find(|a| a.trigger == recording::AttemptTrigger::Retry).unwrap();
        let primary_config = primary.config.as_ref().expect("primary snapshot");
        assert_eq!(primary_config.quality, 8000);
        assert_eq!(primary_config.records_dir, fresh_dir.to_string_lossy());
        assert_eq!(primary_config.output_format, RecorderOutputFormat::Mkv);
        assert_eq!(primary_config.segment_minutes, 45);
        assert!(primary_config.save_cover);
        let retry_config = retry.config.as_ref().expect("retry snapshots fresh settings");
        assert_eq!(retry_config.quality, 9000, "retry is a new session with fresh settings");
        assert_eq!(retry_config.records_dir, fresh_dir_2.to_string_lossy());
        assert_eq!(retry_config.output_format, RecorderOutputFormat::Flv);
        assert_eq!(retry_config.segment_mode, RecorderSegmentMode::Off);
        assert_eq!(retry_config.segment_minutes, 15);
        assert!(!retry_config.save_cover);
        assert_eq!(retry_config.quality_retry, 2);
        assert_ne!(retry.session_id, primary.session_id);
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7720).expect("retry is running");
            assert_eq!(proc.trigger, recording::AttemptTrigger::Retry);
            assert!(proc.records_root.starts_with(&fresh_dir_2), "{:?}", proc.records_root);
            assert_eq!(proc.segment_mode, RecorderSegmentMode::Off);
        }
        assert_eq!(attempts_for(7721).len(), 1, "auto-record off at reap time blocks retry");
        assert_eq!(attempts_for(7722).len(), 1, "auto-record off at reap time blocks retry");
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7721));
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&7722));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn runtime_fallback_uses_the_parent_session_snapshot_after_content_changes() {
        let (b, dir) = backend();
        let old_dir = dir.join("snapshot-old");
        let new_dir = dir.join("snapshot-new");
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.mesio_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.recorder_record_retry_immediately = false;
        settings.records_dir = old_dir.to_string_lossy().into_owned();
        b.save_settings(settings).unwrap();
        add_live_room(&b, 7730, Some(RecorderEngine::Mesio), true);
        install_play_info_seam(&b);
        let mut overrides = b.room_overrides(7730).unwrap();
        overrides.engine = Some(RecorderEngine::Mesio);
        overrides.segment_mode = Some(RecorderSegmentMode::Time);
        overrides.segment_minutes = Some(30);
        overrides.save_cover = Some(true);
        overrides.quality = Some(10000);
        b.set_room_overrides(7730, overrides).unwrap();
        b.ffmpeg_start_recording(7730, recording::AttemptTrigger::Auto).unwrap();
        let (base, session_id, old_root, old_snapshot) = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7730).expect("Mesio attempt active");
            assert_eq!(proc.engine, RecorderEngine::Mesio);
            assert_eq!(proc.config.records_dir, old_dir.to_string_lossy());
            (
                proc.output.clone(),
                proc.session_id.clone(),
                proc.records_root.clone(),
                proc.config.clone(),
            )
        };
        assert_eq!(old_snapshot.save_cover, true);
        assert_eq!(old_snapshot.segment_minutes, 30);
        assert_eq!(old_snapshot.only_audio, false);
        assert_eq!(old_snapshot.quality, 10000);
        // A valid Time segment makes the fake exit a mid-run failure while live.
        let part0 = crate::mesio::segment_output_path(&base, 0);
        std::fs::write(&part0, vec![9u8; 40]).unwrap();
        wait_until_child_exited(&b, 7730);

        // Change every content field after the session started.
        let mut changed = b.room_overrides(7730).unwrap();
        changed.segment_mode = Some(RecorderSegmentMode::Off);
        changed.segment_minutes = Some(5);
        changed.save_cover = Some(false);
        changed.quality = Some(8000);
        changed.only_audio = Some(true);
        b.set_room_overrides(7730, changed).unwrap();
        // The records dir is global-only; change the global setting.
        let mut next_settings = b.snapshot().settings.clone();
        next_settings.records_dir = new_dir.to_string_lossy().into_owned();
        b.save_settings(next_settings).unwrap();

        b.ffmpeg_reap_finished();
        let snap = b.snapshot();
        let attempts: Vec<_> = snap.recording.attempts.iter().filter(|a| a.room_id == 7730).collect();
        assert_eq!(attempts.len(), 2, "{attempts:?}");
        let primary = attempts.iter().find(|a| a.trigger == recording::AttemptTrigger::Auto).unwrap();
        let fallback = attempts.iter().find(|a| a.trigger == recording::AttemptTrigger::Fallback).unwrap();
        assert_eq!(primary.config, Some(old_snapshot.clone()));
        assert_eq!(fallback.config, primary.config, "fallback copies parent snapshot verbatim");
        {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = active.get(&7730).expect("FFmpeg fallback active");
            assert_eq!(proc.engine, RecorderEngine::Ffmpeg);
            assert_eq!(proc.requested_engine, RecorderEngine::Mesio);
            assert_eq!(proc.session_id, session_id);
            assert_eq!(proc.segment_mode, RecorderSegmentMode::Time, "segment mode from snapshot");
            assert_eq!(proc.records_root, old_root, "records root from snapshot");
            assert!(proc.output.starts_with(&old_root), "{:?}", proc.output);
            assert!(!proc.output.starts_with(&new_dir), "mid-session records_dir must not move the fallback");
            assert_eq!(proc.config, old_snapshot);
            assert_eq!(proc.config.segment_minutes, 30);
            assert_eq!(proc.config.only_audio, false);
            assert_eq!(proc.config.save_cover, true);
            assert_eq!(proc.config.quality, 10000);
        }
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn started_event_save_cover_reads_the_frozen_snapshot_not_current_overrides() {
        let (b, dir) = backend();
        let records = dir.join("cover-records");
        std::fs::create_dir_all(&records).unwrap();
        add_live_room(&b, 7740, Some(RecorderEngine::Ffmpeg), true);
        add_live_room(&b, 7741, Some(RecorderEngine::Ffmpeg), true);
        add_live_room(&b, 7742, Some(RecorderEngine::Mesio), true);
        add_live_room(&b, 7743, Some(RecorderEngine::BililiveFlv), true);
        let snapshots = [
            (7740u32, RecorderEngine::Ffmpeg, true),
            (7741, RecorderEngine::Ffmpeg, false),
            (7742, RecorderEngine::Mesio, true),
            (7743, RecorderEngine::BililiveFlv, true),
        ];
        // Current room overrides say the opposite of each frozen snapshot.
        for (id, _, save_cover) in snapshots {
            let mut overrides = b.room_overrides(id).unwrap();
            overrides.save_cover = Some(!save_cover);
            b.set_room_overrides(id, overrides).unwrap();
            lock(&b.inner.room_cache).get_mut(&id).unwrap().cover =
                format!("https://example.invalid/{id}.jpg");
        }
        for (id, engine, save_cover) in snapshots {
            let output = records.join(format!("cover-{id}.flv"));
            std::fs::write(&output, vec![5u8; 32]).unwrap();
            let mut command = Command::new("cmd");
            command
                .args(["/C", "ping -n 30 127.0.0.1 >nul"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let child = command.spawn().unwrap();
            lock(&b.inner.ffmpeg_active).insert(
                id,
                FfmpegActive {
                    runtime: ActiveRuntime::Process(child),
                    room_id: id,
                    output,
                    segment_mode: RecorderSegmentMode::Off,
                    output_container: ffmpeg_recorder::OutputContainer::Flv,
                    engine,
                    requested_engine: engine,
                    fallback_reason: None,
                    trigger: recording::AttemptTrigger::Auto,
                    session_id: format!("cover-{id}"),
                    started_at: now(),
                    http_fallback: false,
                    started_emitted: false,
                    attempt_id: String::new(),
                    media_id: String::new(),
                    records_root: records.clone(),
                    config: recording::AttemptConfigSnapshot {
                        save_cover,
                        ..Default::default()
                    },
                    native_report: None,
                    stop_incomplete: false,
                    split: None,
                },
            );
        }
        *lock(&b.inner.test_cover_jobs) = Some(Vec::new());
        lock(&b.inner.recorder).cached.running = true;
        install_poll_seam(
            &b,
            [7740u32, 7741, 7742, 7743]
                .into_iter()
                .map(|id| {
                    let mut info = LiveRoomInfo::default();
                    info.room_id = id;
                    info.live_status = 0;
                    info.cover = format!("https://example.invalid/{id}.jpg");
                    info
                })
                .collect(),
        );
        b.ffmpeg_tick().unwrap();
        let jobs = lock(&b.inner.test_cover_jobs).clone().unwrap();
        // All three engine families reach the cover job from the frozen
        // snapshot; the snapshot-disabled room does not.
        assert_eq!(jobs.len(), 3, "only snapshot-enabled rooms save their cover: {jobs:?}");
        for id in [7740u32, 7742, 7743] {
            assert!(
                jobs.iter().any(|(url, path)| {
                    *url == format!("https://example.invalid/{id}.jpg")
                        && *path == records.join(format!("cover-{id}.cover.jpg"))
                }),
                "missing cover job for room {id}: {jobs:?}"
            );
        }
        assert!(
            jobs.iter().all(|(url, _)| !url.contains("7741")),
            "snapshot save_cover=false must not save a cover: {jobs:?}"
        );
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn room_adoption_is_store_authoritative_and_never_clobbers_auto_record() {
        let (b, dir) = backend();
        add_live_room(&b, 7750, Some(RecorderEngine::Ffmpeg), true);
        b.set_room_auto_record(7750, false).unwrap();
        {
            // Simulate a stale mirror written by an older reader: `true` must
            // not win over the loaded store.
            let mut rooms = lock(&b.inner.ffmpeg_rooms);
            let mirror = rooms.iter_mut().find(|room| room.room_id == 7750).unwrap();
            mirror.auto_record = true;
            write_json(&ffmpeg_rooms_path(&dir), &*rooms).unwrap();
        }
        b.recording_adopt_engine_rooms();
        let room = b
            .snapshot()
            .recording
            .rooms
            .into_iter()
            .find(|room| room.room_id == 7750)
            .unwrap();
        assert!(!room.auto_record, "store wins");

        // A mirror-only room missing from the store is still adopted with its
        // auto-record switch, so an existing roster cannot lose rooms.
        lock(&b.inner.ffmpeg_rooms).push(FfmpegManagedRoom {
            room_id: 7751,
            auto_record: false,
            name: "mirror only".into(),
            title: "标题".into(),
            skip_live: None,
        });
        lock(&b.inner.ffmpeg_rooms).push(FfmpegManagedRoom {
            room_id: 7752,
            auto_record: true,
            name: "mirror auto".into(),
            title: "标题".into(),
            skip_live: None,
        });
        b.recording_adopt_engine_rooms();
        let adopted = b
            .snapshot()
            .recording
            .rooms
            .into_iter()
            .find(|room| room.room_id == 7751)
            .unwrap();
        assert!(!adopted.auto_record);
        let adopted_auto = b
            .snapshot()
            .recording
            .rooms
            .into_iter()
            .find(|room| room.room_id == 7752)
            .unwrap();
        assert!(adopted_auto.auto_record);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    const SHORT_ROOM: u32 = 52030;
    const REAL_ROOM: u32 = 21_696_950;

    fn canonical_room_info() -> LiveRoomInfo {
        LiveRoomInfo {
            room_id: REAL_ROOM,
            short_id: SHORT_ROOM,
            uname: "主播".into(),
            title: "标题".into(),
            live_status: 1,
            ..Default::default()
        }
    }

    /// Test seam: resolving `SHORT_ROOM` returns room info naming `REAL_ROOM`.
    fn install_short_room_seam(b: &Backend) {
        *lock(&b.inner.test_room_info) =
            Some(HashMap::from([(SHORT_ROOM, canonical_room_info())]));
    }

    /// Seed a store + mirror that still hold a room under its short id, with
    /// historical session/attempt/danmaku rows attached to that short id.
    fn write_legacy_short_room(dir: &Path, auto_record: bool) {
        let stamp = now();
        let mut store = recording::RecordingStore::default();
        store.rooms.push(recording::Room::new(SHORT_ROOM, auto_record, stamp));
        let mut session = recording::LiveSession::start("legacy-session", SHORT_ROOM, stamp);
        session.end(recording::LiveEndReason::Offline, stamp).unwrap();
        let mut attempt = recording::RecordingAttempt::new(
            "legacy-attempt",
            "legacy-session",
            SHORT_ROOM,
            1,
            recording::AttemptTrigger::Auto,
            recording::EngineKind::Ffmpeg,
            stamp,
        );
        attempt.state = recording::AttemptState::Failed;
        attempt.ended_at = Some(stamp);
        session.attempts.push("legacy-attempt".into());
        let mut danmaku = recording::DanmakuSession::new(
            "legacy-danmaku",
            "legacy-session",
            SHORT_ROOM,
            recording::DanmakuCaptureOptions::default(),
            stamp,
        );
        danmaku.state = recording::DanmakuSessionState::Stopped;
        danmaku.ended_at = Some(stamp);
        danmaku.stop_reason = Some(recording::DanmakuSessionStopReason::SessionEnded);
        session.danmaku_session = Some("legacy-danmaku".into());
        store.sessions.push(session);
        store.attempts.push(attempt);
        store.danmaku_sessions.push(danmaku);
        assert!(store.validate().is_empty(), "{:?}", store.validate());
        store.save(dir).unwrap();
        write_json(
            &ffmpeg_rooms_path(dir),
            &vec![FfmpegManagedRoom {
                room_id: SHORT_ROOM,
                auto_record,
                name: "主播".into(),
                title: "标题".into(),
                skip_live: None,
            }],
        )
        .unwrap();
    }

    fn open_legacy_backend(dir: &Path) -> Backend {
        let b = Backend::open(dir).unwrap();
        let mut settings = b.snapshot().settings;
        settings.auto_start_webhook = false;
        settings.recorder_engine = RecorderEngine::Ffmpeg;
        b.save_settings(settings).unwrap();
        b.stop_webhook();
        b
    }

    fn assert_rekeyed_everywhere(b: &Backend, dir: &Path) {
        let snap = b.snapshot();
        assert!(
            snap.recording.rooms.iter().any(|r| r.room_id == REAL_ROOM),
            "store room must be re-keyed to the canonical id: {:?}",
            snap.recording.rooms.iter().map(|r| r.room_id).collect::<Vec<_>>()
        );
        assert!(snap.recording.rooms.iter().all(|r| r.room_id != SHORT_ROOM));
        assert!(
            snap.recording.sessions.iter().all(|s| s.room_id == REAL_ROOM),
            "sessions must be re-keyed: {:?}",
            snap.recording.sessions.iter().map(|s| s.room_id).collect::<Vec<_>>()
        );
        assert!(snap.recording.sessions.iter().any(|s| s.id == "legacy-session"));
        assert!(
            snap.recording.attempts.iter().all(|a| a.room_id == REAL_ROOM),
            "attempts must be re-keyed: {:?}",
            snap.recording.attempts.iter().map(|a| a.room_id).collect::<Vec<_>>()
        );
        assert!(snap.recording.attempts.iter().any(|a| a.id == "legacy-attempt"));
        assert!(
            snap.recording.danmaku_sessions.iter().all(|d| d.room_id == REAL_ROOM),
            "danmaku sessions must be re-keyed: {:?}",
            snap.recording.danmaku_sessions.iter().map(|d| d.room_id).collect::<Vec<_>>()
        );
        assert!(snap.recording.danmaku_sessions.iter().any(|d| d.id == "legacy-danmaku"));
        assert!(
            snap.room_cache.iter().all(|(id, info)| *id == REAL_ROOM && info.room_id == REAL_ROOM),
            "room cache must be keyed/re-keyed by the canonical id: {:?}",
            snap.room_cache.iter().map(|(id, info)| (*id, info.room_id)).collect::<Vec<_>>()
        );
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(dir));
        assert_eq!(mirror.len(), 1, "{mirror:?}");
        assert_eq!(mirror[0].room_id, REAL_ROOM, "mirror row must be re-keyed");
        let persisted = recording::RecordingStore::load(dir, recording::EngineKind::Ffmpeg)
            .unwrap()
            .store;
        assert!(persisted.rooms.iter().any(|r| r.room_id == REAL_ROOM));
        assert!(persisted.rooms.iter().all(|r| r.room_id != SHORT_ROOM));
        assert!(persisted.sessions.iter().all(|s| s.room_id == REAL_ROOM));
        assert!(persisted.attempts.iter().all(|a| a.room_id == REAL_ROOM));
        assert!(persisted.danmaku_sessions.iter().all(|d| d.room_id == REAL_ROOM));
    }

    #[test]
    fn adding_a_short_room_id_stores_and_reuses_the_canonical_room() {
        let (b, dir) = backend();
        install_short_room_seam(&b);
        let added = b.add_room(&SHORT_ROOM.to_string(), true).unwrap();
        assert_eq!(added.room_id, REAL_ROOM, "add must resolve the short id");
        assert!(added.auto_record);
        {
            let mirror = lock(&b.inner.ffmpeg_rooms);
            assert_eq!(mirror.len(), 1);
            assert_eq!(mirror[0].room_id, REAL_ROOM);
        }
        let snap = b.snapshot();
        assert!(snap.recording.rooms.iter().any(|r| r.room_id == REAL_ROOM && r.auto_record));
        assert!(snap.recording.rooms.iter().all(|r| r.room_id != SHORT_ROOM));
        assert!(
            snap.room_cache.iter().any(|(id, info)| *id == REAL_ROOM && info.room_id == REAL_ROOM)
        );
        assert!(snap.room_cache.iter().all(|(id, _)| *id != SHORT_ROOM));
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert_eq!(mirror.len(), 1);
        assert_eq!(mirror[0].room_id, REAL_ROOM);
        assert!(mirror[0].auto_record);

        // Adding again via the short id finds and reuses the canonical room.
        let again = b.add_room(&SHORT_ROOM.to_string(), true).unwrap();
        assert_eq!(again.room_id, REAL_ROOM);
        assert_eq!(lock(&b.inner.ffmpeg_rooms).len(), 1);
        assert_eq!(b.snapshot().recording.rooms.len(), 1);
        assert_eq!(
            b.add_room(&REAL_ROOM.to_string(), true).unwrap().room_id,
            REAL_ROOM
        );
        assert_eq!(b.snapshot().recording.rooms.len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_short_id_room_is_rekeyed_on_poll_across_mirror_store_sessions_attempts_and_danmaku() {
        let dir = std::env::temp_dir().join(format!("blt-rekey-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_legacy_short_room(&dir, false);
        let b = open_legacy_backend(&dir);
        install_short_room_seam(&b);
        lock(&b.inner.recorder).cached.running = true;
        b.ffmpeg_tick().unwrap();
        assert_rekeyed_everywhere(&b, &dir);
        assert!(b.snapshot().recording.rooms.iter().all(|r| !r.auto_record));
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&SHORT_ROOM));
        assert!(!lock(&b.inner.ffmpeg_active).contains_key(&REAL_ROOM));
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adding_a_short_id_rekeys_an_existing_legacy_room_and_reuses_it() {
        let dir = std::env::temp_dir().join(format!("blt-rekey-add-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_legacy_short_room(&dir, false);
        let b = open_legacy_backend(&dir);
        install_short_room_seam(&b);
        let added = b.add_room(&SHORT_ROOM.to_string(), true).unwrap();
        assert_eq!(added.room_id, REAL_ROOM);
        assert!(added.auto_record);
        assert_rekeyed_everywhere(&b, &dir);
        assert!(b.snapshot().recording.rooms.iter().all(|r| r.auto_record));
        let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
        assert_eq!(mirror.len(), 1);
        assert!(mirror[0].auto_record);
        // Re-adding via the short id keeps reusing the canonical room.
        assert_eq!(b.add_room(&SHORT_ROOM.to_string(), true).unwrap().room_id, REAL_ROOM);
        assert_eq!(lock(&b.inner.ffmpeg_rooms).len(), 1);
        assert_eq!(b.snapshot().recording.rooms.len(), 1);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_rekey_defers_while_a_start_reservation_owns_the_short_id() {
        let dir = std::env::temp_dir().join(format!("blt-rekey-defer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_legacy_short_room(&dir, false);
        let b = open_legacy_backend(&dir);
        install_short_room_seam(&b);
        lock(&b.inner.recorder).cached.running = true;
        let reservation = b.begin_start(SHORT_ROOM, false).unwrap();
        b.ffmpeg_tick().unwrap();
        {
            // Deferred: nothing was re-keyed and the observation stays under
            // the stored short id.
            let snap = b.snapshot();
            assert!(snap.recording.rooms.iter().any(|r| r.room_id == SHORT_ROOM));
            assert!(snap.recording.rooms.iter().all(|r| r.room_id != REAL_ROOM));
            assert!(snap.recording.sessions.iter().all(|s| s.room_id == SHORT_ROOM));
            assert!(snap.room_cache.iter().all(|(id, _)| *id == SHORT_ROOM));
            let mirror: Vec<FfmpegManagedRoom> = read_json_or_default(&ffmpeg_rooms_path(&dir));
            assert_eq!(mirror.iter().map(|r| r.room_id).collect::<Vec<_>>(), vec![SHORT_ROOM]);
        }
        drop(reservation);
        lock(&b.inner.room_last_poll).clear();
        b.ffmpeg_tick().unwrap();
        assert_rekeyed_everywhere(&b, &dir);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_room_rekeys_a_legacy_short_id_room() {
        let dir = std::env::temp_dir().join(format!("blt-rekey-refresh-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        write_legacy_short_room(&dir, false);
        let b = open_legacy_backend(&dir);
        install_short_room_seam(&b);
        b.refresh_room(SHORT_ROOM).unwrap();
        assert_rekeyed_everywhere(&b, &dir);
        b.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
