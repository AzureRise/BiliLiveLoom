// BiliLiveLoom danmaku engine — independent implementation.
//
// The session actor/coordinator, segment XML lifecycle, bounded pre-open buffer,
// dedup guards and stats follow docs/phase0-danmaku-binding.md §3-§5 and the
// lead decisions in §10 (R3, R4, R5, R6, R7, R9, R11, R13, R15). This file is
// part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Deterministic, session-scoped segment XML coordinator/writer.
//!
//! [`DanmakuSegmentCoordinator`] is the crate-side state machine that a
//! supervisor and transport can drive, normally through
//! [`crate::DanmakuSegmentActor`]. It owns:
//!
//! * one bounded FIFO of accepted events while no segment target exists;
//! * at most one current target segment (the newest opened, still-open
//!   segment); older open segments are draining and can still be accepted or
//!   rejected independently. At most `max_open_segments` writers may be open,
//!   and new opens are refused while `max_pending_records` terminal records
//!   are undrained;
//! * one streaming temp XML writer per media-bearing open segment
//!   (`<final-dir>/.loom-danmaku/<binding_id>.xml.tmp`);
//! * dedup (business-id duplicate suppression within an epoch and a bounded
//!   fingerprint replay guard across reconnect epochs; fingerprint replay is
//!   skipped when the event has no server timestamp);
//! * per-session/per-kind/UID/raw/drop counters;
//! * a deterministic, exactly-once queue of terminal [`SegmentXmlRecord`]s
//!   (`Sealed` or `Failed`) that the backend drains with
//!   [`DanmakuSegmentCoordinator::drain_records`]. `accept_segment`,
//!   `reject_segment*` and `session_end` return only their `Result`/summary and
//!   never a terminal record; `record_for` is an inspection accessor.
//!
//! It performs **no network I/O**, reads **no clock** and does not persist
//! anything. Every method takes `&self` and serializes through an internal
//! mutex. That mutex is **not an ordered ingress**: concurrent calls are
//! ordered by lock acquisition, not engine order, and the caller holds the lock
//! across the temp-file I/O of that call. For transport/supervisor wiring use
//! [`crate::DanmakuSegmentActor`] (one queue, one thread, snapshots served as
//! commands) or drive the coordinator from a single dispatcher. The actor still
//! relies on the backend dispatcher to order transport events against
//! supervisor Open/Close commands. All timing is supplied by the caller:
//!
//! * `DanmakuEvent::recv_tick_ms` is the host monotonic receive tick stamped by
//!   the transport;
//! * `SegmentOpen::opened_tick_ms` is the segment anchor and
//!   `SegmentOpen::opened_unix_ms` becomes the root `recording_start_time_ms`;
//! * `tick(now_tick_ms)` (and every `on_event` / accept / reject) drives the
//!   1 s/64-row flush timer and the ~10 s `sync_data` timer;
//! * [`DanmakuSegmentCoordinator::accept_segment`] (with the mandatory
//!   [`SegmentMediaProbe`]), `reject_segment*` and `session_end` receive the
//!   closing tick.
//!
//! # Assignment rule
//!
//! Call order is authoritative (phase-0 §3.3): an event is assigned to the
//! segment that is the current target when `on_event` runs, not by comparing
//! its receive tick with open ticks. The tick is used only to compute
//! `p0 = max(0, recv_tick - opened_tick)`. Events processed while no target
//! exists are appended to the bounded buffer and are drained FIFO into the next
//! opened segment, including into a segment that is known to be empty (their
//! rows are then counted/discarded; they are never re-homed). With concurrent
//! callers "call order" means lock-acquisition order; use the actor/one
//! dispatcher when engine order matters.
//!
//! # No-orphan / no-clobber rules
//!
//! * A final `.xml` file is created only by
//!   [`DanmakuSegmentCoordinator::accept_segment`] when the open segment has
//!   media **and** the caller supplies [`SegmentMediaProbe::MediaPresent`]. The
//!   closing root is written, flushed and `sync_all`ed, then the complete temp
//!   file is no-clobber hard-linked to the final name and the temp name is
//!   removed. There is no implicit-media accept.
//! * [`recover_temp_xml`](crate::recover_temp_xml) handles crash leftovers; it
//!   is the only other path that can promote a temp file. Only its explicit
//!   `InterruptedAcceptedVideo` policy may publish a normal final, and it never
//!   overwrites an existing final. The diagnostic policy writes a `.failed[.N]`
//!   sibling instead.
//! * Every terminal segment enqueues exactly one record; async writer failures
//!   detected by `on_event`/`tick` are terminal immediately and delivered once
//!   through `drain_records`.
//! * Rejected/empty videos and session end remove their temp and never create a
//!   final XML. Writer/seal/collision failures retain the temp for diagnosis
//!   (record `temp_retained == true`) exactly as phase-0 §4.3 requires.
//!   `stats.temp_cleanup_failures` counts failed removal attempts.
//!
//! # Option freezing
//!
//! One immutable [`SessionCaptureOptions`] is passed to the coordinator. It
//! holds the content switches ([`DanmakuCaptureOptions`]) plus buffer, dedup,
//! timing, raw, open-writer and pending-record limits; [`XmlFlags`],
//! [`RawRetention`] and per-row filtering are all derived from that one value
//! for the whole session. Changing it after construction is impossible (it is
//! cloned into the coordinator; only a clone is returned by
//! [`DanmakuSegmentCoordinator::options`]).
//!
//! # Scope
//!
//! The live WebSocket transport/session actor and the backend store/persistence
//! are intentionally **not** wired here. The coordinator never closes the
//! WebSocket, allocates media ids or commits a store transaction.

use crate::config::DanmakuCaptureOptions;
use crate::event::{DEFAULT_RAW_MAX_BYTES, DanmakuEvent, RawRetention};
use crate::paths::comparison_key;
use crate::row::{XmlFlags, XmlHeader, XmlRow};
use crate::stats::{KindCounts, UniqueUidTracker};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

/// Directory (inside the final video's directory) that holds temp XML files.
/// Temp files never end in `.xml`.
pub const TEMP_XML_DIR_NAME: &str = ".loom-danmaku";
/// Default cap on buffered rows before the first/next segment opens (R5).
pub const DEFAULT_BUFFER_MAX_ROWS: usize = 8_192;
/// Default cap on encoded buffered row bytes (8 MiB, R5).
pub const DEFAULT_BUFFER_MAX_BYTES: u64 = 8 * 1024 * 1024;
/// Default cap on each dedup map (phase-0 §3.5).
pub const DEFAULT_DEDUP_MAX_ENTRIES: usize = 16_384;
/// Default reconnect replay-guard window in milliseconds (120 s).
pub const DEFAULT_REPLAY_WINDOW_MS: i64 = 120_000;
/// Default row-timer flush interval (R13).
pub const DEFAULT_FLUSH_INTERVAL_MS: u64 = 1_000;
/// Default row-count flush interval (R13).
pub const DEFAULT_FLUSH_ROW_LIMIT: u64 = 64;
/// Default `sync_data` interval while writing (R13).
pub const DEFAULT_SYNC_INTERVAL_MS: u64 = 10_000;
/// Default cap on simultaneously open/draining segment writers.
pub const DEFAULT_MAX_OPEN_SEGMENTS: usize = 64;
/// Default cap on undrained terminal records before new opens are refused.
/// Already-open segments may still terminate (adding at most
/// `max_open_segments` records), so the hard bound is the sum of both limits.
pub const DEFAULT_MAX_PENDING_RECORDS: usize = 1_024;

const MAX_BINDING_ID_BYTES: usize = 128;
const WRITE_BUFFER_CAPACITY: usize = 16 * 1024;
const CLOSING_ROOT: &[u8] = b"</i>\n";

/// Same-base XML path for a final video path (`foo_part001.mp4` →
/// `foo_part001.xml`, `foo.tar.flv` → `foo.tar.xml`, `foo` → `foo.xml`).
///
/// This is a pure path operation. The coordinator additionally rejects video
/// paths without a file name and video paths already ending in `.xml` (the
/// final video and XML would otherwise be the same path).
pub fn xml_path_for_video(video_path: &Path) -> PathBuf {
    video_path.with_extension("xml")
}

fn final_xml_path_for(video_path: &Path) -> Result<PathBuf, CoordinatorError> {
    let Some(file_name) = video_path.file_name() else {
        return Err(CoordinatorError::InvalidFinalVideoPath(
            video_path.to_path_buf(),
        ));
    };
    if file_name.is_empty() {
        return Err(CoordinatorError::InvalidFinalVideoPath(
            video_path.to_path_buf(),
        ));
    }
    if video_path
        .extension()
        .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("xml"))
    {
        return Err(CoordinatorError::InvalidFinalVideoPath(
            video_path.to_path_buf(),
        ));
    }
    let xml = xml_path_for_video(video_path);
    if xml == video_path {
        return Err(CoordinatorError::InvalidFinalVideoPath(
            video_path.to_path_buf(),
        ));
    }
    Ok(xml)
}

fn verify_binding_id(binding_id: &str) -> Result<(), CoordinatorError> {
    let valid = !binding_id.is_empty()
        && binding_id.len() <= MAX_BINDING_ID_BYTES
        && binding_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if valid {
        Ok(())
    } else {
        Err(CoordinatorError::InvalidBindingId(binding_id.to_owned()))
    }
}

/// Temp path for a binding: `<final-dir>/.loom-danmaku/<binding_id>.xml.tmp`.
///
/// Validates the binding id and the video file name/extension but performs no
/// filesystem access. The final directory must exist when
/// [`DanmakuSegmentCoordinator::open_segment`] runs.
pub fn temp_xml_path_for(
    final_video_path: &Path,
    binding_id: &str,
) -> Result<PathBuf, CoordinatorError> {
    verify_binding_id(binding_id)?;
    let _ = final_xml_path_for(final_video_path)?;
    let parent = final_video_path.parent().unwrap_or_else(|| Path::new(""));
    let temp_dir = if parent.as_os_str().is_empty() {
        PathBuf::from(TEMP_XML_DIR_NAME)
    } else {
        parent.join(TEMP_XML_DIR_NAME)
    };
    Ok(temp_dir.join(format!("{binding_id}.xml.tmp")))
}

/// Coordinator error for invalid usage or an unrecoverable path
/// problem. Writer/seal failures after a segment opened are reported as
/// terminal [`SegmentXmlRecord`]s (state `Failed`) instead.
#[derive(Debug)]
pub enum CoordinatorError {
    /// One or more immutable options are invalid.
    InvalidOptions(String),
    /// A binding id must be 1..=128 ASCII `[A-Za-z0-9_-]` characters and is
    /// used as the temp file stem.
    InvalidBindingId(String),
    /// A segment seq was opened twice in this session.
    DuplicateSegmentSeq(u64),
    /// A binding id was opened twice in this session.
    DuplicateBindingId(String),
    /// A session-wide ordinal was opened twice in this session.
    DuplicateOrdinal(u32),
    /// Two segments in this session target the same final XML path.
    DuplicateFinalXmlPath(PathBuf),
    /// A final video path has no file name or already ends in `.xml`.
    InvalidFinalVideoPath(PathBuf),
    /// The final video's parent directory does not exist.
    FinalVideoDirectoryMissing(PathBuf),
    /// A final XML already exists at open; it is never overwritten.
    FinalXmlExists(PathBuf),
    /// A temp XML already exists at open; fail closed rather than truncate it.
    TempXmlExists(PathBuf),
    /// `accept`/`reject` was called for a seq that was never opened.
    UnknownSegment(u64),
    /// `accept`/`reject` was called for a seq that is already terminal (sealed
    /// or failed). Terminal outcomes are delivered exactly once by
    /// [`DanmakuSegmentCoordinator::drain_records`]; `record_for` is an
    /// inspection accessor only.
    SegmentAlreadyClosed(u64),
    /// The open-segment/writer cap was reached. Close or reject an existing
    /// segment before opening another.
    TooManyOpenSegments {
        /// Maximum simultaneous open/draining segments.
        limit: usize,
    },
    /// Too many terminal records are waiting to be drained. The caller must
    /// call `drain_records` before opening more segments so terminal delivery
    /// can stay exactly-once and bounded.
    PendingRecordsNotDrained {
        /// Currently undrained terminal records.
        pending: usize,
        /// Configured cap.
        limit: usize,
    },
    /// The ordered actor thread that owns the coordinator has stopped.
    ActorStopped,
    /// The coordinator already reached [`DanmakuSegmentCoordinator::session_end`].
    SessionEnded,
    /// File-system I/O failed. `context` names the operation.
    Io {
        /// What failed (never includes file contents).
        context: &'static str,
        /// Underlying error.
        source: io::Error,
    },
}

impl fmt::Display for CoordinatorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidOptions(reason) => write!(f, "invalid danmaku coordinator options: {reason}"),
            Self::InvalidBindingId(id) => write!(
                f,
                "invalid danmaku binding id {id:?}: expected 1..=128 ASCII [A-Za-z0-9_-] characters"
            ),
            Self::DuplicateSegmentSeq(seq) => {
                write!(f, "segment seq {seq} was opened more than once")
            }
            Self::DuplicateBindingId(id) => {
                write!(f, "danmaku binding id {id:?} was opened more than once")
            }
            Self::DuplicateOrdinal(ordinal) => {
                write!(f, "segment ordinal {ordinal} was opened more than once in this session")
            }
            Self::DuplicateFinalXmlPath(path) => write!(
                f,
                "final XML path {} is already targeted by another segment in this session",
                path.display()
            ),
            Self::InvalidFinalVideoPath(path) => write!(
                f,
                "final video path {} has no usable file name or already ends in .xml",
                path.display()
            ),
            Self::FinalVideoDirectoryMissing(path) => write!(
                f,
                "the final video directory for {} does not exist",
                path.display()
            ),
            Self::FinalXmlExists(path) => {
                write!(f, "final XML already exists and will not be overwritten: {}", path.display())
            }
            Self::TempXmlExists(path) => {
                write!(f, "temp XML already exists and will not be truncated: {}", path.display())
            }
            Self::UnknownSegment(seq) => write!(f, "no segment was opened for seq {seq}"),
            Self::SegmentAlreadyClosed(seq) => {
                write!(f, "segment seq {seq} is already sealed or failed; drain its record instead")
            }
            Self::SessionEnded => f.write_str("the danmaku coordinator session has ended"),
            Self::TooManyOpenSegments { limit } => {
                write!(f, "too many open danmaku segments (limit {limit})")
            }
            Self::PendingRecordsNotDrained { pending, limit } => write!(
                f,
                "{pending} undrained terminal danmaku records exceed the open-gate limit {limit}; drain records first"
            ),
            Self::ActorStopped => f.write_str("the danmaku segment actor has stopped"),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for CoordinatorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_error(context: &'static str, source: io::Error) -> CoordinatorError {
    CoordinatorError::Io { context, source }
}

/// Immutable per-session options passed to [`DanmakuSegmentCoordinator`].
///
/// This is the single source of truth for content flags, root/row flags, raw
/// limits, buffer bounds, dedup bounds and writer timer intervals. It is cloned
/// into the coordinator at construction and frozen for the session (R11).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCaptureOptions {
    /// Bilibili room id written to the XML root.
    pub room_id: u64,
    /// Host `LiveSession` id written to the XML root.
    pub session_id: String,
    /// Frozen content switches (gift/SuperChat/guard/room-change/server
    /// timestamp/raw). Also used to filter and render rows.
    pub content: DanmakuCaptureOptions,
    /// Upper bound for raw JSON retained by the transport/parser for this
    /// session. Used by [`Self::raw_retention`]; the coordinator only sees
    /// already-captured `DanmakuEvent::raw` values.
    pub raw_max_bytes: usize,
    /// Bounded pre-open FIFO row cap.
    pub buffer_max_rows: usize,
    /// Bounded pre-open FIFO encoded-byte cap (upper-bound row sizes).
    pub buffer_max_bytes: u64,
    /// Cap on each dedup map (current epoch business ids/fingerprints and each
    /// replay-guard map).
    pub dedup_max_entries: usize,
    /// Reconnect replay-guard age window in milliseconds.
    pub replay_window_ms: i64,
    /// Per-kind cap on distinct non-zero sender uids kept for stats.
    pub max_unique_uids_per_kind: usize,
    /// Timer flush interval in host ticks (R13: 1 s).
    pub flush_interval_ms: u64,
    /// Row-count flush interval (R13: 64 rows).
    pub flush_row_limit: u64,
    /// Timer `sync_data` interval in host ticks (R13: ~10 s).
    pub sync_interval_ms: u64,
    /// Cap on simultaneously open/draining segments (and temp writers).
    pub max_open_segments: usize,
    /// Cap on undrained terminal records before new segment opens are refused.
    pub max_pending_records: usize,
}

impl SessionCaptureOptions {
    /// Phase-0 defaults for `room_id`/`session_id`/`content` with the standard
    /// buffer/dedup/timing limits.
    pub fn new(
        room_id: u64,
        session_id: impl Into<String>,
        content: DanmakuCaptureOptions,
    ) -> Self {
        Self {
            room_id,
            session_id: session_id.into(),
            content,
            raw_max_bytes: DEFAULT_RAW_MAX_BYTES,
            buffer_max_rows: DEFAULT_BUFFER_MAX_ROWS,
            buffer_max_bytes: DEFAULT_BUFFER_MAX_BYTES,
            dedup_max_entries: DEFAULT_DEDUP_MAX_ENTRIES,
            replay_window_ms: DEFAULT_REPLAY_WINDOW_MS,
            max_unique_uids_per_kind: crate::stats::DEFAULT_MAX_UNIQUE_UIDS_PER_KIND,
            flush_interval_ms: DEFAULT_FLUSH_INTERVAL_MS,
            flush_row_limit: DEFAULT_FLUSH_ROW_LIMIT,
            sync_interval_ms: DEFAULT_SYNC_INTERVAL_MS,
            max_open_segments: DEFAULT_MAX_OPEN_SEGMENTS,
            max_pending_records: DEFAULT_MAX_PENDING_RECORDS,
        }
    }

    /// Root and row flags derived from the frozen content options.
    pub fn xml_flags(&self) -> XmlFlags {
        self.content.xml_flags()
    }

    /// Raw retention policy for the transport/parser, derived from
    /// `content.raw` and `raw_max_bytes`.
    pub fn raw_retention(&self) -> RawRetention {
        if self.content.raw {
            RawRetention::bounded(self.raw_max_bytes)
        } else {
            RawRetention::off()
        }
    }

    /// Replace the pre-open buffer bounds (mainly for tests/tuning).
    pub fn with_buffer_limits(mut self, max_rows: usize, max_bytes: u64) -> Self {
        self.buffer_max_rows = max_rows;
        self.buffer_max_bytes = max_bytes;
        self
    }

    /// Replace the dedup map cap and replay-guard window.
    pub fn with_dedup(mut self, max_entries: usize, replay_window_ms: i64) -> Self {
        self.dedup_max_entries = max_entries;
        self.replay_window_ms = replay_window_ms;
        self
    }

    /// Replace the flush/sync timers.
    pub fn with_timing(
        mut self,
        flush_interval_ms: u64,
        flush_row_limit: u64,
        sync_interval_ms: u64,
    ) -> Self {
        self.flush_interval_ms = flush_interval_ms;
        self.flush_row_limit = flush_row_limit;
        self.sync_interval_ms = sync_interval_ms;
        self
    }

    /// Replace the per-kind distinct-UID cap.
    pub fn with_unique_uid_limit(mut self, max_per_kind: usize) -> Self {
        self.max_unique_uids_per_kind = max_per_kind;
        self
    }

    /// Replace the raw JSON byte bound advertised to the parser.
    pub fn with_raw_max_bytes(mut self, max_bytes: usize) -> Self {
        self.raw_max_bytes = max_bytes;
        self
    }

    /// Replace the open-segment and undrained-record caps.
    pub fn with_record_limits(
        mut self,
        max_open_segments: usize,
        max_pending_records: usize,
    ) -> Self {
        self.max_open_segments = max_open_segments;
        self.max_pending_records = max_pending_records;
        self
    }

    fn validate(&self) -> Result<(), CoordinatorError> {
        if self.session_id.trim().is_empty() {
            return Err(CoordinatorError::InvalidOptions(
                "session_id must not be empty".to_owned(),
            ));
        }
        if self.replay_window_ms < 0 {
            return Err(CoordinatorError::InvalidOptions(
                "replay_window_ms must not be negative".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Input for one segment open (the future supervisor's `SegmentOpened` plus
/// the XML binding identity/anchor wall time and the R4 media flag).
#[derive(Debug, Clone)]
pub struct SegmentOpen {
    /// Core binding id. Used as the temp file stem and root `segment_id`.
    pub binding_id: String,
    /// Supervisor sequence number; unique per session and used by accept/
    /// reject.
    pub seq: u64,
    /// Session-wide 0-based ordinal.
    pub ordinal: u32,
    /// Reserved final video path; known at open (R7), never renamed here.
    pub final_video_path: PathBuf,
    /// Host monotonic tick of the segment anchor.
    pub opened_tick_ms: u64,
    /// Wall clock at the anchor; becomes `recording_start_time_ms`.
    pub opened_unix_ms: i64,
    /// R4: `false` marks an empty/metadata-only or otherwise suppressed part.
    /// Such a segment is still the event target while open, but never gets a
    /// final XML and its rows are counted/discarded. A known-empty open can
    /// never be resurrected at accept; when the answer is not known at open use
    /// `true` and supply the mandatory explicit probe at accept.
    pub has_media: bool,
}

/// Mandatory media-probe result supplied when accepting a segment.
///
/// There is deliberately no default accept that assumes media is present.
/// Sealing requires both `SegmentOpen::has_media == true` and
/// [`SegmentMediaProbe::MediaPresent`]; otherwise the segment ends as
/// `Failed(EmptyMedia)` and no final XML is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentMediaProbe {
    /// The supervisor/media probe confirmed the part is an accepted,
    /// non-empty video segment. The coordinator still requires that the
    /// segment was not suppressed at open.
    MediaPresent,
    /// The probe found empty, metadata-only, missing or otherwise unusable
    /// media. The temp is removed, rows are counted as dropped and no final
    /// XML is published.
    NoMedia,
}

impl SegmentOpen {
    /// Open request with `has_media = true`; use [`Self::with_has_media`] to
    /// mark a known-empty/metadata-only part.
    pub fn new(
        binding_id: impl Into<String>,
        seq: u64,
        ordinal: u32,
        final_video_path: impl Into<PathBuf>,
        opened_tick_ms: u64,
        opened_unix_ms: i64,
    ) -> Self {
        Self {
            binding_id: binding_id.into(),
            seq,
            ordinal,
            final_video_path: final_video_path.into(),
            opened_tick_ms,
            opened_unix_ms,
            has_media: true,
        }
    }

    /// Override the R4 media-presence flag.
    pub fn with_has_media(mut self, has_media: bool) -> Self {
        self.has_media = has_media;
        self
    }
}

/// Acknowledgement of [`DanmakuSegmentCoordinator::open_segment`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentOpened {
    /// Binding id from the request.
    pub binding_id: String,
    /// Supervisor sequence number.
    pub seq: u64,
    /// Session-wide ordinal.
    pub ordinal: u32,
    /// Final video path.
    pub video_path: PathBuf,
    /// Final XML path (same directory/stem, `.xml`).
    pub xml_path: PathBuf,
    /// Temp XML path (`.../.loom-danmaku/<binding_id>.xml.tmp`).
    pub temp_path: PathBuf,
    /// Effective R4 media flag from the request.
    pub has_media: bool,
    /// Host anchor tick.
    pub opened_tick_ms: u64,
    /// Root anchor wall time.
    pub opened_unix_ms: i64,
    /// Whether a temp writer was created (same as `has_media` for a successful
    /// header creation).
    pub temp_created: bool,
    /// Events drained from the pre-open buffer into this segment by this open
    /// (including an event whose write failed if a writer error occurred).
    pub buffered_rows_routed: u64,
}

/// Terminal XML state for one segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentXmlState {
    /// A complete closed XML was promoted to the final path.
    Sealed,
    /// No final XML exists for this binding; the failure is in
    /// [`SegmentXmlRecord::failure`].
    Failed,
}

/// Why a segment ended without a final XML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SegmentXmlFailure {
    /// The caller rejected the segment (`reject_segment*`). The given reason
    /// is free-form diagnostics.
    Rejected {
        /// Caller-supplied reason.
        reason: String,
    },
    /// R4: the video was empty/metadata-only (either suppressed at open or
    /// flagged `has_media = false` at accept). Rows were discarded.
    EmptyMedia,
    /// A final XML appeared at the target path before promotion; it was not
    /// overwritten and the temp is retained for diagnosis.
    FinalXmlExists,
    /// Writing/flushing/syncing a row failed. The temp is retained for
    /// diagnosis.
    Writer {
        /// Diagnostic text (no payload contents).
        message: String,
    },
    /// Writing the closing root, flushing/syncing at seal, or promoting the
    /// temp to the final path failed. The temp is retained when it exists.
    Seal {
        /// Diagnostic text (no payload contents).
        message: String,
    },
    /// `session_end` discarded an open/draining segment. Its temp was removed.
    SessionEnded,
}

/// Structured terminal record for one segment binding. This is the crate's
/// XML analogue of the future `DanmakuFileClosed` event: distinct from any
/// video `FileClosed`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentXmlRecord {
    /// Host `LiveSession` id from the frozen options.
    pub session_id: String,
    /// Core binding id.
    pub binding_id: String,
    /// Supervisor sequence number.
    pub seq: u64,
    /// Session-wide ordinal.
    pub ordinal: u32,
    /// Terminal XML state.
    pub state: SegmentXmlState,
    /// Failure detail; `None` exactly for `Sealed`.
    pub failure: Option<SegmentXmlFailure>,
    /// Final video path.
    pub video_path: PathBuf,
    /// Final XML path (exists only for `Sealed`).
    pub xml_path: PathBuf,
    /// Temp XML path.
    pub temp_path: PathBuf,
    /// Whether the temp file still exists after this terminal transition.
    pub temp_retained: bool,
    /// Problem removing the temp (for failures that should have removed it) or
    /// removing the temp name after promotion. `None` on full success.
    pub cleanup_error: Option<String>,
    /// Sealed: rows in the final XML. Failed: rows discarded with this
    /// binding.
    pub rows: u64,
    /// Final XML size in bytes for `Sealed`; `0` for `Failed`.
    pub bytes: u64,
    /// Rows assigned to this binding that came from the pre-open buffer.
    pub from_buffer_rows: u64,
    /// Rows assigned to this binding by kind (includes rows later discarded on
    /// failure; sealed rows count here too).
    pub by_kind: KindCounts,
    /// First internal event sequence assigned to a row of this binding.
    pub first_event_seq: Option<u64>,
    /// Last internal event sequence assigned to a row of this binding.
    pub last_event_seq: Option<u64>,
    /// Segment anchor tick.
    pub opened_tick_ms: u64,
    /// Segment anchor wall time (`recording_start_time_ms`).
    pub opened_unix_ms: i64,
    /// Closing/terminal tick.
    pub closed_tick_ms: u64,
}

impl SegmentXmlRecord {
    /// `true` when a final XML was published.
    pub fn is_sealed(&self) -> bool {
        self.state == SegmentXmlState::Sealed
    }
}

/// What `on_event` did with one notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventDisposition {
    /// Accepted and assigned to the current target segment. `event_seq` is the
    /// session-wide internal sequence; the row may still be counted in a
    /// failed segment if the writer failed during this call.
    Assigned {
        /// Target segment seq.
        segment_seq: u64,
        /// Assigned internal event sequence.
        event_seq: u64,
    },
    /// Accepted and stored in the bounded pre-open FIFO (no target).
    Buffered {
        /// Assigned internal event sequence.
        event_seq: u64,
    },
    /// Accepted but this single event could not fit the buffer bounds (or the
    /// row cap is zero) and was dropped immediately.
    DroppedBufferOverflow,
    /// Recognized XML kind disabled by the frozen content options. Not
    /// deduped, not sequenced, not buffered and its sender is not counted in
    /// UID stats.
    FilteredDisabledKind,
    /// Interaction/room-status/room-stats event with no XML row; ignored by
    /// this XML coordinator (not deduped/sequenced/UID-counted).
    IgnoredNotRecordable,
    /// Replay/business-id duplicate suppressed by the dedup guard.
    DuplicateSuppressed,
    /// The session already ended; the event was not counted in session stats.
    SessionEnded,
}

/// Result of [`DanmakuSegmentCoordinator::on_event`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventReport {
    /// Disposition of this event.
    pub disposition: EventDisposition,
    /// `true` if any segment became terminal `Failed` during this call (writer
    /// error or timer failure); inspect `drain_records` for details.
    pub segment_failed: bool,
}

/// Per-session counters exposed by [`DanmakuSegmentCoordinator::stats`].
///
/// Parser/transport-level `malformed`/`unsupported` counts belong upstream; this
/// coordinator sees normalized events only. For the events it sees,
/// `events_received = accepted + duplicates_suppressed + filtered_disabled_kind
/// + ignored_non_recordable`. Disabled kinds and non-recordable kinds are
/// excluded from dedup, internal sequencing and UID stats.
///
/// `written_total`/`bytes_written` count only **sealed** XMLs. At session end
/// (`buffered_rows == 0`, `pending_rows == 0`):
/// `accepted = written_total + dropped_buffer_overflow_rows +
/// dropped_unassigned_at_end_rows + dropped_rejected_segment_rows +
/// dropped_empty_segment_rows + dropped_writer_failed_rows +
/// dropped_session_end_rows`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionStats {
    /// Local transport timestamp, independent of server send time.
    pub last_received_unix_ms: Option<i64>,
    /// `on_event` calls before session end.
    pub events_received: u64,
    /// Enabled, recordable, non-duplicate events that got an `event_seq`.
    pub accepted: u64,
    /// Business-id or replay duplicates suppressed.
    pub duplicates_suppressed: u64,
    /// Duplicate breakdown by kind.
    pub duplicates_by_kind: KindCounts,
    /// Duplicates suppressed by a business id already seen in this epoch.
    pub duplicates_within_epoch: u64,
    /// Duplicates suppressed by a business id carried in the replay guard.
    pub duplicates_replay_business_id: u64,
    /// Duplicates suppressed by a fingerprint carried in the replay guard.
    pub duplicates_replay_fingerprint: u64,
    /// Enabled recordable kinds disabled by the frozen options. Filtered before
    /// dedup/sequencing/XML/UID stats.
    pub filtered_disabled_kind: u64,
    /// Parsed interaction/room-status/room-stats events ignored by this XML
    /// coordinator.
    pub ignored_non_recordable: u64,
    /// Accepted events by kind.
    pub by_kind: KindCounts,
    /// Distinct non-zero sender uids among accepted events, per kind (bounded).
    pub unique_uids: crate::stats::UniqueUidCounts,
    /// Rows currently in the pre-open FIFO.
    pub buffered_rows: u64,
    /// Encoded-byte upper bound currently in the pre-open FIFO.
    pub buffered_bytes: u64,
    /// Peak buffered rows.
    pub buffer_peak_rows: u64,
    /// Peak buffered bytes.
    pub buffer_peak_bytes: u64,
    /// Rows dropped from the FIFO by row/byte bounds.
    pub dropped_buffer_overflow_rows: u64,
    /// Bytes of those overflow drops (encoded upper-bound sizes).
    pub dropped_buffer_overflow_bytes: u64,
    /// Post-roll buffer rows dropped at session end.
    pub dropped_unassigned_at_end_rows: u64,
    /// Bytes of those post-roll drops.
    pub dropped_unassigned_at_end_bytes: u64,
    /// Rows discarded with caller-rejected segments (R3; never re-homed).
    pub dropped_rejected_segment_rows: u64,
    /// Rows discarded with empty/metadata-only segments (R4).
    pub dropped_empty_segment_rows: u64,
    /// Rows lost with writer/seal/collision failures.
    pub dropped_writer_failed_rows: u64,
    /// Rows of open/draining segments discarded by `session_end`.
    pub dropped_session_end_rows: u64,
    /// Rows assigned to currently open segments (not yet terminal).
    pub pending_rows: u64,
    /// Sealed final XMLs.
    pub sealed_segments: u64,
    /// Terminal failed XML bindings.
    pub failed_segments: u64,
    /// Rows in sealed XMLs only.
    pub written_total: u64,
    /// Final XML bytes for sealed XMLs only.
    pub bytes_written: u64,
    /// Accepted enabled events where `content.raw` was on and the retained raw
    /// JSON was usable within `raw_max_bytes` (the row carries `raw="..."`).
    pub raw_events_with_raw: u64,
    /// Accepted enabled events that had retained raw JSON but `content.raw`
    /// was off. The raw JSON is discarded at ingestion, so it is neither
    /// buffered nor included in buffer weight.
    pub raw_events_stripped: u64,
    /// Accepted enabled events where `content.raw` was on but the event had no
    /// retained raw JSON at all (the parser did not retain it).
    pub raw_events_unavailable: u64,
    /// Accepted enabled events where `content.raw` was on but the transport/
    /// parser supplied raw JSON larger than `raw_max_bytes`; the coordinator
    /// dropped it (never truncated it into invalid JSON) and counted it here.
    /// `raw_events_with_raw + raw_events_unavailable + raw_events_oversized`
    /// equals the accepted-event count when the raw option is on.
    pub raw_events_oversized: u64,
    /// Successful writer `flush` calls, including the header flush at open, the
    /// timer/row-limit flushes and the seal flush.
    pub flush_calls: u64,
    /// Successful periodic `sync_data` calls.
    pub sync_data_calls: u64,
    /// Successful `sync_all` calls at seal.
    pub sync_all_calls: u64,
    /// Temp cleanup attempts that failed.
    pub temp_cleanup_failures: u64,
    /// Events received after `session_end` (not part of session counters).
    pub events_after_end: u64,
}

impl SessionStats {
    /// At least one non-empty accepted segment was sealed with the mandatory
    /// media probe. This is a necessary-condition helper only: it is **not**
    /// the attempt/session success verdict. The supervisor owns attempt-level
    /// success and finalization (including waiting for all accepted video
    /// segments' XML seals); empty/failed segments never increment this.
    pub fn succeeded(&self) -> bool {
        self.sealed_segments > 0
    }
}

/// Result of [`DanmakuSegmentCoordinator::session_end`] / `summary`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    /// Final session counters.
    pub stats: SessionStats,
    /// `stats.succeeded()`: at least one non-empty accepted segment sealed with
    /// an explicit `MediaPresent` probe. Not an attempt-level success verdict.
    pub succeeded: bool,
}

/*** Segment XML writer *****************************************************/

/// Streaming writer for one temp XML file. No timers live here; the coordinator
/// calls `flush`/`sync_data`/`seal_document` using caller-supplied ticks.
struct SegmentXmlWriter {
    temp_path: PathBuf,
    writer: BufWriter<File>,
    bytes_written: u64,
    #[cfg(test)]
    fail_write_row: bool,
    #[cfg(test)]
    fail_flush: bool,
    #[cfg(test)]
    fail_sync_data: bool,
}

impl SegmentXmlWriter {
    fn create(temp_path: &Path, header_xml: &str) -> io::Result<Self> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(temp_path)?;
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER_CAPACITY, file);
        if let Err(error) = writer
            .write_all(header_xml.as_bytes())
            .and_then(|()| writer.flush())
        {
            drop(writer);
            let _ = fs::remove_file(temp_path);
            return Err(error);
        }
        Ok(Self {
            temp_path: temp_path.to_path_buf(),
            writer,
            bytes_written: header_xml.len() as u64,
            #[cfg(test)]
            fail_write_row: false,
            #[cfg(test)]
            fail_flush: false,
            #[cfg(test)]
            fail_sync_data: false,
        })
    }

    fn write_row(&mut self, row_xml: &str) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_write_row {
            return Err(io::Error::other("injected write_row failure"));
        }
        self.writer.write_all(row_xml.as_bytes())?;
        self.bytes_written = self.bytes_written.saturating_add(row_xml.len() as u64);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_flush {
            return Err(io::Error::other("injected flush failure"));
        }
        self.writer.flush()
    }

    fn sync_data(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_sync_data {
            return Err(io::Error::other("injected sync_data failure"));
        }
        self.writer.get_ref().sync_data()
    }

    /// Write `</i>\n`, flush, `sync_all`, close, and return the final byte
    /// count. On error the temp file is left in place (never promoted).
    fn seal_document(mut self) -> io::Result<u64> {
        self.writer.write_all(CLOSING_ROOT)?;
        self.bytes_written = self.bytes_written.saturating_add(CLOSING_ROOT.len() as u64);
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        let bytes = self.bytes_written;
        // Dropping closes the file before the hard-link promotion.
        drop(self.writer);
        Ok(bytes)
    }

    /// Close and remove the temp. Idempotent for an already-missing file.
    fn abort(self) -> io::Result<()> {
        let path = self.temp_path;
        drop(self.writer);
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// Hard-link the complete temp to the final name (no-clobber) and remove the
/// temp name best-effort. Returns `AlreadyExists` when the final path exists.
enum PromoteOutcome {
    Linked {
        cleanup_error: Option<String>,
        temp_retained: bool,
    },
    AlreadyExists,
    Io(io::Error),
}

fn promote_no_clobber(temp_path: &Path, final_path: &Path) -> PromoteOutcome {
    match fs::hard_link(temp_path, final_path) {
        Ok(()) => {
            let removal_error = match fs::remove_file(temp_path) {
                Ok(()) => None,
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => Some(error),
            };
            sync_parent_directory(final_path);
            let temp_retained = fs::symlink_metadata(temp_path).is_ok();
            let cleanup_error = if temp_retained {
                Some(match removal_error {
                    Some(error) => format!("temp XML was linked but not removed: {error}"),
                    None => "temp XML still exists after promotion".to_owned(),
                })
            } else {
                None
            };
            PromoteOutcome::Linked {
                cleanup_error,
                temp_retained,
            }
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            PromoteOutcome::AlreadyExists
        }
        Err(error) => PromoteOutcome::Io(error),
    }
}

fn sync_parent_directory(path: &Path) {
    #[cfg(unix)]
    {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                if let Ok(directory) = File::open(parent) {
                    let _ = directory.sync_all();
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/*** Dedup guard *************************************************************/

fn dedup_expired(last_ms: i64, now_ms: i64, window_ms: i64) -> bool {
    now_ms.saturating_sub(last_ms) > window_ms
}

#[derive(Debug, Clone, Copy)]
struct DedupEntry {
    count: u64,
    last_ms: i64,
    server_ts_ms: Option<i64>,
    generation: u64,
}

/// Bounded counter map used for both current-epoch sets and replay guards. Keys
/// are the bounded dedup key/fingerprint strings from `event.rs`.
#[derive(Debug)]
struct BoundedCounterMap {
    max_entries: usize,
    entries: HashMap<String, DedupEntry>,
    order: VecDeque<(String, u64)>,
    next_generation: u64,
}

impl BoundedCounterMap {
    fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            entries: HashMap::new(),
            order: VecDeque::new(),
            next_generation: 0,
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.next_generation = 0;
    }

    fn evict_oldest(&mut self) -> bool {
        while let Some((key, generation)) = self.order.pop_front() {
            if self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.generation == generation)
            {
                self.entries.remove(&key);
                return true;
            }
        }
        false
    }

    fn make_room(&mut self) {
        while self.entries.len() >= self.max_entries {
            if !self.evict_oldest() {
                // Order queue is unexpectedly empty; keep memory bounded.
                self.entries.clear();
                break;
            }
        }
    }

    fn maybe_compact_order(&mut self) {
        let threshold = self.max_entries.saturating_mul(2).max(64);
        if self.order.len() <= threshold {
            return;
        }
        let entries = &self.entries;
        let order = std::mem::take(&mut self.order);
        self.order = order
            .into_iter()
            .filter(|(key, generation)| {
                entries
                    .get(key)
                    .is_some_and(|entry| entry.generation == *generation)
            })
            .collect();
    }

    /// Add `count` occurrences of `key`, merging into an existing entry.
    fn add(
        &mut self,
        key: &str,
        count: u64,
        last_ms: i64,
        server_ts_ms: Option<i64>,
    ) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.count = entry.count.saturating_add(count);
            entry.last_ms = entry.last_ms.max(last_ms);
            if entry.server_ts_ms.is_none() {
                entry.server_ts_ms = server_ts_ms;
            }
            return;
        }
        if self.max_entries == 0 || count == 0 {
            return;
        }
        self.make_room();
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        self.entries.insert(
            key.to_owned(),
            DedupEntry {
                count,
                last_ms,
                server_ts_ms,
                generation,
            },
        );
        self.order.push_back((key.to_owned(), generation));
    }

    fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    fn server_ts_if_valid(&self, key: &str, now_ms: i64, window_ms: i64) -> Option<Option<i64>> {
        let entry = self.entries.get(key)?;
        if dedup_expired(entry.last_ms, now_ms, window_ms) {
            return None;
        }
        Some(entry.server_ts_ms)
    }

    /// Consume one matching occurrence if the entry is present and not
    /// expired. Returns `true` when an occurrence was consumed.
    fn take_one(&mut self, key: &str, now_ms: i64, window_ms: i64) -> bool {
        let Some(entry) = self.entries.get(key) else {
            return false;
        };
        if dedup_expired(entry.last_ms, now_ms, window_ms) {
            self.entries.remove(key);
            return false;
        }
        if entry.count <= 1 {
            self.entries.remove(key);
        }
        if let Some(entry) = self.entries.get_mut(key) {
            entry.count -= 1;
        }
        self.maybe_compact_order();
        true
    }

    fn prune(&mut self, now_ms: i64, window_ms: i64) {
        self.entries
            .retain(|_, entry| !dedup_expired(entry.last_ms, now_ms, window_ms));
        self.maybe_compact_order();
    }

    /// Merge non-expired occurrences from another map (used when an epoch ends
    /// and its current maps are snapshotted into the replay guard).
    fn merge_from(&mut self, other: &Self, now_ms: i64, window_ms: i64) {
        for (key, entry) in &other.entries {
            if dedup_expired(entry.last_ms, now_ms, window_ms) {
                continue;
            }
            if let Some(existing) = self.entries.get_mut(key) {
                if dedup_expired(existing.last_ms, now_ms, window_ms) {
                    existing.count = entry.count;
                    existing.last_ms = entry.last_ms;
                    existing.server_ts_ms = entry.server_ts_ms;
                } else {
                    existing.count = existing.count.saturating_add(entry.count);
                    existing.last_ms = existing.last_ms.max(entry.last_ms);
                    if existing.server_ts_ms.is_none() {
                        existing.server_ts_ms = entry.server_ts_ms;
                    }
                }
            } else {
                self.add(key, entry.count, entry.last_ms, entry.server_ts_ms);
            }
        }
        self.maybe_compact_order();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DuplicateKind {
    WithinEpochBusinessId,
    ReplayBusinessId,
    ReplayFingerprint,
}

/// True when the new event's server timestamp advances beyond the old record's.
/// A missing timestamp never advances; an old-missing/new-present pair does.
fn server_timestamp_advances(new: Option<i64>, old: Option<i64>) -> bool {
    match (new, old) {
        (Some(new), Some(old)) => new > old,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

struct DedupState {
    window_ms: i64,
    current_epoch: Option<u32>,
    current_business: BoundedCounterMap,
    current_fingerprints: BoundedCounterMap,
    replay_business: BoundedCounterMap,
    replay_fingerprints: BoundedCounterMap,
}

impl DedupState {
    fn new(max_entries: usize, window_ms: i64) -> Self {
        Self {
            window_ms,
            current_epoch: None,
            current_business: BoundedCounterMap::new(max_entries),
            current_fingerprints: BoundedCounterMap::new(max_entries),
            replay_business: BoundedCounterMap::new(max_entries),
            replay_fingerprints: BoundedCounterMap::new(max_entries),
        }
    }

    /// Detect a transport reconnect epoch (phase-0 §3.5). The first event of a
    /// new epoch snapshots the old epoch's accepted business ids and
    /// fingerprints into the bounded replay guard before dedup checks for that
    /// event. Any epoch change is treated as a reconnect; the transport
    /// contract requires monotonically increasing epochs.
    fn note_epoch(&mut self, event: &DanmakuEvent) {
        match self.current_epoch {
            None => self.current_epoch = Some(event.transport_epoch),
            Some(epoch) if epoch == event.transport_epoch => {}
            Some(_) => {
                let now = event.recv_unix_ms;
                let window = self.window_ms;
                let Self {
                    replay_business,
                    replay_fingerprints,
                    current_business,
                    current_fingerprints,
                    ..
                } = self;
                replay_business.prune(now, window);
                replay_fingerprints.prune(now, window);
                replay_business.merge_from(current_business, now, window);
                replay_fingerprints.merge_from(current_fingerprints, now, window);
                current_business.clear();
                current_fingerprints.clear();
                self.current_epoch = Some(event.transport_epoch);
            }
        }
    }

    /// Check whether the event is a duplicate. Expired replay entries are not
    /// consumed/suppressed. Within one epoch only business-id duplicates are
    /// suppressed; identical chat is always accepted.
    fn duplicate(&mut self, event: &DanmakuEvent) -> Option<DuplicateKind> {
        let now = event.recv_unix_ms;
        let window = self.window_ms;
        let business_id = event.business_id();
        if let Some(id) = business_id.as_deref() {
            if self.current_business.contains(id) {
                return Some(DuplicateKind::WithinEpochBusinessId);
            }
        }
        let fingerprint = event.fingerprint();
        if let Some(id) = business_id.as_deref() {
            if self.replay_business.take_one(id, now, window) {
                // The same occurrence was recorded in both replay maps; consume
                // its fingerprint multiplicity too.
                let _ = self.replay_fingerprints.take_one(&fingerprint, now, window);
                return Some(DuplicateKind::ReplayBusinessId);
            }
        }
        // Fingerprint replay suppression needs a server timestamp to compare.
        // Events without one (e.g. chat whose send time was missing/invalid, or
        // room changes) must not be suppressed across a reconnect; stable
        // business ids above are still idempotent. This keeps legitimate
        // identical events after reconnect.
        if let Some(new_server_ts) = event.server_ts_ms {
            if let Some(old_server_ts) = self
                .replay_fingerprints
                .server_ts_if_valid(&fingerprint, now, window)
            {
                if !server_timestamp_advances(Some(new_server_ts), old_server_ts) {
                    let _ = self.replay_fingerprints.take_one(&fingerprint, now, window);
                    return Some(DuplicateKind::ReplayFingerprint);
                }
            }
        }
        None
    }

    /// Record one accepted (non-duplicate) event into the current epoch maps
    /// so it can seed the replay guard at the next reconnect.
    fn record_accepted(&mut self, event: &DanmakuEvent) {
        let now = event.recv_unix_ms;
        let fingerprint = event.fingerprint();
        if let Some(id) = event.business_id() {
            self.current_business.add(&id, 1, now, None);
        }
        self.current_fingerprints
            .add(&fingerprint, 1, now, event.server_ts_ms);
    }
}

/*** Coordinator state *******************************************************/

struct BufferedEvent {
    event: DanmakuEvent,
    event_seq: u64,
    weight: u64,
}

struct OpenSegment {
    binding_id: String,
    seq: u64,
    ordinal: u32,
    final_video_path: PathBuf,
    final_xml_path: PathBuf,
    temp_path: PathBuf,
    has_media: bool,
    opened_tick_ms: u64,
    opened_unix_ms: i64,
    writer: Option<SegmentXmlWriter>,
    rows: u64,
    rows_from_buffer: u64,
    by_kind: KindCounts,
    first_event_seq: Option<u64>,
    last_event_seq: Option<u64>,
    rows_since_flush: u64,
    rows_since_sync: u64,
    last_flush_tick_ms: u64,
    last_sync_tick_ms: u64,
}

#[derive(Default)]
struct ServiceCounts {
    flush_calls: u64,
    sync_data_calls: u64,
}

struct CoordinatorState {
    options: SessionCaptureOptions,
    flags: XmlFlags,
    next_event_seq: u64,
    last_tick_ms: u64,
    ended: bool,
    target_seq: Option<u64>,
    open_segments: BTreeMap<u64, OpenSegment>,
    terminal: BTreeMap<u64, SegmentXmlRecord>,
    pending_records: VecDeque<SegmentXmlRecord>,
    seen_binding_ids: HashSet<String>,
    seen_ordinals: HashSet<u32>,
    seen_final_xml_path_keys: HashSet<String>,
    dedup: DedupState,
    uids: UniqueUidTracker,
    buffer: VecDeque<BufferedEvent>,
    buffer_bytes: u64,
    stats: SessionStats,
    events_after_end: u64,
}

impl CoordinatorState {
    fn new(options: SessionCaptureOptions) -> Self {
        let flags = options.xml_flags();
        let dedup = DedupState::new(options.dedup_max_entries, options.replay_window_ms);
        let uids = UniqueUidTracker::new(options.max_unique_uids_per_kind);
        Self {
            options,
            flags,
            next_event_seq: 1,
            last_tick_ms: 0,
            ended: false,
            target_seq: None,
            open_segments: BTreeMap::new(),
            terminal: BTreeMap::new(),
            pending_records: VecDeque::new(),
            seen_binding_ids: HashSet::new(),
            seen_ordinals: HashSet::new(),
            seen_final_xml_path_keys: HashSet::new(),
            dedup,
            uids,
            buffer: VecDeque::new(),
            buffer_bytes: 0,
            stats: SessionStats::default(),
            events_after_end: 0,
        }
    }

    fn update_last_tick(&mut self, tick_ms: u64) {
        if tick_ms > self.last_tick_ms {
            self.last_tick_ms = tick_ms;
        }
    }

    fn stats_snapshot(&self) -> SessionStats {
        let mut stats = self.stats.clone();
        stats.buffered_rows = self.buffer.len() as u64;
        stats.buffered_bytes = self.buffer_bytes;
        stats.pending_rows = self.open_segments.values().map(|segment| segment.rows).sum();
        stats.unique_uids = self.uids.counts();
        stats.events_after_end = self.events_after_end;
        stats
    }

    fn summary(&self) -> SessionSummary {
        let stats = self.stats_snapshot();
        SessionSummary {
            succeeded: stats.succeeded(),
            stats,
        }
    }

    fn add_service_counts(&mut self, counts: ServiceCounts) {
        self.stats.flush_calls = self.stats.flush_calls.saturating_add(counts.flush_calls);
        self.stats.sync_data_calls = self
            .stats
            .sync_data_calls
            .saturating_add(counts.sync_data_calls);
    }

    /// Enforce raw retention for an accepted event at ingestion, before it is
    /// buffered or written. Unused or oversized raw JSON is discarded (never
    /// truncated into invalid JSON), so it cannot bloat the buffer or XML.
    fn prepare_raw(&mut self, event: &mut DanmakuEvent) {
        let Some(raw_len) = event.raw.as_ref().map(String::len) else {
            if self.options.content.raw {
                self.stats.raw_events_unavailable =
                    self.stats.raw_events_unavailable.saturating_add(1);
            }
            return;
        };
        if !self.options.content.raw {
            self.stats.raw_events_stripped = self.stats.raw_events_stripped.saturating_add(1);
            event.raw = None;
            return;
        }
        if raw_len > self.options.raw_max_bytes {
            self.stats.raw_events_oversized = self.stats.raw_events_oversized.saturating_add(1);
            event.raw = None;
            return;
        }
        self.stats.raw_events_with_raw = self.stats.raw_events_with_raw.saturating_add(1);
    }

    fn service_open_segments(&mut self, now_tick_ms: u64) {
        let options = &self.options;
        let mut failures: Vec<(u64, SegmentXmlFailure)> = Vec::new();
        let mut flush_calls = 0u64;
        let mut sync_data_calls = 0u64;
        for (&seq, segment) in self.open_segments.iter_mut() {
            let mut counts = ServiceCounts::default();
            let result = service_segment(segment, now_tick_ms, options, &mut counts);
            flush_calls = flush_calls.saturating_add(counts.flush_calls);
            sync_data_calls = sync_data_calls.saturating_add(counts.sync_data_calls);
            if let Err(failure) = result {
                failures.push((seq, failure));
            }
        }
        self.stats.flush_calls = self.stats.flush_calls.saturating_add(flush_calls);
        self.stats.sync_data_calls = self
            .stats
            .sync_data_calls
            .saturating_add(sync_data_calls);
        for (seq, failure) in failures {
            self.fail_segment_locked(seq, failure, now_tick_ms, false);
        }
    }

    fn fail_segment_locked(
        &mut self,
        seq: u64,
        failure: SegmentXmlFailure,
        closed_tick_ms: u64,
        remove_temp: bool,
    ) {
        let segment = self
            .open_segments
            .remove(&seq)
            .expect("fail_segment_locked requires an open segment");
        if self.target_seq == Some(seq) {
            self.target_seq = None;
        }
        self.finish_failed(segment, failure, closed_tick_ms, remove_temp);
    }

    fn finish_failed(
        &mut self,
        mut segment: OpenSegment,
        failure: SegmentXmlFailure,
        closed_tick_ms: u64,
        remove_temp: bool,
    ) {
        let mut cleanup_error: Option<String> = None;
        if remove_temp {
            if let Some(writer) = segment.writer.take() {
                if let Err(error) = writer.abort() {
                    cleanup_error = Some(format!("abort temp XML: {error}"));
                }
            } else {
                match fs::remove_file(&segment.temp_path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => cleanup_error = Some(format!("remove temp XML: {error}")),
                }
            }
        } else {
            // Keep the diagnostic temp, but close the file handle.
            drop(segment.writer.take());
        }
        let temp_retained = fs::symlink_metadata(&segment.temp_path).is_ok();
        if remove_temp && temp_retained && cleanup_error.is_none() {
            cleanup_error = Some("temp XML still exists after abort".to_owned());
        }
        if cleanup_error.is_some() {
            self.stats.temp_cleanup_failures = self.stats.temp_cleanup_failures.saturating_add(1);
        }

        let rows = segment.rows;
        match &failure {
            SegmentXmlFailure::Rejected { .. } => {
                self.stats.dropped_rejected_segment_rows = self
                    .stats
                    .dropped_rejected_segment_rows
                    .saturating_add(rows);
            }
            SegmentXmlFailure::EmptyMedia => {
                self.stats.dropped_empty_segment_rows = self
                    .stats
                    .dropped_empty_segment_rows
                    .saturating_add(rows);
            }
            SegmentXmlFailure::SessionEnded => {
                self.stats.dropped_session_end_rows = self
                    .stats
                    .dropped_session_end_rows
                    .saturating_add(rows);
            }
            SegmentXmlFailure::FinalXmlExists
            | SegmentXmlFailure::Writer { .. }
            | SegmentXmlFailure::Seal { .. } => {
                self.stats.dropped_writer_failed_rows = self
                    .stats
                    .dropped_writer_failed_rows
                    .saturating_add(rows);
            }
        }
        self.stats.failed_segments = self.stats.failed_segments.saturating_add(1);

        let record = SegmentXmlRecord {
            session_id: self.options.session_id.clone(),
            binding_id: segment.binding_id,
            seq: segment.seq,
            ordinal: segment.ordinal,
            state: SegmentXmlState::Failed,
            failure: Some(failure),
            video_path: segment.final_video_path,
            xml_path: segment.final_xml_path,
            temp_path: segment.temp_path,
            temp_retained,
            cleanup_error,
            rows,
            bytes: 0,
            from_buffer_rows: segment.rows_from_buffer,
            by_kind: segment.by_kind,
            first_event_seq: segment.first_event_seq,
            last_event_seq: segment.last_event_seq,
            opened_tick_ms: segment.opened_tick_ms,
            opened_unix_ms: segment.opened_unix_ms,
            closed_tick_ms,
        };
        self.terminal.insert(record.seq, record.clone());
        self.pending_records.push_back(record);
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_sealed(
        &mut self,
        segment: OpenSegment,
        bytes: u64,
        cleanup_error: Option<String>,
        temp_retained: bool,
        closed_tick_ms: u64,
    ) {
        let rows = segment.rows;
        if cleanup_error.is_some() {
            self.stats.temp_cleanup_failures = self.stats.temp_cleanup_failures.saturating_add(1);
        }
        self.stats.sealed_segments = self.stats.sealed_segments.saturating_add(1);
        self.stats.written_total = self.stats.written_total.saturating_add(rows);
        self.stats.bytes_written = self.stats.bytes_written.saturating_add(bytes);
        let record = SegmentXmlRecord {
            session_id: self.options.session_id.clone(),
            binding_id: segment.binding_id,
            seq: segment.seq,
            ordinal: segment.ordinal,
            state: SegmentXmlState::Sealed,
            failure: None,
            video_path: segment.final_video_path,
            xml_path: segment.final_xml_path,
            temp_path: segment.temp_path,
            temp_retained,
            cleanup_error,
            rows,
            bytes,
            from_buffer_rows: segment.rows_from_buffer,
            by_kind: segment.by_kind,
            first_event_seq: segment.first_event_seq,
            last_event_seq: segment.last_event_seq,
            opened_tick_ms: segment.opened_tick_ms,
            opened_unix_ms: segment.opened_unix_ms,
            closed_tick_ms,
        };
        self.terminal.insert(record.seq, record.clone());
        self.pending_records.push_back(record);
    }

    fn buffer_event(&mut self, event: DanmakuEvent, event_seq: u64) -> EventDisposition {
        let weight = buffered_row_weight(&event, &self.options);
        let max_rows = self.options.buffer_max_rows;
        let max_bytes = self.options.buffer_max_bytes;
        if max_rows == 0 || weight > max_bytes {
            self.stats.dropped_buffer_overflow_rows = self
                .stats
                .dropped_buffer_overflow_rows
                .saturating_add(1);
            self.stats.dropped_buffer_overflow_bytes = self
                .stats
                .dropped_buffer_overflow_bytes
                .saturating_add(weight);
            return EventDisposition::DroppedBufferOverflow;
        }
        while self.buffer.len() >= max_rows
            || self.buffer_bytes.saturating_add(weight) > max_bytes
        {
            let Some(oldest) = self.buffer.pop_front() else {
                break;
            };
            self.buffer_bytes = self.buffer_bytes.saturating_sub(oldest.weight);
            self.stats.dropped_buffer_overflow_rows = self
                .stats
                .dropped_buffer_overflow_rows
                .saturating_add(1);
            self.stats.dropped_buffer_overflow_bytes = self
                .stats
                .dropped_buffer_overflow_bytes
                .saturating_add(oldest.weight);
        }
        self.buffer.push_back(BufferedEvent {
            event,
            event_seq,
            weight,
        });
        self.buffer_bytes = self.buffer_bytes.saturating_add(weight);
        self.stats.buffer_peak_rows = self
            .stats
            .buffer_peak_rows
            .max(self.buffer.len() as u64);
        self.stats.buffer_peak_bytes = self.stats.buffer_peak_bytes.max(self.buffer_bytes);
        EventDisposition::Buffered { event_seq }
    }

    /// Drain the pre-open FIFO into `seg_seq` in FIFO order. Stops if the
    /// segment fails, leaving later buffered events for the next segment.
    fn drain_buffer_into(&mut self, seg_seq: u64, now_tick_ms: u64) -> u64 {
        let mut drained = 0u64;
        loop {
            if !self.open_segments.contains_key(&seg_seq) {
                break;
            }
            let Some(buffered) = self.buffer.pop_front() else {
                break;
            };
            self.buffer_bytes = self.buffer_bytes.saturating_sub(buffered.weight);
            drained = drained.saturating_add(1);
            let mut counts = ServiceCounts::default();
            let result = {
                let segment = self
                    .open_segments
                    .get_mut(&seg_seq)
                    .expect("checked above");
                assign_event_to_segment(
                    segment,
                    &buffered.event,
                    buffered.event_seq,
                    true,
                    now_tick_ms,
                    &self.options,
                    self.flags,
                    &mut counts,
                )
            };
            self.add_service_counts(counts);
            if let Err(failure) = result {
                self.fail_segment_locked(seg_seq, failure, now_tick_ms, false);
                break;
            }
        }
        drained
    }

    /// Classify, dedup and route one event. Epoch rotation and timer service
    /// have already run for this call.
    fn classify_and_route(&mut self, mut event: DanmakuEvent) -> EventDisposition {
        if !event.is_xml_recordable() {
            self.stats.ignored_non_recordable =
                self.stats.ignored_non_recordable.saturating_add(1);
            return EventDisposition::IgnoredNotRecordable;
        }
        if !self.options.content.records_kind(&event.kind) {
            self.stats.filtered_disabled_kind =
                self.stats.filtered_disabled_kind.saturating_add(1);
            return EventDisposition::FilteredDisabledKind;
        }
        if let Some(kind) = self.dedup.duplicate(&event) {
            self.stats.duplicates_suppressed =
                self.stats.duplicates_suppressed.saturating_add(1);
            self.stats.duplicates_by_kind.record(&event);
            match kind {
                DuplicateKind::WithinEpochBusinessId => {
                    self.stats.duplicates_within_epoch =
                        self.stats.duplicates_within_epoch.saturating_add(1);
                }
                DuplicateKind::ReplayBusinessId => {
                    self.stats.duplicates_replay_business_id = self
                        .stats
                        .duplicates_replay_business_id
                        .saturating_add(1);
                }
                DuplicateKind::ReplayFingerprint => {
                    self.stats.duplicates_replay_fingerprint = self
                        .stats
                        .duplicates_replay_fingerprint
                        .saturating_add(1);
                }
            }
            return EventDisposition::DuplicateSuppressed;
        }

        let event_seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.saturating_add(1);
        self.dedup.record_accepted(&event);
        self.stats.accepted = self.stats.accepted.saturating_add(1);
        self.stats.by_kind.record(&event);
        self.uids.observe(&event);
        self.prepare_raw(&mut event);

        if let Some(seg_seq) = self.target_seq {
            if self.open_segments.contains_key(&seg_seq) {
                let now_tick_ms = event.recv_tick_ms;
                let mut counts = ServiceCounts::default();
                let result = {
                    let segment = self
                        .open_segments
                        .get_mut(&seg_seq)
                        .expect("checked above");
                    assign_event_to_segment(
                        segment,
                        &event,
                        event_seq,
                        false,
                        now_tick_ms,
                        &self.options,
                        self.flags,
                        &mut counts,
                    )
                };
                self.add_service_counts(counts);
                if let Err(failure) = result {
                    self.fail_segment_locked(seg_seq, failure, now_tick_ms, false);
                }
                return EventDisposition::Assigned {
                    segment_seq: seg_seq,
                    event_seq,
                };
            }
            // Defensive: a stale target can never receive rows.
            self.target_seq = None;
        }
        self.buffer_event(event, event_seq)
    }

    fn reject(
        &mut self,
        seq: u64,
        closed_tick_ms: u64,
        reason: String,
    ) -> Result<(), CoordinatorError> {
        if self.ended {
            return Err(CoordinatorError::SessionEnded);
        }
        self.update_last_tick(closed_tick_ms);
        if !self.open_segments.contains_key(&seq) {
            return Err(if self.terminal.contains_key(&seq) {
                CoordinatorError::SegmentAlreadyClosed(seq)
            } else {
                CoordinatorError::UnknownSegment(seq)
            });
        }
        if self.target_seq == Some(seq) {
            self.target_seq = None;
        }
        self.fail_segment_locked(
            seq,
            SegmentXmlFailure::Rejected { reason },
            closed_tick_ms,
            true,
        );
        Ok(())
    }

    fn end_session(&mut self, end_tick_ms: u64) -> SessionSummary {
        if self.ended {
            return self.summary();
        }
        self.update_last_tick(end_tick_ms);
        self.ended = true;
        self.target_seq = None;
        let seqs: Vec<u64> = self.open_segments.keys().copied().collect();
        for seq in seqs {
            self.fail_segment_locked(
                seq,
                SegmentXmlFailure::SessionEnded,
                end_tick_ms,
                true,
            );
        }
        let buffer_rows = self.buffer.len() as u64;
        let buffer_bytes = self.buffer_bytes;
        self.stats.dropped_unassigned_at_end_rows = self
            .stats
            .dropped_unassigned_at_end_rows
            .saturating_add(buffer_rows);
        self.stats.dropped_unassigned_at_end_bytes = self
            .stats
            .dropped_unassigned_at_end_bytes
            .saturating_add(buffer_bytes);
        self.buffer.clear();
        self.buffer_bytes = 0;
        self.summary()
    }
}

/*** Row assignment/timer helpers *******************************************/

/// Buffer weight: the rendered row at the maximum possible elapsed offset, so
/// the 8 MiB bound is a true upper bound for any eventual row length.
fn buffered_row_weight(event: &DanmakuEvent, options: &SessionCaptureOptions) -> u64 {
    match XmlRow::from_event(event, u64::MAX, &options.content) {
        Ok(row) => row.to_xml(&options.xml_flags()).len() as u64,
        Err(_) => 0,
    }
}

/// Update a segment's counters for one accepted event and, when it has a temp
/// writer, append the rendered row and service flush/sync timers using
/// `now_tick_ms`. On error the segment is left for the caller to fail; rows
/// already counted are then reported as dropped with the failed binding.
#[allow(clippy::too_many_arguments)]
fn assign_event_to_segment(
    segment: &mut OpenSegment,
    event: &DanmakuEvent,
    event_seq: u64,
    from_buffer: bool,
    now_tick_ms: u64,
    options: &SessionCaptureOptions,
    flags: XmlFlags,
    counts: &mut ServiceCounts,
) -> Result<(), SegmentXmlFailure> {
    let elapsed_ms = event.recv_tick_ms.saturating_sub(segment.opened_tick_ms);
    let row = XmlRow::from_event(event, elapsed_ms, &options.content).map_err(|_| {
        SegmentXmlFailure::Writer {
            message: "an event became unrecordable after filtering".to_owned(),
        }
    })?;
    let row_xml = row.to_xml(&flags);

    segment.rows = segment.rows.saturating_add(1);
    if from_buffer {
        segment.rows_from_buffer = segment.rows_from_buffer.saturating_add(1);
    }
    segment.by_kind.record(event);
    if segment.first_event_seq.is_none() {
        segment.first_event_seq = Some(event_seq);
    }
    segment.last_event_seq = Some(event_seq);
    segment.rows_since_flush = segment.rows_since_flush.saturating_add(1);
    segment.rows_since_sync = segment.rows_since_sync.saturating_add(1);

    if segment.writer.is_some() {
        segment
            .writer
            .as_mut()
            .expect("writer checked above")
            .write_row(&row_xml)
            .map_err(|error| SegmentXmlFailure::Writer {
                message: format!("write row: {error}"),
            })?;
        service_segment(segment, now_tick_ms, options, counts)?;
    }
    Ok(())
}

/// Flush/sync one segment's writer when its timers are due. No-op for a segment
/// without a temp writer (R4-suppressed at open). Rows are never flushed by a
/// background thread; the caller's ticks drive this.
fn service_segment(
    segment: &mut OpenSegment,
    now_tick_ms: u64,
    options: &SessionCaptureOptions,
    counts: &mut ServiceCounts,
) -> Result<(), SegmentXmlFailure> {
    if segment.writer.is_none() {
        return Ok(());
    }
    let flush_due_by_rows = options.flush_row_limit > 0
        && segment.rows_since_flush >= options.flush_row_limit;
    let flush_due_by_time = segment.rows_since_flush > 0
        && now_tick_ms.saturating_sub(segment.last_flush_tick_ms) >= options.flush_interval_ms;
    if segment.rows_since_flush > 0 && (flush_due_by_rows || flush_due_by_time) {
        segment
            .writer
            .as_mut()
            .expect("writer checked above")
            .flush()
            .map_err(|error| SegmentXmlFailure::Writer {
                message: format!("flush XML: {error}"),
            })?;
        segment.last_flush_tick_ms = now_tick_ms;
        segment.rows_since_flush = 0;
        counts.flush_calls = counts.flush_calls.saturating_add(1);
    }

    let sync_due = segment.rows_since_sync > 0
        && now_tick_ms.saturating_sub(segment.last_sync_tick_ms) >= options.sync_interval_ms;
    if sync_due {
        if segment.rows_since_flush > 0 {
            segment
                .writer
                .as_mut()
                .expect("writer checked above")
                .flush()
                .map_err(|error| SegmentXmlFailure::Writer {
                    message: format!("flush XML before sync: {error}"),
                })?;
            segment.last_flush_tick_ms = now_tick_ms;
            segment.rows_since_flush = 0;
            counts.flush_calls = counts.flush_calls.saturating_add(1);
        }
        segment
            .writer
            .as_mut()
            .expect("writer checked above")
            .sync_data()
            .map_err(|error| SegmentXmlFailure::Writer {
                message: format!("sync_data XML: {error}"),
            })?;
        segment.last_sync_tick_ms = now_tick_ms;
        segment.rows_since_sync = 0;
        counts.sync_data_calls = counts.sync_data_calls.saturating_add(1);
    }
    Ok(())
}

/*** Public coordinator handle ***********************************************/

/// Mutex-serialized, deterministic session segment coordinator. See the module
/// documentation for ownership, assignment, no-orphan and timing rules.
pub struct DanmakuSegmentCoordinator {
    inner: Mutex<CoordinatorState>,
}

impl fmt::Debug for DanmakuSegmentCoordinator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("DanmakuSegmentCoordinator")
            .field("session_id", &state.options.session_id)
            .field("ended", &state.ended)
            .field("open_segments", &state.open_segments.len())
            .field("target_seq", &state.target_seq)
            .field("buffered_rows", &state.buffer.len())
            .field("pending_records", &state.pending_records.len())
            .finish()
    }
}

impl DanmakuSegmentCoordinator {
    /// Create a coordinator with frozen session options. No file is created
    /// until a segment is opened.
    pub fn new(options: SessionCaptureOptions) -> Result<Self, CoordinatorError> {
        options.validate()?;
        Ok(Self {
            inner: Mutex::new(CoordinatorState::new(options)),
        })
    }

    fn lock(&self) -> MutexGuard<'_, CoordinatorState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Clone of the immutable session options.
    pub fn options(&self) -> SessionCaptureOptions {
        self.lock().options.clone()
    }

    /// Feed one normalized notification from the session transport/actor.
    ///
    /// Call order is authoritative for segment assignment. Dedup runs before
    /// buffering/writing. Disabled and non-recordable kinds are filtered before
    /// dedup/sequencing and are never stored. Writer failures caused by this
    /// call are emitted as `Failed` records; inspect `drain_records`.
    pub fn on_event(&self, event: DanmakuEvent) -> EventReport {
        let mut state = self.lock();
        if state.ended {
            state.events_after_end = state.events_after_end.saturating_add(1);
            return EventReport {
                disposition: EventDisposition::SessionEnded,
                segment_failed: false,
            };
        }
        let records_before = state.pending_records.len();
        state.stats.events_received = state.stats.events_received.saturating_add(1);
        state.stats.last_received_unix_ms = Some(event.recv_unix_ms);
        state.update_last_tick(event.recv_tick_ms);
        state.dedup.note_epoch(&event);
        state.service_open_segments(event.recv_tick_ms);
        let disposition = state.classify_and_route(event);
        EventReport {
            disposition,
            segment_failed: state.pending_records.len() > records_before,
        }
    }

    /// Drive idle flush and `sync_data` timers for all open segments using a
    /// caller-supplied host tick. Failures become terminal `Failed` records and
    /// clear the target if it was the failing segment.
    pub fn tick(&self, now_tick_ms: u64) {
        let mut state = self.lock();
        if state.ended {
            return;
        }
        state.update_last_tick(now_tick_ms);
        state.service_open_segments(now_tick_ms);
    }

    /// Open a segment for its exact final video path.
    ///
    /// The XML target is `final_video_path.with_extension("xml")`; the temp is
    /// `<final-dir>/.loom-danmaku/<binding_id>.xml.tmp`. The final XML must not
    /// already exist, the temp must not already exist, and the binding id/seq/
    /// final XML path and ordinal must be new in this session. A previous
    /// current target (if any) becomes draining; the new segment becomes the
    /// target. Buffered events are drained FIFO into the new segment
    /// immediately. Opening is refused once `max_open_segments` writers or
    /// `max_pending_records` undrained terminal records would be exceeded.
    ///
    /// A temp creation/header failure returns `Err` and leaves no open
    /// segment. Failures while draining already-buffered rows are reported as
    /// a `Failed` record; the returned ack still describes the opened binding.
    pub fn open_segment(&self, open: SegmentOpen) -> Result<SegmentOpened, CoordinatorError> {
        let mut state = self.lock();
        if state.ended {
            return Err(CoordinatorError::SessionEnded);
        }
        if state.open_segments.len() >= state.options.max_open_segments {
            return Err(CoordinatorError::TooManyOpenSegments {
                limit: state.options.max_open_segments,
            });
        }
        if state.pending_records.len() >= state.options.max_pending_records {
            return Err(CoordinatorError::PendingRecordsNotDrained {
                pending: state.pending_records.len(),
                limit: state.options.max_pending_records,
            });
        }
        verify_binding_id(&open.binding_id)?;
        if state.open_segments.contains_key(&open.seq) || state.terminal.contains_key(&open.seq) {
            return Err(CoordinatorError::DuplicateSegmentSeq(open.seq));
        }
        if state.seen_binding_ids.contains(&open.binding_id) {
            return Err(CoordinatorError::DuplicateBindingId(open.binding_id));
        }
        if state.seen_ordinals.contains(&open.ordinal) {
            return Err(CoordinatorError::DuplicateOrdinal(open.ordinal));
        }
        let xml_path = final_xml_path_for(&open.final_video_path)?;
        let xml_key = comparison_key(&xml_path);
        if state.seen_final_xml_path_keys.contains(&xml_key) {
            return Err(CoordinatorError::DuplicateFinalXmlPath(xml_path));
        }
        let parent = open.final_video_path.parent().unwrap_or_else(|| Path::new(""));
        let check_dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if !check_dir.is_dir() {
            return Err(CoordinatorError::FinalVideoDirectoryMissing(
                check_dir.to_path_buf(),
            ));
        }
        if path_exists(&xml_path)? {
            return Err(CoordinatorError::FinalXmlExists(xml_path));
        }
        let temp_path = temp_xml_path_for(&open.final_video_path, &open.binding_id)?;
        if path_exists(&temp_path)? {
            return Err(CoordinatorError::TempXmlExists(temp_path));
        }

        state.update_last_tick(open.opened_tick_ms);
        let mut writer = None;
        let mut temp_created = false;
        if open.has_media {
            let temp_dir = temp_path
                .parent()
                .expect("temp path always has a parent")
                .to_path_buf();
            fs::create_dir_all(&temp_dir)
                .map_err(|source| io_error("create .loom-danmaku temp directory", source))?;
            let header = XmlHeader {
                recording_start_time_ms: open.opened_unix_ms,
                room_id: state.options.room_id,
                session_id: state.options.session_id.clone(),
                segment_id: open.binding_id.clone(),
                flags: state.flags,
            };
            match SegmentXmlWriter::create(&temp_path, &header.to_xml()) {
                Ok(created) => {
                    writer = Some(created);
                    temp_created = true;
                }
                Err(source) => {
                    return Err(io_error("create segment XML temp/header", source));
                }
            }
        }

        // Header (when present) was flushed by `create`; count it.
        if temp_created {
            state.stats.flush_calls = state.stats.flush_calls.saturating_add(1);
        }
        state.seen_binding_ids.insert(open.binding_id.clone());
        state.seen_ordinals.insert(open.ordinal);
        state.seen_final_xml_path_keys.insert(xml_key);
        let segment = OpenSegment {
            binding_id: open.binding_id.clone(),
            seq: open.seq,
            ordinal: open.ordinal,
            final_video_path: open.final_video_path.clone(),
            final_xml_path: xml_path.clone(),
            temp_path: temp_path.clone(),
            has_media: open.has_media,
            opened_tick_ms: open.opened_tick_ms,
            opened_unix_ms: open.opened_unix_ms,
            writer,
            rows: 0,
            rows_from_buffer: 0,
            by_kind: KindCounts::default(),
            first_event_seq: None,
            last_event_seq: None,
            rows_since_flush: 0,
            rows_since_sync: 0,
            last_flush_tick_ms: open.opened_tick_ms,
            last_sync_tick_ms: open.opened_tick_ms,
        };
        state.open_segments.insert(open.seq, segment);
        state.target_seq = Some(open.seq);
        let drained = state.drain_buffer_into(open.seq, open.opened_tick_ms);

        Ok(SegmentOpened {
            binding_id: open.binding_id,
            seq: open.seq,
            ordinal: open.ordinal,
            video_path: open.final_video_path,
            xml_path,
            temp_path,
            has_media: open.has_media,
            opened_tick_ms: open.opened_tick_ms,
            opened_unix_ms: open.opened_unix_ms,
            temp_created,
            buffered_rows_routed: drained,
        })
    }

    /// Accept a segment. The media probe is **mandatory**: sealing requires
    /// both `SegmentOpen::has_media == true` and
    /// [`SegmentMediaProbe::MediaPresent`]. There is no default that assumes
    /// media is present. A segment suppressed at open can never be resurrected.
    ///
    /// On `MediaPresent` + open media the root is closed, flushed, `sync_all`ed
    /// and promoted to the final XML by a no-clobber hard link. On missing media
    /// (`NoMedia`, or open `has_media == false`) or any terminal XML failure
    /// (collision/seal/writer) the segment ends `Failed`, no final XML is
    /// published and the rows are counted in the matching drop bucket.
    ///
    /// **Terminal delivery:** this method returns only `Ok(())`/`Err(...)`.
    /// Every terminal `Sealed`/`Failed` record is delivered exactly once by
    /// [`Self::drain_records`] (through [`crate::DanmakuSegmentActor::drain_records`]
    /// when using the actor), never by this return value.
    /// [`Self::record_for`] is an inspection-only snapshot. `Err` means misuse/
    /// session end or a terminal call for an already-ended segment; a terminal
    /// XML failure is still `Ok(())` with a queued `Failed` record.
    ///
    /// The old implicit-media forms do not compile:
    ///
    /// ```compile_fail
    /// # use bililiveloom_danmaku::DanmakuSegmentCoordinator;
    /// # fn demo(coordinator: &DanmakuSegmentCoordinator) {
    /// // The old default-media call is deliberately gone.
    /// let _ = coordinator.accept_segment(1, 1_000);
    /// # }
    /// ```
    ///
    /// ```compile_fail
    /// # use bililiveloom_danmaku::DanmakuSegmentCoordinator;
    /// # fn demo(coordinator: &DanmakuSegmentCoordinator) {
    /// // A bare bool is not an explicit probe result.
    /// let _ = coordinator.accept_segment(1, 1_000, true);
    /// # }
    /// ```
    pub fn accept_segment(
        &self,
        seq: u64,
        closed_tick_ms: u64,
        media: SegmentMediaProbe,
    ) -> Result<(), CoordinatorError> {
        let mut state = self.lock();
        if state.ended {
            return Err(CoordinatorError::SessionEnded);
        }
        state.update_last_tick(closed_tick_ms);
        let Some(segment) = state.open_segments.get(&seq) else {
            return Err(if state.terminal.contains_key(&seq) {
                CoordinatorError::SegmentAlreadyClosed(seq)
            } else {
                CoordinatorError::UnknownSegment(seq)
            });
        };
        // R4: a segment suppressed at open can never be resurrected at accept.
        let effective_media =
            segment.has_media && media == SegmentMediaProbe::MediaPresent;
        if state.target_seq == Some(seq) {
            state.target_seq = None;
        }
        if !effective_media {
            state.fail_segment_locked(
                seq,
                SegmentXmlFailure::EmptyMedia,
                closed_tick_ms,
                true,
            );
            return Ok(());
        }

        let mut segment = state
            .open_segments
            .remove(&seq)
            .expect("checked above");
        let Some(writer) = segment.writer.take() else {
            // A media-bearing open segment always creates its temp writer.
            state.finish_failed(
                segment,
                SegmentXmlFailure::Writer {
                    message: "segment has has_media=true but no temp XML writer".to_owned(),
                },
                closed_tick_ms,
                false,
            );
            return Ok(());
        };
        match writer.seal_document() {
            Ok(bytes) => {
                state.stats.flush_calls = state.stats.flush_calls.saturating_add(1);
                state.stats.sync_all_calls = state.stats.sync_all_calls.saturating_add(1);
                match promote_no_clobber(&segment.temp_path, &segment.final_xml_path) {
                    PromoteOutcome::Linked {
                        cleanup_error,
                        temp_retained,
                    } => state.finish_sealed(
                        segment,
                        bytes,
                        cleanup_error,
                        temp_retained,
                        closed_tick_ms,
                    ),
                    PromoteOutcome::AlreadyExists => state.finish_failed(
                        segment,
                        SegmentXmlFailure::FinalXmlExists,
                        closed_tick_ms,
                        false,
                    ),
                    PromoteOutcome::Io(error) => state.finish_failed(
                        segment,
                        SegmentXmlFailure::Seal {
                            message: format!("promote temp XML to final path: {error}"),
                        },
                        closed_tick_ms,
                        false,
                    ),
                }
                Ok(())
            }
            Err(error) => {
                state.finish_failed(
                    segment,
                    SegmentXmlFailure::Seal {
                        message: format!("seal XML document: {error}"),
                    },
                    closed_tick_ms,
                    false,
                );
                Ok(())
            }
        }
    }

    /// Reject a segment (video failure/missing/empty decided by the caller):
    /// remove the temp, discard/count its rows, never publish a final XML and
    /// never re-home its rows. `closed_tick_ms` is the last tick observed by the
    /// coordinator (from events/opens/ticks/accepts). The terminal
    /// `Failed(Rejected)` record is delivered exactly once by [`Self::drain_records`];
    /// this method returns only `Ok(())`/`Err`.
    pub fn reject_segment(
        &self,
        seq: u64,
        reason: impl Into<String>,
    ) -> Result<(), CoordinatorError> {
        let mut state = self.lock();
        let closed_tick_ms = state.last_tick_ms;
        state.reject(seq, closed_tick_ms, reason.into())
    }

    /// Reject a segment with an explicit closing tick. The terminal record is
    /// delivered only by [`Self::drain_records`].
    pub fn reject_segment_at(
        &self,
        seq: u64,
        closed_tick_ms: u64,
        reason: impl Into<String>,
    ) -> Result<(), CoordinatorError> {
        self.lock().reject(seq, closed_tick_ms, reason.into())
    }

    /// End the session: every still-open/draining segment is failed with
    /// [`SegmentXmlFailure::SessionEnded`] (temp removed, rows counted), the
    /// post-roll buffer is dropped/counted and the final counts are returned.
    /// The `Failed(SessionEnded)` records for those segments are queued for
    /// [`Self::drain_records`]. Idempotent: a second call returns the current
    /// summary and queues nothing.
    pub fn session_end(&self, end_tick_ms: u64) -> SessionSummary {
        self.lock().end_session(end_tick_ms)
    }

    /// Take all terminal `Sealed`/`Failed` records emitted since the last drain,
    /// in emission order. This is the **only** terminal-record delivery path:
    /// accept/reject return only their `Result`, and `record_for` is an
    /// inspection-only snapshot that consumes nothing. Each record is handed to
    /// exactly one drain (a second drain is empty).
    pub fn drain_records(&self) -> Vec<SegmentXmlRecord> {
        self.lock().pending_records.drain(..).collect()
    }

    /// Number of terminal records waiting to be drained.
    pub fn pending_record_count(&self) -> usize {
        self.lock().pending_records.len()
    }

    /// Terminal record for a seq, if it already sealed/failed. Inspection-only:
    /// it is a snapshot, does **not** consume the exactly-once delivery queue
    /// and must not be used to emit the future `DanmakuFileClosed` event. It is
    /// useful before draining and after a writer failure when a later
    /// accept/reject call returns `SegmentAlreadyClosed`.
    pub fn record_for(&self, seq: u64) -> Option<SegmentXmlRecord> {
        self.lock().terminal.get(&seq).cloned()
    }

    /// Current session counters (cheap snapshot; no file I/O beyond what the
    /// stats already contain).
    pub fn stats(&self) -> SessionStats {
        self.lock().stats_snapshot()
    }

    /// Current summary (`stats` + `succeeded`). Safe before or after
    /// `session_end`; `session_end` additionally discards open segments/post-roll
    /// buffer.
    pub fn summary(&self) -> SessionSummary {
        self.lock().summary()
    }
}

fn path_exists(path: &Path) -> Result<bool, CoordinatorError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(io_error("inspect XML path", source)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{RawRetention, ReceiveStamp, parse_notification};

    const UNIX: i64 = 1_767_000_000_000;

    fn unit_options() -> SessionCaptureOptions {
        SessionCaptureOptions::new(
            5_440,
            "unit-session",
            DanmakuCaptureOptions {
                chat: true,
                gift: true,
                super_chat: true,
                guard: true,
                room_changes: true,
                server_timestamp: true,
                raw: false,
            },
        )
    }

    fn chat_event(tick: u64) -> DanmakuEvent {
        let json = serde_json::json!({
            "cmd": "DANMU_MSG",
            "info": [[0, 1, 25, 16_777_215u32, UNIX], format!("message-{tick}"), [1, "u"]]
        })
        .to_string();
        parse_notification(
            json.as_bytes(),
            &ReceiveStamp::new(tick, UNIX + tick as i64).with_transport(1, tick),
            RawRetention::off(),
        )
        .into_event()
        .expect("chat fixture")
    }

    fn open_unit(
        coordinator: &DanmakuSegmentCoordinator,
        dir: &tempfile::TempDir,
        binding: &str,
        seq: u64,
        tick: u64,
    ) -> SegmentOpened {
        let video = dir.path().join(format!("{binding}.mp4"));
        coordinator
            .open_segment(
                SegmentOpen::new(binding, seq, 0, video, tick, UNIX + tick as i64),
            )
            .expect("open unit segment")
    }

    fn assert_balanced(stats: &SessionStats) {
        assert_eq!(
            stats.events_received,
            stats.accepted
                + stats.duplicates_suppressed
                + stats.filtered_disabled_kind
                + stats.ignored_non_recordable
        );
        assert_eq!(
            stats.accepted,
            stats.written_total
                + stats.pending_rows
                + stats.buffered_rows
                + stats.dropped_buffer_overflow_rows
                + stats.dropped_unassigned_at_end_rows
                + stats.dropped_rejected_segment_rows
                + stats.dropped_empty_segment_rows
                + stats.dropped_writer_failed_rows
                + stats.dropped_session_end_rows
        );
    }

    #[test]
    fn bounded_counter_maps_evict_oldest_prune_expired_and_consume_multiplicity() {
        let mut map = BoundedCounterMap::new(2);
        map.add("a", 1, 100, None);
        map.add("b", 1, 200, Some(5));
        map.add("c", 2, 300, Some(7));
        assert_eq!(map.len(), 2);
        assert!(!map.contains("a"), "oldest entry must be evicted at the cap");
        assert!(map.contains("b") && map.contains("c"));
        assert_eq!(map.server_ts_if_valid("c", 300, 1_000), Some(Some(7)));
        assert!(map.take_one("c", 300, 1_000));
        assert!(map.take_one("c", 300, 1_000));
        assert!(
            !map.take_one("c", 300, 1_000),
            "multiplicity is consumed one occurrence at a time"
        );
        assert_eq!(
            map.server_ts_if_valid("b", 5_000, 1_000),
            None,
            "entries older than the window are not visible"
        );
        assert!(!map.take_one("b", 5_000, 1_000));

        // Snapshotting an epoch merges multiplicities into the replay map.
        let mut replay = BoundedCounterMap::new(4);
        let mut current = BoundedCounterMap::new(4);
        current.add("fp", 2, 100, Some(123));
        current.add("fp", 1, 150, Some(123));
        replay.merge_from(&current, 200, 1_000);
        assert_eq!(replay.server_ts_if_valid("fp", 200, 1_000), Some(Some(123)));
        assert!(replay.take_one("fp", 200, 1_000));
        assert!(replay.take_one("fp", 200, 1_000));
        assert!(replay.take_one("fp", 200, 1_000));
        assert!(!replay.take_one("fp", 200, 1_000));
    }

    #[test]
    fn row_write_failure_fails_segment_clears_target_and_retains_diagnostic_temp() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = DanmakuSegmentCoordinator::new(unit_options()).unwrap();
        let ack = open_unit(&coordinator, &dir, "row-fail", 1, 1_000);
        {
            let mut state = coordinator.lock();
            state
                .open_segments
                .get_mut(&1)
                .unwrap()
                .writer
                .as_mut()
                .unwrap()
                .fail_write_row = true;
        }
        let report = coordinator.on_event(chat_event(1_100));
        assert_eq!(
            report.disposition,
            EventDisposition::Assigned {
                segment_seq: 1,
                event_seq: 1
            }
        );
        assert!(report.segment_failed);
        let records = coordinator.drain_records();
        assert_eq!(records.len(), 1);
        // Exactly-once delivery: the drained record is gone from the queue but
        // remains available to the inspection accessor.
        assert_eq!(coordinator.pending_record_count(), 0);
        assert!(coordinator.drain_records().is_empty());
        assert_eq!(coordinator.record_for(1), Some(records[0].clone()));
        let record = &records[0];
        assert_eq!(record.state, SegmentXmlState::Failed);
        match &record.failure {
            Some(SegmentXmlFailure::Writer { message }) => {
                assert!(message.contains("write row"), "{message}");
                assert!(message.contains("injected write_row failure"), "{message}");
            }
            other => panic!("expected writer failure, got {other:?}"),
        }
        assert_eq!(record.rows, 1);
        assert_eq!(record.bytes, 0);
        assert!(record.temp_retained);
        assert!(!record.xml_path.exists());
        assert!(record.temp_path.exists());
        assert!(ack.temp_path.exists());
        let stats = coordinator.stats();
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.pending_rows, 0);
        assert_eq!(stats.dropped_writer_failed_rows, 1);
        assert_eq!(stats.failed_segments, 1);
        assert_eq!(stats.sealed_segments, 0);
        assert_balanced(&stats);

        // Target is cleared: the next event buffers for a later segment.
        assert_eq!(
            coordinator.on_event(chat_event(1_200)).disposition,
            EventDisposition::Buffered { event_seq: 2 }
        );
        assert!(matches!(
            coordinator.accept_segment(1, 1_300, SegmentMediaProbe::MediaPresent),
            Err(CoordinatorError::SegmentAlreadyClosed(1))
        ));
        let summary = coordinator.session_end(1_400);
        assert_eq!(summary.stats.dropped_unassigned_at_end_rows, 1);
        assert_eq!(summary.stats.failed_segments, 1);
        assert!(!summary.succeeded);
        assert_balanced(&summary.stats);
        // A terminal XML writer failure keeps its temp for diagnosis.
        assert!(ack.temp_path.exists());
        assert!(!ack.xml_path.exists());
        // A later session_end must not re-emit the writer-failure record.
        assert!(coordinator.drain_records().is_empty());
    }

    #[test]
    fn timer_flush_failure_fails_the_target_and_keeps_the_temp() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = DanmakuSegmentCoordinator::new(unit_options()).unwrap();
        let ack = open_unit(&coordinator, &dir, "flush-fail", 1, 1_000);
        assert!(matches!(
            coordinator.on_event(chat_event(1_100)).disposition,
            EventDisposition::Assigned { .. }
        ));
        {
            let mut state = coordinator.lock();
            let writer = state
                .open_segments
                .get_mut(&1)
                .unwrap()
                .writer
                .as_mut()
                .unwrap();
            writer.fail_flush = true;
        }
        // The row was written at tick 1100 and the 1s timer is not due yet; no
        // real sleep is involved, tick(2000) makes the timer due.
        coordinator.tick(2_000);
        let records = coordinator.drain_records();
        assert_eq!(records.len(), 1);
        assert_eq!(coordinator.pending_record_count(), 0);
        assert!(coordinator.drain_records().is_empty());
        assert_eq!(coordinator.record_for(1), Some(records[0].clone()));
        let record = &records[0];
        assert_eq!(record.state, SegmentXmlState::Failed);
        match &record.failure {
            Some(SegmentXmlFailure::Writer { message }) => {
                assert!(message.contains("flush XML"), "{message}");
                assert!(message.contains("injected flush failure"), "{message}");
            }
            other => panic!("expected flush failure, got {other:?}"),
        }
        assert_eq!(record.rows, 1);
        assert!(record.temp_retained);
        assert!(record.temp_path.exists());
        assert!(!record.xml_path.exists());
        let stats = coordinator.stats();
        assert_eq!(stats.dropped_writer_failed_rows, 1);
        assert_eq!(stats.failed_segments, 1);
        assert_eq!(stats.pending_rows, 0);
        assert_balanced(&stats);
        assert!(matches!(
            coordinator.accept_segment(1, 2_100, SegmentMediaProbe::MediaPresent),
            Err(CoordinatorError::SegmentAlreadyClosed(1))
        ));
        // The failed target no longer receives rows.
        assert_eq!(
            coordinator.on_event(chat_event(2_200)).disposition,
            EventDisposition::Buffered { event_seq: 2 }
        );
        let summary = coordinator.session_end(2_300);
        assert_eq!(summary.stats.dropped_unassigned_at_end_rows, 1);
        assert!(!summary.succeeded);
        assert_balanced(&summary.stats);
        assert!(coordinator.drain_records().is_empty());
        let _ = ack;
    }

    #[test]
    fn retained_writer_failure_temp_is_diagnostic_only_and_never_a_final() {
        let dir = tempfile::tempdir().unwrap();
        let coordinator = DanmakuSegmentCoordinator::new(unit_options()).unwrap();
        let ack = open_unit(&coordinator, &dir, "writer-diag", 1, 1_000);
        // Write and flush one row, then make the next ~10 s sync_data timer fail.
        coordinator.on_event(chat_event(1_100));
        coordinator.tick(2_000);
        {
            let mut state = coordinator.lock();
            state
                .open_segments
                .get_mut(&1)
                .unwrap()
                .writer
                .as_mut()
                .unwrap()
                .fail_sync_data = true;
        }
        coordinator.tick(12_000);
        let records = coordinator.drain_records();
        assert_eq!(records.len(), 1);
        assert_eq!(coordinator.pending_record_count(), 0);
        assert!(coordinator.drain_records().is_empty());
        let record = coordinator
            .record_for(1)
            .expect("failed record stays inspectable");
        assert_eq!(record.state, SegmentXmlState::Failed);
        match &record.failure {
            Some(SegmentXmlFailure::Writer { message }) => {
                assert!(message.contains("sync_data XML"), "{message}");
                assert!(message.contains("injected sync_data failure"), "{message}");
            }
            other => panic!("expected writer sync_data failure, got {other:?}"),
        }
        assert_eq!(record.rows, 1);
        assert!(record.temp_retained);
        assert!(record.temp_path.exists());
        assert!(!record.xml_path.exists());
        assert!(!ack.xml_path.exists());
        let temp_before = fs::read(&record.temp_path).unwrap();
        assert!(String::from_utf8_lossy(&temp_before).contains("message-1100"));
        assert_balanced(&coordinator.stats());

        // The core store knows this binding is Failed(Writer). Recovery is told
        // so explicitly, so the temp may only be copied to a diagnostic
        // `.failed` sibling: never a normal final XML, and the source temp is
        // not rewritten or removed.
        let request = crate::RecoveryRequest::failed_diagnostic(
            &record.temp_path,
            &record.xml_path,
            crate::RecoveryBinding::new("unit-session", "writer-diag"),
        );
        let outcome = crate::recover_temp_xml(&request).unwrap();
        match outcome {
            crate::TempRecoveryOutcome::DiagnosticSalvaged {
                diagnostic_path,
                rows,
                ..
            } => {
                assert_eq!(
                    diagnostic_path,
                    PathBuf::from(format!("{}.failed", record.xml_path.display()))
                );
                assert_eq!(rows, 1);
                assert!(diagnostic_path.exists());
            }
            other => panic!("expected diagnostic salvage, got {other:?}"),
        }
        assert!(!record.xml_path.exists());
        assert_eq!(fs::read(&record.temp_path).unwrap(), temp_before);
    }

    #[test]
    fn open_temp_creation_failure_leaves_no_open_segment_or_record() {
        let dir = tempfile::tempdir().unwrap();
        // A file where the temp directory should be makes the create fail.
        fs::write(dir.path().join(TEMP_XML_DIR_NAME), b"not a directory").unwrap();
        let coordinator = DanmakuSegmentCoordinator::new(unit_options()).unwrap();
        let video = dir.path().join("blocked.mp4");
        let result = coordinator.open_segment(SegmentOpen::new(
            "blocked",
            1,
            0,
            &video,
            1_000,
            UNIX + 1_000,
        ));
        assert!(matches!(result, Err(CoordinatorError::Io { .. })));
        assert_eq!(coordinator.pending_record_count(), 0);
        assert_eq!(coordinator.record_for(1), None);
        assert!(!dir.path().join("blocked.xml").exists());
        // No target exists after the failed open, so the next event buffers.
        assert_eq!(
            coordinator.on_event(chat_event(1_100)).disposition,
            EventDisposition::Buffered { event_seq: 1 }
        );
        let stats = coordinator.stats();
        assert_eq!(stats.accepted, 1);
        assert_eq!(stats.failed_segments, 0);
        assert_eq!(stats.sealed_segments, 0);
        assert_balanced(&stats);
    }

    #[test]
    fn options_validation_rejects_empty_session_and_negative_window() {
        let mut options = unit_options();
        options.session_id = "  ".to_owned();
        assert!(matches!(
            DanmakuSegmentCoordinator::new(options),
            Err(CoordinatorError::InvalidOptions(_))
        ));
        let mut options = unit_options();
        options.replay_window_ms = -1;
        assert!(matches!(
            DanmakuSegmentCoordinator::new(options),
            Err(CoordinatorError::InvalidOptions(_))
        ));
    }
}
