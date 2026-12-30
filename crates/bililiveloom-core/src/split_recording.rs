//! Runtime around [`crate::flv_split`]: a pipe-reader thread, a bounded
//! event-pump thread that applies updates to the supervisor (store I/O never
//! runs on the pipe-reader thread), and for non-FLV containers a bounded remux
//! worker that publishes each closed intermediate part as the final container.
//!
//! Threading/backpressure contract:
//!
//! * Reader thread: parses the FLV pipe (`flv_split::run`), writes parts and
//!   forwards lifecycle events. `Opened` and `Closed` updates go through a
//!   bounded synchronous channel (capacity 64). For non-FLV FLV targets a
//!   closed part is queued to the remux worker through a bounded synchronous
//!   channel (capacity 2); when the queue is full the reader blocks, the OS
//!   pipe fills and the encoder is backpressured. Closed parts wait on disk,
//!   never in memory.
//! * Pump thread: owns the supervisor sink closure. Applies each update to the
//!   shared snapshot, then calls the sink inside `catch_unwind` so a supervisor
//!   panic cannot wedge the pipeline. The snapshot's `finished` flag is set
//!   only after the channel closes and every update has been applied.
//! * Remux worker: one FFmpeg copy remux per closed intermediate
//!   (`-map 0:v? -map 0:a? -c copy`), bounded stderr tail, timeout, write to a
//!   hidden temp file inside the private session directory, then no-clobber
//!   publish. The intermediate is removed after publishing the final part.
//!   Failed and interrupted remux inputs are retained for recovery.
//! * Errors: a parser/disk error emits `Fatal` and ends the reader (dropping
//!   the pipe read end makes the encoder see EPIPE and exit). A remux failure is
//!   per-part: `Failed` is emitted, the recording continues.

use crate::ffmpeg_recorder::OutputContainer;
use crate::flv_split::{self, ClosedPart, SplitObserver, SplitPlan, SplitPolicy, SplitSummary};
use chrono::{DateTime, Utc};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Bound of the reader/remux → pump update channel.
pub const UPDATE_CHANNEL_CAPACITY: usize = 64;
/// Bound of the reader → remux worker queue (closed parts wait on disk).
pub const REMUX_QUEUE_CAPACITY: usize = 2;
/// Maximum time one intermediate part remux may take.
pub const REMUX_TIMEOUT: Duration = Duration::from_secs(120);
/// Bounded FFmpeg stderr tail kept for remux error messages.
const STDERR_TAIL_LIMIT: usize = 4096;

/// Update from the splitter pipeline to the supervisor. Event ids are derived
/// deterministically from the attempt and part path, so repeated application
/// is idempotent.
#[derive(Debug, Clone)]
pub enum SplitUpdate {
    /// A part's first media tag was written; create its video row/binding.
    /// `opened_at_unix_ms` is the wall time of the part's relative PTS 0
    /// (callback time minus the media offset), so it includes any pre-rolled
    /// audio before the first video keyframe.
    Opened {
        index: u32,
        final_path: PathBuf,
        opened_at_unix_ms: i64,
    },
    /// The part is final: FLV target already on disk, or remux published.
    Closed {
        index: u32,
        final_path: PathBuf,
        size_bytes: u64,
        /// FLV bytes of the closed part (the threshold is measured on these,
        /// before any container remux for non-FLV targets).
        flv_bytes: u64,
        duration_ms: u64,
        partial: bool,
    },
    /// The remux of a non-FLV part failed (no final file was published).
    Failed {
        index: u32,
        final_path: PathBuf,
        reason: String,
    },
    /// Reader/pump could not continue (malformed stream or disk error).
    Fatal { error: String },
}

/// Outcome of one part in the shared snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitPartOutcome {
    Open,
    Closed {
        size_bytes: u64,
        flv_bytes: u64,
        duration_ms: u64,
        partial: bool,
    },
    Failed {
        reason: String,
    },
}

impl SplitPartOutcome {
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed { .. })
    }
}

/// Snapshot of one split part as applied to the supervisor.
#[derive(Debug, Clone)]
pub struct SplitPartSnapshot {
    pub index: u32,
    pub final_path: PathBuf,
    pub opened_at: DateTime<Utc>,
    pub outcome: SplitPartOutcome,
}

/// Snapshot of the whole splitter runtime. The supervisor turns non-Failed
/// parts into per-part observations (open and closed) so ticks/reaps see the
/// same parts the update pump applied.
#[derive(Debug, Clone, Default)]
pub struct SplitSnapshot {
    pub parts: Vec<SplitPartSnapshot>,
    /// Sum of accepted final sizes of closed parts.
    pub closed_bytes: u64,
    /// Fatal parser/disk error reported by the reader or pump.
    pub fatal_error: Option<String>,
    /// True only after the pump applied the last update.
    pub finished: bool,
    /// Number of updates applied by the pump (diagnostics).
    pub updates_applied: u64,
}

impl SplitSnapshot {
    pub fn part(&self, index: u32) -> Option<&SplitPartSnapshot> {
        self.parts.iter().find(|part| part.index == index)
    }
}

struct SplitShared {
    snapshot: Mutex<SplitSnapshot>,
    finished: AtomicBool,
    /// FLV bytes of the part currently being written; updated by the reader.
    current_part_bytes: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Cheap cloneable handle to the shared snapshot. The supervisor stores it in
/// `PartContext`/`FfmpegActive` for tick/reap observation and bounded waits.
#[derive(Clone)]
pub struct SplitSnapshotHandle {
    shared: Arc<SplitShared>,
}

impl SplitSnapshotHandle {
    pub fn snapshot(&self) -> SplitSnapshot {
        lock(&self.shared.snapshot).clone()
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::SeqCst)
    }

    /// Block until the pump applied the last update, or `timeout` elapses.
    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            if self.is_finished() {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn fatal_error(&self) -> Option<String> {
        lock(&self.shared.snapshot).fatal_error.clone()
    }

    /// Bytes of accepted closed parts plus the part currently being written.
    pub fn live_bytes(&self) -> u64 {
        let closed = lock(&self.shared.snapshot).closed_bytes;
        closed.saturating_add(self.shared.current_part_bytes.load(Ordering::Relaxed))
    }
}

/// How the splitter runtime is configured.
#[derive(Debug, Clone)]
pub struct SplitConfig {
    pub plan: SplitPlan,
    pub policy: SplitPolicy,
    /// Optional media-time limit in addition to the byte limit.
    pub segment_duration: Option<Duration>,
}

/// Running splitter pipeline (reader + pump + optional remux worker).
/// Dropping the handle joins the threads once the pipeline finished; an
/// unfinished pipeline is detached (the child must have been killed so the
/// reader reaches EOF).
pub struct SplitRecording {
    shared: Arc<SplitShared>,
    cut_request: Arc<flv_split::CutRequest>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl SplitRecording {
    /// Start the pipeline over `input` (the recorder's stdout pipe). `sink` is
    /// called on the pump thread for each update; it must not panic, but a
    /// panic is caught and recorded in the snapshot. The caller must have
    /// created `plan.intermediate_dir` for non-FLV plans; this function creates
    /// it.
    pub fn start<R: Read + Send + 'static>(
        input: R,
        config: SplitConfig,
        ffmpeg: PathBuf,
        make_sink: impl FnOnce(SplitSnapshotHandle) -> Box<dyn FnMut(SplitUpdate) + Send>,
    ) -> Result<Self, String> {
        let SplitConfig { plan, policy, segment_duration } = config;
        plan.validate()?;
        if policy.target_bytes == 0 {
            return Err("按大小分段的阈值必须大于 0 字节".into());
        }
        if segment_duration.is_some_and(|duration| duration.is_zero()) {
            return Err("按时间分段的阈值必须大于 0".into());
        }
        let non_flv = plan.container != OutputContainer::Flv;
        if non_flv {
            std::fs::create_dir_all(&plan.intermediate_dir).map_err(|err| {
                format!(
                    "无法创建分段中间目录 {}：{err}",
                    plan.intermediate_dir.display()
                )
            })?;
        }
        let (update_tx, update_rx) = sync_channel::<SplitUpdate>(UPDATE_CHANNEL_CAPACITY);
        let (remux_tx, remux_rx) = sync_channel::<RemuxJob>(REMUX_QUEUE_CAPACITY);
        let shared = Arc::new(SplitShared {
            snapshot: Mutex::new(SplitSnapshot::default()),
            finished: AtomicBool::new(false),
            current_part_bytes: AtomicU64::new(0),
        });
        // The supervisor sink is built with a snapshot handle so it can read a
        // part's open wall time while applying that part's close. It runs only
        // on the pump thread.
        let sink = make_sink(SplitSnapshotHandle {
            shared: shared.clone(),
        });
        let mut threads: Vec<JoinHandle<()>> = Vec::new();

        // Pump thread: applies updates to the snapshot, then to the supervisor.
        {
            let shared = shared.clone();
            let pump = thread::Builder::new()
                .name("blt-split-pump".into())
                .spawn(move || pump_loop(update_rx, sink, shared))
                .map_err(|err| format!("无法启动分段事件线程：{err}"))?;
            threads.push(pump);
        }

        // Remux worker (non-FLV targets only).
        if non_flv {
            let worker = RemuxWorker {
                ffmpeg,
                update_tx: update_tx.clone(),
                intermediate_dir: plan.intermediate_dir.clone(),
                container: plan.container,
                shared: shared.clone(),
            };
            let remux = thread::Builder::new()
                .name("blt-split-remux".into())
                .spawn(move || worker.run(remux_rx))
                .map_err(|err| format!("无法启动分段转封装线程：{err}"))?;
            threads.push(remux);
        } else {
            drop(remux_rx);
        }

        let cut_request = Arc::new(flv_split::CutRequest::new());
        // Reader thread: parses the FLV pipe and forwards events. It is the
        // only thread that reads the pipe; it never touches the store.
        {
            let shared = shared.clone();
            let reader_update = update_tx.clone();
            let reader_remux = if non_flv { Some(remux_tx) } else { None };
            let reader_plan = plan.clone();
            let reader_cut = cut_request.clone();
            let reader = thread::Builder::new()
                .name("blt-split-reader".into())
                .spawn(move || {
                    let mut input = input;
                    let mut forwarder = Forwarder {
                        update_tx: reader_update,
                        remux_tx: reader_remux,
                        shared: shared.clone(),
                        failed: None,
                    };
                    let summary = flv_split::run_with_controls(
                        &mut input,
                        &reader_plan,
                        policy,
                        segment_duration,
                        Some(&reader_cut),
                        &mut forwarder,
                    );
                    forwarder.finish(summary);
                    shared.current_part_bytes.store(0, Ordering::Relaxed);
                })
                .map_err(|err| format!("无法启动分段读取线程：{err}"))?;
            threads.push(reader);
        }
        // Only the threads keep senders now: when the reader and remux worker
        // finish, the pump drains the channel and marks the snapshot finished.
        drop(update_tx);

        Ok(Self {
            shared,
            cut_request,
            threads: Mutex::new(threads),
        })
    }

    pub fn snapshot_handle(&self) -> SplitSnapshotHandle {
        SplitSnapshotHandle {
            shared: self.shared.clone(),
        }
    }

    /// Queue a cut at the next safe media boundary. Pending requests coalesce.
    pub fn request_cut(&self) -> bool {
        self.cut_request.request()
    }

    pub fn snapshot(&self) -> SplitSnapshot {
        lock(&self.shared.snapshot).clone()
    }

    pub fn is_finished(&self) -> bool {
        self.shared.finished.load(Ordering::SeqCst)
    }

    pub fn wait_finished(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        loop {
            if self.is_finished() {
                return true;
            }
            if started.elapsed() >= timeout {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn fatal_error(&self) -> Option<String> {
        lock(&self.shared.snapshot).fatal_error.clone()
    }

    pub fn live_bytes(&self) -> u64 {
        let closed = lock(&self.shared.snapshot).closed_bytes;
        closed.saturating_add(self.shared.current_part_bytes.load(Ordering::Relaxed))
    }
}

impl Drop for SplitRecording {
    fn drop(&mut self) {
        // Only join when the pipeline finished on its own; otherwise the
        // reader may be blocked on the pipe/remux queue (for example after a
        // stop_incomplete timeout) and joining would block the caller forever.
        if !self.shared.finished.load(Ordering::SeqCst) {
            return;
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = lock(&self.threads);
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

struct Forwarder {
    update_tx: SyncSender<SplitUpdate>,
    remux_tx: Option<SyncSender<RemuxJob>>,
    shared: Arc<SplitShared>,
    failed: Option<String>,
}

impl Forwarder {
    fn send(&mut self, update: SplitUpdate) -> Result<(), String> {
        match self.update_tx.send(update) {
            Ok(()) => Ok(()),
            Err(_) => {
                let message = "分段事件处理线程已停止，无法继续分段".to_string();
                self.failed = Some(message.clone());
                Err(message)
            }
        }
    }

    fn finish(&mut self, summary: SplitSummary) {
        if let Some(error) = summary.error {
            let message = self
                .failed
                .take()
                .unwrap_or_else(|| format!("FLV 分段失败：{error}"));
            let _ = self.update_tx.send(SplitUpdate::Fatal { error: message });
        }
    }
}

impl SplitObserver for Forwarder {
    fn part_opened(
        &mut self,
        index: u32,
        final_path: &Path,
        media_start_unix_ms: i64,
    ) -> Result<(), String> {
        self.send(SplitUpdate::Opened {
            index,
            final_path: final_path.to_path_buf(),
            opened_at_unix_ms: media_start_unix_ms,
        })
    }

    fn part_progress(&mut self, _index: u32, bytes: u64) {
        self.shared.current_part_bytes.store(bytes, Ordering::Relaxed);
    }

    fn part_closed(&mut self, closed: &ClosedPart) -> Result<(), String> {
        self.shared.current_part_bytes.store(0, Ordering::Relaxed);
        if closed.final_path == closed.flv_path {
            // FLV target: the closed part file is already final.
            return self.send(SplitUpdate::Closed {
                index: closed.index,
                final_path: closed.final_path.clone(),
                size_bytes: closed.flv_bytes,
                flv_bytes: closed.flv_bytes,
                duration_ms: closed.duration_ms,
                partial: closed.partial,
            });
        }
        let Some(remux_tx) = self.remux_tx.as_ref() else {
            let message = "非 FLV 分段缺少转封装线程".to_string();
            self.failed = Some(message.clone());
            return Err(message);
        };
        remux_tx
            .send(RemuxJob {
                index: closed.index,
                final_path: closed.final_path.clone(),
                intermediate_path: closed.flv_path.clone(),
                flv_bytes: closed.flv_bytes,
                duration_ms: closed.duration_ms,
                partial: closed.partial,
            })
            .map_err(|_| {
                let message = "分段转封装线程已停止".to_string();
                self.failed = Some(message.clone());
                message
            })
    }
}

#[derive(Debug)]
struct RemuxJob {
    index: u32,
    final_path: PathBuf,
    intermediate_path: PathBuf,
    flv_bytes: u64,
    duration_ms: u64,
    partial: bool,
}

struct RemuxWorker {
    ffmpeg: PathBuf,
    update_tx: SyncSender<SplitUpdate>,
    intermediate_dir: PathBuf,
    container: OutputContainer,
    shared: Arc<SplitShared>,
}

impl RemuxWorker {
    fn run(self, rx: Receiver<RemuxJob>) {
        while let Ok(job) = rx.recv() {
            let result = remux_part(
                &self.ffmpeg,
                &job.intermediate_path,
                &job.final_path,
                &self.intermediate_dir,
                self.container,
            );
            let update = match result {
                Ok(size) => {
                    let _ = std::fs::remove_file(&job.intermediate_path);
                    SplitUpdate::Closed {
                        index: job.index,
                        final_path: job.final_path,
                        size_bytes: size,
                        flv_bytes: job.flv_bytes,
                        duration_ms: job.duration_ms,
                        partial: job.partial,
                    }
                }
                Err(reason) => SplitUpdate::Failed {
                    index: job.index,
                    final_path: job.final_path,
                    reason: format!("{reason}；原始分段保留在 {}", job.intermediate_path.display()),
                },
            };
            if self.update_tx.send(update).is_err() {
                // Pump gone: keep draining so the reader cannot deadlock on a
                // full remux queue, but there is nowhere to report anymore.
                continue;
            }
        }
        self.shared.current_part_bytes.store(0, Ordering::Relaxed);
        if std::fs::remove_dir(&self.intermediate_dir).is_ok()
            && let Some(parent) = self.intermediate_dir.parent()
        {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn apply_update(shared: &SplitShared, update: &SplitUpdate) {
    let mut snapshot = lock(&shared.snapshot);
    match update {
        SplitUpdate::Opened {
            index,
            final_path,
            opened_at_unix_ms,
        } => {
            if snapshot.part(*index).is_none() {
                let opened_at = DateTime::<Utc>::from_timestamp_millis(*opened_at_unix_ms)
                    .unwrap_or_else(Utc::now);
                snapshot.parts.push(SplitPartSnapshot {
                    index: *index,
                    final_path: final_path.clone(),
                    opened_at,
                    outcome: SplitPartOutcome::Open,
                });
            }
        }
        SplitUpdate::Closed {
            index,
            final_path,
            size_bytes,
            flv_bytes,
            duration_ms,
            partial,
        } => {
            let was_closed = snapshot.part(*index).is_some_and(|part| part.outcome.is_closed());
            if let Some(part) = snapshot.parts.iter_mut().find(|part| part.index == *index) {
                part.outcome = SplitPartOutcome::Closed {
                    size_bytes: *size_bytes,
                    flv_bytes: *flv_bytes,
                    duration_ms: *duration_ms,
                    partial: *partial,
                };
            } else {
                let opened_at = Utc::now();
                snapshot.parts.push(SplitPartSnapshot {
                    index: *index,
                    final_path: final_path.clone(),
                    opened_at,
                    outcome: SplitPartOutcome::Closed {
                        size_bytes: *size_bytes,
                        flv_bytes: *flv_bytes,
                        duration_ms: *duration_ms,
                        partial: *partial,
                    },
                });
            }
            if !was_closed {
                snapshot.closed_bytes = snapshot.closed_bytes.saturating_add(*size_bytes);
            }
        }
        SplitUpdate::Failed {
            index,
            final_path,
            reason,
        } => {
            if let Some(part) = snapshot.parts.iter_mut().find(|part| part.index == *index) {
                part.outcome = SplitPartOutcome::Failed {
                    reason: reason.clone(),
                };
            } else {
                snapshot.parts.push(SplitPartSnapshot {
                    index: *index,
                    final_path: final_path.clone(),
                    opened_at: Utc::now(),
                    outcome: SplitPartOutcome::Failed {
                        reason: reason.clone(),
                    },
                });
            }
        }
        SplitUpdate::Fatal { error } => {
            if snapshot.fatal_error.is_none() {
                snapshot.fatal_error = Some(error.clone());
            }
        }
    }
    snapshot.updates_applied = snapshot.updates_applied.saturating_add(1);
}

fn pump_loop(
    rx: Receiver<SplitUpdate>,
    mut sink: Box<dyn FnMut(SplitUpdate) + Send>,
    shared: Arc<SplitShared>,
) {
    while let Ok(update) = rx.recv() {
        apply_update(&shared, &update);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(update)));
        if let Err(payload) = result {
            let detail = payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_string())
                .or_else(|| payload.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "未知错误".into());
            let mut snapshot = lock(&shared.snapshot);
            if snapshot.fatal_error.is_none() {
                snapshot.fatal_error = Some(format!("分段事件处理异常：{detail}"));
            }
        }
    }
    {
        let mut snapshot = lock(&shared.snapshot);
        snapshot.finished = true;
    }
    shared.finished.store(true, Ordering::SeqCst);
}

/// Remux one intermediate FLV part into the final container. Returns the final
/// file size. The final file is published only when it does not already exist.
pub(crate) fn remux_part(
    ffmpeg: &Path,
    source: &Path,
    final_path: &Path,
    temp_dir: &Path,
    container: OutputContainer,
) -> Result<u64, String> {
    let file_name = final_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "part".into());
    // Keep an interrupted remux's temporary output beside its input in the
    // private session directory, away from the visible recording files.
    let temp_path = temp_dir.join(format!(
        ".{file_name}.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    let mut args: Vec<OsString> = Vec::new();
    for arg in [
        "-hide_banner",
        "-nostdin",
        "-y",
        "-v",
        "error",
        "-i",
    ] {
        args.push(OsString::from(arg));
    }
    args.push(source.as_os_str().to_os_string());
    for arg in ["-map", "0:v?", "-map", "0:a?", "-c", "copy"] {
        args.push(OsString::from(arg));
    }
    if container == OutputContainer::Mp4 {
        args.push(OsString::from("-movflags"));
        args.push(OsString::from("+faststart"));
    }
    args.push(OsString::from("-f"));
    args.push(OsString::from(container.muxer()));
    args.push(temp_path.as_os_str().to_os_string());

    let outcome = run_remux(ffmpeg, &args);
    if let Err(err) = outcome {
        let _ = std::fs::remove_file(&temp_path);
        return Err(err);
    }
    let size = match std::fs::metadata(&temp_path) {
        Ok(meta) if meta.is_file() => meta.len(),
        Ok(_) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!(
                "FFmpeg 分段转封装输出不是文件：{}",
                temp_path.display()
            ));
        }
        Err(err) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!("FFmpeg 分段转封装输出缺失：{err}"));
        }
    };
    if size == 0 {
        let _ = std::fs::remove_file(&temp_path);
        return Err("FFmpeg 分段转封装输出为空".into());
    }
    if final_path.exists() {
        let _ = std::fs::remove_file(&temp_path);
        return Err(format!(
            "目标分段文件已存在，未覆盖：{}",
            final_path.display()
        ));
    }
    crate::backend::move_no_replace(&temp_path, final_path).map_err(|err| {
        let _ = std::fs::remove_file(&temp_path);
        format!("发布分段文件失败：{err}")
    })?;
    Ok(size)
}

/// Run the remux FFmpeg with a hard timeout and a bounded stderr tail.
fn run_remux(binary: &Path, args: &[OsString]) -> Result<(), String> {
    let mut child = Command::new(binary)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("无法启动 FFmpeg 分段转封装：{err}"))?;
    let stderr = child.stderr.take();
    let tail_reader = thread::Builder::new()
        .name("blt-split-remux-err".into())
        .spawn(move || -> String {
            let mut tail: Vec<u8> = Vec::new();
            if let Some(mut stream) = stderr {
                let mut buffer = [0u8; 4096];
                loop {
                    match stream.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(count) => {
                            tail.extend_from_slice(&buffer[..count]);
                            if tail.len() > STDERR_TAIL_LIMIT {
                                let cut = tail.len() - STDERR_TAIL_LIMIT;
                                tail.drain(..cut);
                            }
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            String::from_utf8_lossy(&tail).trim().to_string()
        })
        .unwrap_or_else(|_| {
            // If the reader thread cannot start, stderr is left unread; the
            // child then sees a closed read end only after buffer exhaustion.
            thread::spawn(|| String::new())
        });
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= REMUX_TIMEOUT {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = tail_reader.join();
                return Err(format!("等待 FFmpeg 分段转封装失败：{err}"));
            }
        }
    };
    let tail = tail_reader.join().unwrap_or_default();
    if timed_out {
        return Err(format!(
            "FFmpeg 分段转封装超时（{} 秒）{}",
            REMUX_TIMEOUT.as_secs(),
            if tail.is_empty() { String::new() } else { format!("：{tail}") }
        ));
    }
    match status {
        Some(status) if status.success() => Ok(()),
        Some(status) => Err(format!(
            "FFmpeg 分段转封装失败（退出码 {:?}）：{tail}",
            status.code()
        )),
        None => Err("FFmpeg 分段转封装被终止".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-split-rec-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A tiny FLV: AVC + AAC config, keyframe, inter, then EOF.
    fn tiny_flv() -> Vec<u8> {
        fn tag(tag_type: u8, timestamp: u32, payload: &[u8]) -> Vec<u8> {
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
        let mut out = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
        out.extend(tag(9, 0, &[0x17, 0x00, 0x00, 0x00, 0x00, 0x01, 0x42, 0x00, 0x1E, 0xFF]));
        out.extend(tag(8, 0, &[0xAF, 0x00, 0x12, 0x10]));
        out.extend(tag(9, 1000, &[0x17, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x65, 0x88]));
        out.extend(tag(9, 1040, &[0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x41, 0x01]));
        out.extend(tag(8, 1023, &[0xAF, 0x01, 0x01, 0x02, 0x03]));
        out
    }

    #[test]
    fn flv_pipeline_applies_open_and_close_in_order_and_finishes() {
        let dir = temp_dir("flv");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let (tx, rx) = channel::<SplitUpdate>();
        let recording = SplitRecording::start(
            std::io::Cursor::new(tiny_flv()),
            SplitConfig {
                plan: plan.clone(),
                policy: SplitPolicy::new(64 * 1024).unwrap(),
                segment_duration: None,
            },
            PathBuf::from("ffmpeg-not-used"),
            move |_handle| {
                Box::new(move |update: SplitUpdate| {
                    tx.send(update).unwrap();
                })
            },
        )
        .unwrap();
        assert!(recording.wait_finished(Duration::from_secs(10)));
        let updates: Vec<SplitUpdate> = rx.try_iter().collect();
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert!(matches!(&updates[0], SplitUpdate::Opened { index: 0, final_path, .. } if *final_path == plan.final_path(0)));
        assert!(matches!(&updates[1], SplitUpdate::Closed { index: 0, size_bytes, .. } if *size_bytes == std::fs::metadata(plan.final_path(0)).unwrap().len()));
        let snapshot = recording.snapshot();
        assert!(snapshot.finished);
        assert_eq!(snapshot.parts.len(), 1);
        assert!(snapshot.parts[0].outcome.is_closed());
        assert!(snapshot.fatal_error.is_none());
        // Dropping the finished handle joins the threads and removes nothing.
        drop(recording);
        assert!(plan.final_path(0).exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fatal_parser_error_is_delivered_to_the_pump() {
        let dir = temp_dir("fatal");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let (tx, rx) = channel::<SplitUpdate>();
        let recording = SplitRecording::start(
            std::io::Cursor::new(b"not an flv stream".to_vec()),
            SplitConfig {
                plan,
                policy: SplitPolicy::new(1024).unwrap(),
                segment_duration: None,
            },
            PathBuf::from("ffmpeg-not-used"),
            move |_handle| {
                Box::new(move |update: SplitUpdate| {
                    let _ = tx.send(update);
                })
            },
        )
        .unwrap();
        assert!(recording.wait_finished(Duration::from_secs(10)));
        let updates: Vec<SplitUpdate> = rx.try_iter().collect();
        assert!(updates.iter().any(|update| matches!(update, SplitUpdate::Fatal { .. })), "{updates:?}");
        let snapshot = recording.snapshot();
        assert!(snapshot.fatal_error.is_some());
        assert!(snapshot.finished);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panicking_sink_is_contained_and_the_snapshot_still_finishes() {
        let dir = temp_dir("panic");
        let plan = SplitPlan::new(dir.join("show.flv"), OutputContainer::Flv, dir.join("unused"));
        let recording = SplitRecording::start(
            std::io::Cursor::new(tiny_flv()),
            SplitConfig {
                plan: plan.clone(),
                policy: SplitPolicy::new(64 * 1024).unwrap(),
                segment_duration: None,
            },
            PathBuf::from("ffmpeg-not-used"),
            move |_handle| Box::new(|_update: SplitUpdate| panic!("sink exploded")),
        )
        .unwrap();
        assert!(recording.wait_finished(Duration::from_secs(10)));
        let snapshot = recording.snapshot();
        assert!(snapshot.finished);
        assert!(snapshot
            .fatal_error
            .as_deref()
            .is_some_and(|error| error.contains("sink exploded")));
        drop(recording);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn remux_failure_is_reported_per_part_and_intermediate_is_preserved() {
        let dir = temp_dir("remuxfail");
        let hidden = dir.join(".loom-split").join("session");
        let plan = SplitPlan::new(dir.join("show.mp4"), OutputContainer::Mp4, hidden.clone());
        let (tx, rx) = channel::<SplitUpdate>();
        // A non-existent ffmpeg binary makes the per-part remux fail.
        let recording = SplitRecording::start(
            std::io::Cursor::new(tiny_flv()),
            SplitConfig {
                plan: plan.clone(),
                policy: SplitPolicy::new(64 * 1024).unwrap(),
                segment_duration: None,
            },
            PathBuf::from("definitely-missing-ffmpeg-binary"),
            move |_handle| {
                Box::new(move |update: SplitUpdate| {
                    let _ = tx.send(update);
                })
            },
        )
        .unwrap();
        assert!(recording.wait_finished(Duration::from_secs(10)));
        let updates: Vec<SplitUpdate> = rx.try_iter().collect();
        assert!(updates.iter().any(|update| matches!(update, SplitUpdate::Opened { index: 0, .. })), "{updates:?}");
        assert!(updates.iter().any(|update| matches!(update, SplitUpdate::Failed { index: 0, reason, .. } if reason.contains("无法启动"))), "{updates:?}");
        assert!(!updates.iter().any(|update| matches!(update, SplitUpdate::Closed { .. })));
        let snapshot = recording.snapshot();
        assert!(matches!(snapshot.parts[0].outcome, SplitPartOutcome::Failed { .. }));
        assert!(!plan.final_path(0).exists());
        let intermediate = std::fs::read(plan.work_path(0)).unwrap();
        assert!(intermediate.starts_with(b"FLV") && intermediate.len() > 13);
        drop(recording);
        std::fs::remove_dir_all(&dir).ok();
    }
}
