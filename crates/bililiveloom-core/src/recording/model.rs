//! Recording entities and their checked state transitions.
//!
//! The structs are plain data (serde-friendly) and every lifecycle change goes
//! through a method returning [`Result<(), TransitionError>`]. Terminal states
//! never transition again; retries are new attempts, not re-opened ones.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fmt;

use super::config::RoomOverrides;
use super::config::AttemptConfigSnapshot;
use crate::models::RecorderEngine;

fn utc_now() -> DateTime<Utc> {
    Utc::now()
}

/// Engine family recorded on an attempt. Mirrors, but is not limited to, the
/// engines exposed by the current settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum EngineKind {
    Ffmpeg,
    /// BililiveRecorder-sourced attempts: external BililiveRecorder WebHook
    /// events and historical records from the removed built-in v2 engine. Also
    /// the historical default for records that omit `engine`.
    #[default]
    Bililive,
    Mesio,
    /// Embedded BililiveRecorder FLV engine (in-process). The historical name
    /// is retained for serialized recording history compatibility.
    BililiveFlv,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Bililive => "bililive",
            Self::Mesio => "mesio",
            Self::BililiveFlv => "bililive_flv",
        }
    }
}

impl From<RecorderEngine> for EngineKind {
    fn from(value: RecorderEngine) -> Self {
        match value {
            RecorderEngine::BililiveFlv => Self::BililiveFlv,
            RecorderEngine::Ffmpeg => Self::Ffmpeg,
            RecorderEngine::Mesio => Self::Mesio,
        }
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A rejected state transition. `from`/`to` are lowercase state names; an
/// optional `reason` explains preconditions that are not about the state pair
/// itself (for example "closed with zero bytes"). `reason` is omitted from
/// serialized forms because this type is not persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransitionError {
    pub entity: &'static str,
    pub from: &'static str,
    pub to: &'static str,
    pub reason: Option<&'static str>,
}

impl TransitionError {
    fn new(entity: &'static str, from: &'static str, to: &'static str) -> Self {
        Self {
            entity,
            from,
            to,
            reason: None,
        }
    }

    fn because(
        entity: &'static str,
        from: &'static str,
        to: &'static str,
        reason: &'static str,
    ) -> Self {
        Self {
            entity,
            from,
            to,
            reason: Some(reason),
        }
    }
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid {} transition: {} -> {}",
            self.entity, self.from, self.to
        )?;
        if let Some(reason) = self.reason {
            write!(f, " ({reason})")?;
        }
        Ok(())
    }
}

impl std::error::Error for TransitionError {}

// ---------------------------------------------------------------------------
// Room pool
// ---------------------------------------------------------------------------

/// Per-live skip marker written when the user stops a recording while the
/// room's auto-record switch is on. It suppresses auto-starting only that
/// live; a new live, a confirmed offline state, re-enabling auto-record or an
/// explicit manual start clears it. `live_started_at = None` means the live
/// identity was unknown, so the marker applies to any live until cleared.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedLive {
    #[serde(default)]
    pub live_started_at: Option<DateTime<Utc>>,
    pub skipped_at: DateTime<Utc>,
}

/// A pooled room. `overrides` is the room layer of recording configuration;
/// every field left `None` inherits from the platform/global layer.
///
/// JSON is backward compatible with the old `ffmpeg-rooms.json` /
/// `v2-rooms.json` rows (`room_id`, `auto_record`, `name`, `title`); all other
/// fields default.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Room {
    pub room_id: u32,
    /// Authoritative per-room automatic-recording switch. `true`: a live poll
    /// auto-starts recording; `false`: no auto start (manual starts are still
    /// allowed). Every room is always polled and notified.
    pub auto_record: bool,
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub uid: u64,
    #[serde(default)]
    pub short_id: u32,
    #[serde(default)]
    pub area: String,
    #[serde(default)]
    pub cover: String,
    #[serde(default)]
    pub overrides: RoomOverrides,
    #[serde(default = "utc_now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "utc_now")]
    pub updated_at: DateTime<Utc>,
    /// Current-live skip marker from the recording switch. `None` = no skip.
    #[serde(default)]
    pub skip_live: Option<SkippedLive>,
}

impl Default for Room {
    fn default() -> Self {
        let now = utc_now();
        Self {
            room_id: 0,
            auto_record: false,
            name: String::new(),
            title: String::new(),
            uid: 0,
            short_id: 0,
            area: String::new(),
            cover: String::new(),
            overrides: RoomOverrides::default(),
            created_at: now,
            updated_at: now,
            skip_live: None,
        }
    }
}

impl Room {
    pub fn new(room_id: u32, auto_record: bool, now: DateTime<Utc>) -> Self {
        Self {
            room_id,
            auto_record,
            created_at: now,
            updated_at: now,
            ..Self::default()
        }
    }

    /// Refresh cached metadata and bump `updated_at` when something changed.
    pub fn update_metadata(
        &mut self,
        name: &str,
        title: &str,
        uid: u64,
        short_id: u32,
        area: &str,
        cover: &str,
        now: DateTime<Utc>,
    ) -> bool {
        let changed = self.name != name
            || self.title != title
            || self.uid != uid
            || self.short_id != short_id
            || self.area != area
            || self.cover != cover;
        if changed {
            self.name = name.to_string();
            self.title = title.to_string();
            self.uid = uid;
            self.short_id = short_id;
            self.area = area.to_string();
            self.cover = cover.to_string();
            self.updated_at = now;
        }
        changed
    }
}

// ---------------------------------------------------------------------------
// LiveSession
// ---------------------------------------------------------------------------

/// A single broadcast session. At most one session per room may be non-ended;
/// that invariant is enforced by the caller (store/manager), not by `Room`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LiveSessionState {
    #[default]
    Live,
    /// Offline was suspected; the session can still resume within grace.
    Ending,
    Ended,
}

impl LiveSessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Ending => "ending",
            Self::Ended => "ended",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Ended)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveEndReason {
    Offline,
    Replaced,
    UserStopped,
    Interrupted,
    LegacyImport,
}

impl LiveEndReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Replaced => "replaced",
            Self::UserStopped => "user_stopped",
            Self::Interrupted => "interrupted",
            Self::LegacyImport => "legacy_import",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveSession {
    pub id: String,
    pub room_id: u32,
    #[serde(default)]
    pub room_name: String,
    #[serde(default)]
    pub title: String,
    pub state: LiveSessionState,
    #[serde(default = "utc_now")]
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub end_reason: Option<LiveEndReason>,
    #[serde(default)]
    pub attempts: Vec<String>,
    #[serde(default)]
    pub media_files: Vec<String>,
    /// Session-bound danmaku capture child of this live session. `None` when
    /// danmaku capture was disabled when the LiveSession started. A session
    /// has at most one `DanmakuSession`; it may have many bindings.
    #[serde(default)]
    pub danmaku_session: Option<String>,
    #[serde(default = "utc_now")]
    pub created_at: DateTime<Utc>,
    #[serde(default = "utc_now")]
    pub updated_at: DateTime<Utc>,
}

impl Default for LiveSession {
    fn default() -> Self {
        let now = utc_now();
        Self {
            id: String::new(),
            room_id: 0,
            room_name: String::new(),
            title: String::new(),
            state: LiveSessionState::Live,
            started_at: now,
            ended_at: None,
            end_reason: None,
            attempts: Vec::new(),
            media_files: Vec::new(),
            danmaku_session: None,
            created_at: now,
            updated_at: now,
        }
    }
}

impl LiveSession {
    pub fn start(
        id: impl Into<String>,
        room_id: u32,
        started_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            room_id,
            state: LiveSessionState::Live,
            started_at,
            ended_at: None,
            end_reason: None,
            created_at: started_at,
            updated_at: started_at,
            ..Self::default()
        }
    }

    /// Offline was suspected. Only a currently live session can enter grace.
    pub fn mark_ending(&mut self, now: DateTime<Utc>) -> Result<(), TransitionError> {
        if self.state != LiveSessionState::Live {
            return Err(TransitionError::new(
                "LiveSession",
                self.state.as_str(),
                "ending",
            ));
        }
        self.state = LiveSessionState::Ending;
        self.updated_at = now;
        Ok(())
    }

    /// The stream resumed within the grace window.
    pub fn resume(&mut self, now: DateTime<Utc>) -> Result<(), TransitionError> {
        if self.state != LiveSessionState::Ending {
            return Err(TransitionError::new(
                "LiveSession",
                self.state.as_str(),
                "live",
            ));
        }
        self.state = LiveSessionState::Live;
        self.updated_at = now;
        Ok(())
    }

    /// End the session. Allowed from both `Live` and `Ending`; `Ended` is final.
    pub fn end(
        &mut self,
        reason: LiveEndReason,
        now: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if self.state == LiveSessionState::Ended {
            return Err(TransitionError::new(
                "LiveSession",
                self.state.as_str(),
                "ended",
            ));
        }
        self.state = LiveSessionState::Ended;
        self.ended_at = Some(now);
        self.end_reason = Some(reason);
        self.updated_at = now;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// RecordingAttempt
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptTrigger {
    Auto,
    Manual,
    Retry,
    /// An explicit fallback, e.g. HTTPS stream -> HTTP retry.
    Fallback,
}

impl AttemptTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Retry => "retry",
            Self::Fallback => "fallback",
        }
    }
}

impl Default for AttemptTrigger {
    fn default() -> Self {
        Self::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttemptState {
    /// Resolving the stream and spawning the engine.
    #[default]
    Preparing,
    /// The engine is running.
    Running,
    /// A stop was requested and the engine is being shut down.
    Stopping,
    /// The engine has exited; files are being validated/finalized.
    Finalizing,
    Completed,
    Failed,
    Cancelled,
}

impl AttemptState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Finalizing => "finalizing",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

/// Why an attempt's run ended. The classification of success/failure lives in
/// [`AttemptState`]; this records the cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptEndCause {
    EngineExited,
    StreamEnded,
    UserStopped,
    OutputRotated,
    StartFailed,
    NoMedia,
    Stalled,
    Interrupted,
}

impl AttemptEndCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::EngineExited => "engine_exited",
            Self::StreamEnded => "stream_ended",
            Self::UserStopped => "user_stopped",
            Self::OutputRotated => "output_rotated",
            Self::StartFailed => "start_failed",
            Self::NoMedia => "no_media",
            Self::Stalled => "stalled",
            Self::Interrupted => "interrupted",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AttemptError {
    pub message: String,
    pub retryable: bool,
    #[serde(default)]
    pub kind: Option<String>,
}

impl AttemptError {
    pub fn new(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            message: message.into(),
            retryable,
            kind: None,
        }
    }

    pub fn interrupted(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
            kind: Some("interrupted".into()),
        }
    }

    /// An error classified with a stable failure kind (`offline`,
    /// `stream_expired`, `auth`, `network`, `engine`, `start_failed`,
    /// `unknown`). Older records and the interrupted kind carry no recognised
    /// code and report `None`.
    pub fn classified(
        kind: crate::recording::failure::FailureKind,
        message: impl Into<String>,
        retryable: bool,
    ) -> Self {
        Self {
            message: message.into(),
            retryable,
            kind: Some(kind.as_str().into()),
        }
    }

    pub fn failure_kind(&self) -> Option<crate::recording::failure::FailureKind> {
        self.kind
            .as_deref()
            .and_then(crate::recording::failure::FailureKind::from_code)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordingAttempt {
    pub id: String,
    pub session_id: String,
    pub room_id: u32,
    pub seq: u32,
    pub trigger: AttemptTrigger,
    /// Engine requested by the room/global configuration. `None` in records
    /// written before per-room engine routing; readers then treat `engine` as
    /// both requested and actual.
    #[serde(default)]
    pub requested_engine: Option<EngineKind>,
    pub engine: EngineKind,
    /// Stable trigger code plus detail when this attempt is the one-time FFmpeg
    /// fallback for its fault chain. `None` for a normal (non-fallback) attempt.
    #[serde(default)]
    pub fallback_reason: Option<String>,
    pub state: AttemptState,
    #[serde(default = "utc_now")]
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub end_cause: Option<AttemptEndCause>,
    #[serde(default)]
    pub error: Option<AttemptError>,
    #[serde(default)]
    pub media_files: Vec<String>,
    /// Non-fatal per-attempt notices, such as a failed per-part remux that
    /// skipped one Size segment. Empty for old records.
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub retry_of: Option<String>,
    /// Content/recording configuration frozen when this attempt's recording
    /// session started. Old records deserialize as `None` and are never
    /// validated or used to resume work; it is historical evidence and UI
    /// display only. Fallback attempts of the same session carry the parent
    /// snapshot verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<AttemptConfigSnapshot>,
}

impl Default for RecordingAttempt {
    fn default() -> Self {
        Self {
            id: String::new(),
            session_id: String::new(),
            room_id: 0,
            seq: 0,
            trigger: AttemptTrigger::Auto,
            requested_engine: None,
            engine: EngineKind::default(),
            fallback_reason: None,
            state: AttemptState::Preparing,
            created_at: utc_now(),
            started_at: None,
            ended_at: None,
            end_cause: None,
            error: None,
            media_files: Vec::new(),
            warnings: Vec::new(),
            retry_of: None,
            config: None,
        }
    }
}

impl RecordingAttempt {
    pub fn new(
        id: impl Into<String>,
        session_id: impl Into<String>,
        room_id: u32,
        seq: u32,
        trigger: AttemptTrigger,
        engine: EngineKind,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            room_id,
            seq,
            trigger,
            engine,
            requested_engine: None,
            fallback_reason: None,
            state: AttemptState::Preparing,
            created_at: now,
            ..Self::default()
        }
    }

    /// Engine/process is now running. Only a preparing attempt can start.
    pub fn mark_running(&mut self, now: DateTime<Utc>) -> Result<(), TransitionError> {
        if self.state != AttemptState::Preparing {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "running",
            ));
        }
        self.state = AttemptState::Running;
        self.started_at = Some(now);
        Ok(())
    }

    /// A stop was requested while the engine is running.
    pub fn request_stop(&mut self) -> Result<(), TransitionError> {
        if self.state != AttemptState::Running {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "stopping",
            ));
        }
        self.state = AttemptState::Stopping;
        Ok(())
    }

    /// The engine exited (normally or not); output finalization starts.
    pub fn begin_finalizing(
        &mut self,
        cause: AttemptEndCause,
        now: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if !matches!(self.state, AttemptState::Running | AttemptState::Stopping) {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "finalizing",
            ));
        }
        self.state = AttemptState::Finalizing;
        self.end_cause = Some(cause);
        self.ended_at = Some(now);
        Ok(())
    }

    /// Output validation finished and the attempt produced usable media.
    ///
    /// `closed_media` is the number of owned media files that are already in
    /// [`MediaFileState::Closed`]. A completed attempt must have at least one;
    /// an attempt without closed output is a failure or a cancellation, not a
    /// completion. The store additionally verifies the actual media/owner
    /// relationship.
    pub fn complete(
        &mut self,
        closed_media: usize,
        now: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if self.state != AttemptState::Finalizing {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "completed",
            ));
        }
        if closed_media == 0 {
            return Err(TransitionError::because(
                "RecordingAttempt",
                self.state.as_str(),
                "completed",
                "at least one closed owned media file is required",
            ));
        }
        self.state = AttemptState::Completed;
        self.ended_at.get_or_insert(now);
        Ok(())
    }

    /// The attempt failed while preparing or while finalizing its output.
    pub fn fail(
        &mut self,
        cause: AttemptEndCause,
        error: AttemptError,
        now: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if !matches!(self.state, AttemptState::Preparing | AttemptState::Finalizing) {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "failed",
            ));
        }
        self.state = AttemptState::Failed;
        self.end_cause = Some(cause);
        self.error = Some(error);
        self.ended_at.get_or_insert(now);
        Ok(())
    }

    /// Cancelled before the engine ever started.
    pub fn cancel(&mut self, now: DateTime<Utc>) -> Result<(), TransitionError> {
        if self.state != AttemptState::Preparing {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "cancelled",
            ));
        }
        self.state = AttemptState::Cancelled;
        self.end_cause = Some(AttemptEndCause::UserStopped);
        self.ended_at.get_or_insert(now);
        Ok(())
    }

    /// External interruption (app shutdown, crash recovery) from any
    /// non-terminal state. Idempotence is the caller's job: terminal attempts
    /// are rejected here and must be left untouched.
    pub fn interrupt(
        &mut self,
        message: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if self.state.is_terminal() {
            return Err(TransitionError::new(
                "RecordingAttempt",
                self.state.as_str(),
                "failed",
            ));
        }
        self.state = AttemptState::Failed;
        self.end_cause = Some(AttemptEndCause::Interrupted);
        self.error = Some(AttemptError::interrupted(message));
        self.ended_at.get_or_insert(now);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// MediaFile
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum MediaFileOwner {
    Attempt(String),
}

impl MediaFileOwner {
    pub fn attempt(id: impl Into<String>) -> Self {
        Self::Attempt(id.into())
    }
}

impl Default for MediaFileOwner {
    fn default() -> Self {
        Self::Attempt(String::new())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MediaFileKind {
    #[default]
    Video,
    Danmaku,
    Cover,
}

impl MediaFileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Danmaku => "danmaku",
            Self::Cover => "cover",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MediaFileState {
    #[default]
    Opening,
    Writing,
    Finalizing,
    Closed,
    Failed,
    Missing,
}

impl MediaFileState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Opening => "opening",
            Self::Writing => "writing",
            Self::Finalizing => "finalizing",
            Self::Closed => "closed",
            Self::Failed => "failed",
            Self::Missing => "missing",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Closed | Self::Failed | Self::Missing)
    }
}

/// A verified manual remux. Older recordings have no cleanup authorization.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecoveryReceipt {
    pub source: String,
    pub source_size: u64,
    pub source_modified: std::time::SystemTime,
    pub output_modified: std::time::SystemTime,
    pub source_created: Option<std::time::SystemTime>,
    pub output_created: Option<std::time::SystemTime>,
}

/// One physical output file owned by an attempt: a video segment, its
/// same-base danmaku XML sidecar, or a cover.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_digest: Option<[u8;32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryReceipt>,
    pub id: String,
    pub session_id: String,
    pub owner: MediaFileOwner,
    pub kind: MediaFileKind,
    pub state: MediaFileState,
    pub path: String,
    #[serde(default)]
    pub relative_path: String,
    #[serde(default = "utc_now")]
    pub opened_at: DateTime<Utc>,
    #[serde(default)]
    pub closed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    #[serde(default)]
    pub error: Option<String>,
    /// Zero-based part ordinal for segmented recordings. `None` for
    /// single-file Off outputs and records written before segmentation was
    /// tracked in the domain model.
    #[serde(default)]
    pub segment_index: Option<u32>,
}

impl Default for MediaFile {
    fn default() -> Self {
        Self {
            cover_digest: None,
            recovery: None,
            id: String::new(),
            session_id: String::new(),
            owner: MediaFileOwner::default(),
            kind: MediaFileKind::Video,
            state: MediaFileState::Opening,
            path: String::new(),
            relative_path: String::new(),
            opened_at: utc_now(),
            closed_at: None,
            size_bytes: 0,
            duration_seconds: None,
            error: None,
            segment_index: None,
        }
    }
}

impl MediaFile {
    pub fn new(
        id: impl Into<String>,
        session_id: impl Into<String>,
        owner: MediaFileOwner,
        kind: MediaFileKind,
        path: impl Into<String>,
        relative_path: impl Into<String>,
        now: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            owner,
            kind,
            state: MediaFileState::Opening,
            path: path.into(),
            relative_path: relative_path.into(),
            opened_at: now,
            ..Self::default()
        }
    }

    /// First bytes were observed at the path.
    pub fn mark_writing(&mut self) -> Result<(), TransitionError> {
        if self.state != MediaFileState::Opening {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "writing",
            ));
        }
        self.state = MediaFileState::Writing;
        Ok(())
    }

    /// The owning engine/capture finished writing; validation may follow.
    pub fn begin_finalizing(&mut self) -> Result<(), TransitionError> {
        if !matches!(self.state, MediaFileState::Opening | MediaFileState::Writing) {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "finalizing",
            ));
        }
        self.state = MediaFileState::Finalizing;
        Ok(())
    }

    /// File is closed and its on-disk size has been observed. A closed media
    /// file must be non-empty; `size_bytes == 0` is rejected and leaves the
    /// file in `Finalizing` so the caller can mark it failed (or missing).
    pub fn close(
        &mut self,
        now: DateTime<Utc>,
        size_bytes: u64,
        duration_seconds: Option<f64>,
    ) -> Result<(), TransitionError> {
        if self.state != MediaFileState::Finalizing {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "closed",
            ));
        }
        if size_bytes == 0 {
            return Err(TransitionError::because(
                "MediaFile",
                self.state.as_str(),
                "closed",
                "media file is empty",
            ));
        }
        self.state = MediaFileState::Closed;
        self.closed_at = Some(now);
        self.size_bytes = size_bytes;
        if duration_seconds.is_some() {
            self.duration_seconds = duration_seconds;
        }
        self.error = None;
        Ok(())
    }

    /// File failed before or while being finalized.
    pub fn fail(
        &mut self,
        now: DateTime<Utc>,
        message: impl Into<String>,
    ) -> Result<(), TransitionError> {
        if self.state.is_terminal() {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "failed",
            ));
        }
        self.state = MediaFileState::Failed;
        self.closed_at.get_or_insert(now);
        self.error = Some(message.into());
        Ok(())
    }

    /// The file was expected but is not present on disk.
    pub fn mark_missing(
        &mut self,
        now: DateTime<Utc>,
        message: impl Into<String>,
    ) -> Result<(), TransitionError> {
        if self.state != MediaFileState::Finalizing {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "missing",
            ));
        }
        self.state = MediaFileState::Missing;
        self.closed_at.get_or_insert(now);
        self.error = Some(message.into());
        Ok(())
    }

    /// A finalized row's file disappeared after it had already been closed.
    ///
    /// A size-split part can be published and closed (and its row counted as
    /// valid output), then the final file is deleted or quarantined before the
    /// next reconciliation or finalization. Such a `Closed` row must not keep
    /// counting as valid media: move it to `Missing` so summaries and history
    /// reflect that the output no longer exists. `Finalizing` is accepted too
    /// so callers that re-stat just before completing can use one transition.
    pub fn mark_missing_after_close(
        &mut self,
        now: DateTime<Utc>,
        message: impl Into<String>,
    ) -> Result<(), TransitionError> {
        if !matches!(
            self.state,
            MediaFileState::Finalizing | MediaFileState::Closed
        ) {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "missing",
            ));
        }
        self.state = MediaFileState::Missing;
        self.closed_at.get_or_insert(now);
        self.size_bytes = 0;
        self.error = Some(message.into());
        Ok(())
    }

    /// Invalidate a finalized row after its paired file was lost. Used for the
    /// same-base XML row of a sealed binding whose video segment disappeared:
    /// a `Closed` XML row can no longer back a `Sealed` binding without a
    /// Closed video, so the row becomes `Failed` (state terminal, no size
    /// counted). The physical file is not touched here.
    pub fn fail_after_close(
        &mut self,
        now: DateTime<Utc>,
        message: impl Into<String>,
    ) -> Result<(), TransitionError> {
        if !matches!(
            self.state,
            MediaFileState::Finalizing | MediaFileState::Closed
        ) {
            return Err(TransitionError::new(
                "MediaFile",
                self.state.as_str(),
                "failed",
            ));
        }
        self.state = MediaFileState::Failed;
        self.closed_at.get_or_insert(now);
        self.size_bytes = 0;
        self.error = Some(message.into());
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Session-bound danmaku capture
// ---------------------------------------------------------------------------

/// Frozen content switches for one session-bound `DanmakuSession`. Resolved
/// once at LiveSession start from the room's effective `RoomOverrides` danmaku
/// fields, each inheriting the global `Settings.recorder_danmaku_*` switch
/// when unset (R11/R12/R15). Global changes apply from the next LiveSession.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DanmakuCaptureOptions {
    pub chat: bool,
    pub gift: bool,
    pub super_chat: bool,
    pub guard: bool,
    pub room_changes: bool,
    pub server_timestamp: bool,
    pub raw: bool,
}

impl Default for DanmakuCaptureOptions {
    fn default() -> Self {
        Self {
            chat: false,
            gift: false,
            super_chat: false,
            guard: false,
            room_changes: false,
            server_timestamp: true,
            raw: false,
        }
    }
}

impl DanmakuCaptureOptions {
    /// Timestamps and raw payloads only modify rows of selected kinds.
    pub fn has_content(&self) -> bool {
        self.chat || self.gift || self.super_chat || self.guard || self.room_changes
    }
}

/// Transport health of a `DanmakuSession`. Once the transport fatally stops,
/// the session stays `Stopped` while the actor still creates (empty) XML files
/// for later accepted video segments until the LiveSession ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DanmakuSessionState {
    #[default]
    Connecting,
    Receiving,
    Reconnecting,
    Stopped,
}

impl DanmakuSessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Receiving => "receiving",
            Self::Reconnecting => "reconnecting",
            Self::Stopped => "stopped",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Stopped)
    }
}

/// Why a `DanmakuSession` stopped. `SessionEnded`/`Interrupted`/`Disabled` are
/// caused by the video LiveSession; the others are transport/writer failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DanmakuSessionStopReason {
    SessionEnded,
    Disabled,
    Interrupted,
    AuthFailed,
    TransportExhausted,
    WriterFailed,
    StartFailed,
}

impl DanmakuSessionStopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionEnded => "session_ended",
            Self::Disabled => "disabled",
            Self::Interrupted => "interrupted",
            Self::AuthFailed => "auth_failed",
            Self::TransportExhausted => "transport_exhausted",
            Self::WriterFailed => "writer_failed",
            Self::StartFailed => "start_failed",
        }
    }
}

/// Where a segment's XML anchor tick came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DanmakuAnchorQuality {
    /// An engine callback observed the file open (embedded PartOpened).
    Callback,
    /// The anchor came from a validated filesystem creation time.
    FileCreation,
    /// Only a later observation (first bytes / part close) is available.
    #[default]
    Observed,
}

/// Per-kind row counters persisted on bindings and sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DanmakuKindCounts {
    pub chat: u64,
    pub gift: u64,
    pub super_chat: u64,
    pub guard: u64,
    pub room_change: u64,
}

impl DanmakuKindCounts {
    pub fn total(&self) -> u64 {
        self.chat
            .saturating_add(self.gift)
            .saturating_add(self.super_chat)
            .saturating_add(self.guard)
            .saturating_add(self.room_change)
    }
}

/// Checkpointed session counters. They are a snapshot of the ordered segment
/// coordinator's counters (taken at transitions and periodically while the
/// session runs). A crash may lose the last un-checkpointed increments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DanmakuSessionCounters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_received_unix_ms: Option<i64>,
    pub events_received: u64,
    pub accepted: u64,
    pub duplicates_suppressed: u64,
    pub filtered_disabled_kind: u64,
    pub ignored_non_recordable: u64,
    pub by_kind: DanmakuKindCounts,
    pub written_total: u64,
    pub bytes_written: u64,
    pub sealed_segments: u64,
    pub failed_segments: u64,
    pub buffered_rows: u64,
    pub pending_rows: u64,
    pub dropped_buffer_overflow_rows: u64,
    pub dropped_unassigned_at_end_rows: u64,
    pub dropped_rejected_segment_rows: u64,
    pub dropped_empty_segment_rows: u64,
    pub dropped_writer_failed_rows: u64,
    pub dropped_session_end_rows: u64,
    /// Transport→dispatcher handoff rows dropped because the bounded ingress
    /// ring was full while the ordered actor was busy (drop-oldest overload
    /// policy; newest rows are kept). Runtime-only overlay, checkpointed with
    /// the other counters.
    pub dropped_transport_overflow_events: u64,
}

/// Authentication mode of one session-bound danmaku capture, persisted on the
/// `DanmakuSession` row.
///
/// `Anonymous` is the default and the legacy value: older stores persisted the
/// plain string `"anonymous"` in the `auth` field, which deserializes into this
/// variant. `Degraded` means the session started (or fell back) anonymous
/// because the explicitly selected account's credentials were unavailable or
/// rejected; once degraded a session never reports authenticated again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DanmakuAuthMode {
    #[default]
    Anonymous,
    Authenticated,
    Degraded,
}

impl DanmakuAuthMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anonymous => "anonymous",
            Self::Authenticated => "authenticated",
            Self::Degraded => "degraded",
        }
    }
}

/// Fixed, non-secret reason persisted when the selected account could not be
/// resolved or its credential file could not be loaded at session start
/// (unknown/unusable account, missing/oversized/malformed/UID-mismatched file,
/// unavailable config directory, ...). The session runs anonymous.
pub const DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE: &str = "credential_unavailable";

/// Fixed, non-secret reason persisted when the transport fell back from an
/// authenticated attempt to anonymous after a token fetch or auth failure.
pub const DANMAKU_AUTH_DEGRADED_AUTH_FAILED: &str = "auth_failed";

/// Non-secret authentication metadata for one `DanmakuSession`: what gets
/// copied from the session-start credential lease onto the persisted row.
/// Credential material is never part of this type.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DanmakuAuthSnapshot {
    pub mode: DanmakuAuthMode,
    /// Application-side account id (never the cookie or the provider key).
    pub account_id: Option<String>,
    /// Display label captured at session start.
    pub account_label: Option<String>,
    /// First degrade reason; never cleared once set.
    pub degraded_reason: Option<String>,
}

impl DanmakuAuthSnapshot {
    pub fn anonymous() -> Self {
        Self::default()
    }
}

/// One danmaku transport/coordinator session, a 1:1 child of a `LiveSession`.
/// It exists for the whole live session across all attempts and only its
/// transport reconnects on failure (R1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DanmakuSession {
    pub id: String,
    /// `LiveSession.id`; never empty.
    pub session_id: String,
    pub room_id: u32,
    /// Transport health only; see [`DanmakuSessionState`].
    pub state: DanmakuSessionState,
    /// Frozen content switches for this LiveSession.
    pub options: DanmakuCaptureOptions,
    /// Authentication mode of this session's transport, mirrored from the
    /// crate status and kept `Degraded` forever after the first degrade. Older
    /// stores stored the string `"anonymous"` here.
    pub auth: DanmakuAuthMode,
    /// Application-side id of the explicitly selected account, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_account_id: Option<String>,
    /// Display snapshot of the selected account at session start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_account_label: Option<String>,
    /// Fixed safe degrade reason (`credential_unavailable` / `auth_failed`),
    /// persisted on the first degrade and never cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_degraded_reason: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub stop_reason: Option<DanmakuSessionStopReason>,
    pub last_error: Option<String>,
    /// Transport connections that authenticated.
    pub connections: u32,
    pub reconnect_count: u32,
    /// `DanmakuBinding` ids in creation (ordinal) order.
    pub bindings: Vec<String>,
    pub stats: DanmakuSessionCounters,
}

impl Default for DanmakuSession {
    fn default() -> Self {
        Self {
            id: String::new(),
            session_id: String::new(),
            room_id: 0,
            state: DanmakuSessionState::Connecting,
            options: DanmakuCaptureOptions::default(),
            auth: DanmakuAuthMode::Anonymous,
            auth_account_id: None,
            auth_account_label: None,
            auth_degraded_reason: None,
            started_at: utc_now(),
            ended_at: None,
            stop_reason: None,
            last_error: None,
            connections: 0,
            reconnect_count: 0,
            bindings: Vec::new(),
            stats: DanmakuSessionCounters::default(),
        }
    }
}

impl DanmakuSession {
    pub fn new(
        id: impl Into<String>,
        session_id: impl Into<String>,
        room_id: u32,
        options: DanmakuCaptureOptions,
        started_at: DateTime<Utc>,
    ) -> Self {
        Self {
            id: id.into(),
            session_id: session_id.into(),
            room_id,
            options,
            started_at,
            ..Self::default()
        }
    }

    /// Copy the non-secret session-start auth snapshot onto this row. Called
    /// once when the row is created from an explicit account lease; credential
    /// material does not exist on the snapshot.
    pub fn apply_auth_snapshot(&mut self, snapshot: &DanmakuAuthSnapshot) {
        self.auth = snapshot.mode;
        self.auth_account_id = snapshot.account_id.clone();
        self.auth_account_label = snapshot.account_label.clone();
        self.auth_degraded_reason = snapshot.degraded_reason.clone();
    }

    pub fn stop(
        &mut self,
        reason: DanmakuSessionStopReason,
        now: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if self.state.is_terminal() {
            return Err(TransitionError::new(
                "DanmakuSession",
                self.state.as_str(),
                "stopped",
            ));
        }
        self.state = DanmakuSessionState::Stopped;
        self.ended_at = Some(now);
        self.stop_reason = Some(reason);
        Ok(())
    }
}

/// Binding lifecycle state. `Sealing` is transient (between the video close
/// command and its terminal XML record); the store keeps it for crash audit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DanmakuBindingState {
    #[default]
    Open,
    Draining,
    Sealing,
    Sealed,
    Failed,
}

impl DanmakuBindingState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draining => "draining",
            Self::Sealing => "sealing",
            Self::Sealed => "sealed",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Sealed | Self::Failed)
    }
}

/// Binds one video segment `MediaFile` to its same-base danmaku XML
/// `MediaFile`, its attempt and its session-bound `DanmakuSession`. Ordinals
/// are session-wide. The XML media row is owned by the attempt
/// (`MediaFileKind::Danmaku`) and listed in the attempt/session media lists.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DanmakuBinding {
    pub id: String,
    /// `LiveSession.id`.
    pub session_id: String,
    /// `DanmakuSession.id`.
    pub danmaku_session_id: String,
    pub attempt_id: String,
    pub engine: EngineKind,
    /// 0-based, assigned at open, unique per LiveSession.
    pub ordinal: u32,
    pub video_media_id: String,
    pub xml_media_id: String,
    pub state: DanmakuBindingState,
    pub anchor_quality: DanmakuAnchorQuality,
    pub anchor_tick_ms: u64,
    /// Root `recording_start_time_ms`.
    pub anchor_unix_ms: i64,
    pub opened_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
    /// Temp XML path while it may still exist; `None` after a successful
    /// publish or after the temp was removed.
    pub temp_path: Option<String>,
    pub first_event_seq: Option<u64>,
    pub last_event_seq: Option<u64>,
    /// Rows in the sealed XML; rows discarded for a failed binding.
    pub rows: u64,
    /// Sealed XML size in bytes.
    pub bytes: u64,
    pub dropped_rows: u64,
    pub from_buffer_rows: u64,
    pub by_kind: DanmakuKindCounts,
    pub error: Option<String>,
}

impl Default for DanmakuBinding {
    fn default() -> Self {
        Self {
            id: String::new(),
            session_id: String::new(),
            danmaku_session_id: String::new(),
            attempt_id: String::new(),
            engine: EngineKind::default(),
            ordinal: 0,
            video_media_id: String::new(),
            xml_media_id: String::new(),
            state: DanmakuBindingState::Open,
            anchor_quality: DanmakuAnchorQuality::Observed,
            anchor_tick_ms: 0,
            anchor_unix_ms: 0,
            opened_at: utc_now(),
            closed_at: None,
            temp_path: None,
            first_event_seq: None,
            last_event_seq: None,
            rows: 0,
            bytes: 0,
            dropped_rows: 0,
            from_buffer_rows: 0,
            by_kind: DanmakuKindCounts::default(),
            error: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    #[test]
    fn live_session_transitions_are_checked() {
        let mut session = LiveSession::start("s1", 5440, at(0));
        assert_eq!(session.state, LiveSessionState::Live);
        assert_eq!(session.attempts.len(), 0);

        session.mark_ending(at(1)).unwrap();
        assert_eq!(session.state, LiveSessionState::Ending);
        assert_eq!(session.updated_at, at(1));

        // A stream that resumes within grace reuses the same session.
        session.resume(at(2)).unwrap();
        assert_eq!(session.state, LiveSessionState::Live);

        session.end(LiveEndReason::Offline, at(3)).unwrap();
        assert_eq!(session.state, LiveSessionState::Ended);
        assert_eq!(session.ended_at, Some(at(3)));
        assert_eq!(session.end_reason, Some(LiveEndReason::Offline));
        assert_eq!(session.updated_at, at(3));

        let err = session.mark_ending(at(4)).unwrap_err();
        assert_eq!(err.entity, "LiveSession");
        assert_eq!((err.from, err.to), ("ended", "ending"));
        assert!(session.resume(at(4)).is_err());
        assert!(session.end(LiveEndReason::UserStopped, at(4)).is_err());
    }

    #[test]
    fn live_session_can_end_directly_from_live() {
        let mut session = LiveSession::start("s2", 1, at(0));
        assert!(session.resume(at(1)).is_err(), "resume requires Ending");
        session.end(LiveEndReason::Interrupted, at(2)).unwrap();
        assert_eq!(session.state, LiveSessionState::Ended);
        assert_eq!(session.end_reason, Some(LiveEndReason::Interrupted));
    }

    #[test]
    fn attempt_runs_through_stop_finalize_and_complete() {
        let mut attempt = RecordingAttempt::new(
            "a1",
            "s1",
            5440,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        assert_eq!(attempt.state, AttemptState::Preparing);
        assert!(attempt.request_stop().is_err(), "not running yet");
        assert!(attempt.begin_finalizing(AttemptEndCause::EngineExited, at(1)).is_err());
        assert!(attempt.complete(1, at(1)).is_err());

        attempt.mark_running(at(1)).unwrap();
        assert_eq!(attempt.state, AttemptState::Running);
        assert_eq!(attempt.started_at, Some(at(1)));
        assert!(attempt.mark_running(at(1)).is_err());

        attempt.request_stop().unwrap();
        assert_eq!(attempt.state, AttemptState::Stopping);
        assert!(attempt.cancel(at(2)).is_err(), "only preparing can cancel");
        assert!(attempt.fail(
            AttemptEndCause::NoMedia,
            AttemptError::new("not allowed from stopping", true),
            at(2)
        )
        .is_err());

        attempt
            .begin_finalizing(AttemptEndCause::UserStopped, at(2))
            .unwrap();
        assert_eq!(attempt.state, AttemptState::Finalizing);
        assert_eq!(attempt.end_cause, Some(AttemptEndCause::UserStopped));
        assert_eq!(attempt.ended_at, Some(at(2)));

        // Completion requires at least one closed media file.
        let empty = attempt.complete(0, at(3)).unwrap_err();
        assert_eq!(empty.reason, Some("at least one closed owned media file is required"));
        assert_eq!(attempt.state, AttemptState::Finalizing);
        attempt.complete(1, at(3)).unwrap();
        assert_eq!(attempt.state, AttemptState::Completed);
        assert_eq!(attempt.ended_at, Some(at(2)), "completion keeps run end");
        assert!(attempt.mark_running(at(4)).is_err());
        assert!(attempt.interrupt("late", at(4)).is_err());
    }

    #[test]
    fn attempt_failure_paths_and_cancel() {
        // Start failure while preparing.
        let mut failed_start = RecordingAttempt::new(
            "a2",
            "s1",
            1,
            1,
            AttemptTrigger::Retry,
            EngineKind::Ffmpeg,
            at(0),
        );
        failed_start
            .fail(
                AttemptEndCause::StartFailed,
                AttemptError::new("ffmpeg missing", false),
                at(1),
            )
            .unwrap();
        assert_eq!(failed_start.state, AttemptState::Failed);
        assert_eq!(failed_start.end_cause, Some(AttemptEndCause::StartFailed));
        assert_eq!(failed_start.ended_at, Some(at(1)));
        assert!(!failed_start.error.as_ref().unwrap().retryable);
        assert!(failed_start.cancel(at(2)).is_err());
        assert!(failed_start
            .fail(
                AttemptEndCause::StartFailed,
                AttemptError::new("again", true),
                at(2)
            )
            .is_err());

        // Engine exit followed by a zero-media classification.
        let mut failed_run = RecordingAttempt::new(
            "a3",
            "s1",
            1,
            2,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        failed_run.mark_running(at(1)).unwrap();
        failed_run
            .begin_finalizing(AttemptEndCause::EngineExited, at(2))
            .unwrap();
        failed_run
            .fail(
                AttemptEndCause::NoMedia,
                AttemptError::new("no bytes", true),
                at(3),
            )
            .unwrap();
        assert_eq!(failed_run.state, AttemptState::Failed);
        assert_eq!(failed_run.end_cause, Some(AttemptEndCause::NoMedia));
        assert_eq!(failed_run.ended_at, Some(at(2)));
        assert!(failed_run.complete(1, at(3)).is_err());

        // Cancelled before the engine starts.
        let mut cancelled = RecordingAttempt::new(
            "a4",
            "s1",
            1,
            3,
            AttemptTrigger::Manual,
            EngineKind::Ffmpeg,
            at(0),
        );
        cancelled.cancel(at(1)).unwrap();
        assert_eq!(cancelled.state, AttemptState::Cancelled);
        assert_eq!(cancelled.end_cause, Some(AttemptEndCause::UserStopped));
        assert!(cancelled.mark_running(at(2)).is_err());
    }

    #[test]
    fn attempt_interrupt_works_from_any_non_terminal_state() {
        let mut running = RecordingAttempt::new(
            "a5",
            "s1",
            1,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        running.mark_running(at(1)).unwrap();
        running.interrupt("app quit", at(2)).unwrap();
        assert_eq!(running.state, AttemptState::Failed);
        assert_eq!(running.end_cause, Some(AttemptEndCause::Interrupted));
        assert_eq!(running.ended_at, Some(at(2)));
        let error = running.error.as_ref().unwrap();
        assert_eq!(error.message, "app quit");
        assert!(error.retryable);
        assert_eq!(error.kind.as_deref(), Some("interrupted"));

        let mut preparing = RecordingAttempt::default();
        preparing.interrupt("interrupted while preparing", at(2)).unwrap();
        assert_eq!(preparing.state, AttemptState::Failed);

        let mut stopping = RecordingAttempt::new(
            "a6",
            "s1",
            1,
            1,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        stopping.mark_running(at(1)).unwrap();
        stopping.request_stop().unwrap();
        stopping.interrupt("interrupted while stopping", at(3)).unwrap();
        assert_eq!(stopping.state, AttemptState::Failed);
        assert_eq!(stopping.end_cause, Some(AttemptEndCause::Interrupted));

        let mut finalizing = RecordingAttempt::new(
            "a7",
            "s1",
            1,
            0,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            at(0),
        );
        finalizing.mark_running(at(1)).unwrap();
        finalizing
            .begin_finalizing(AttemptEndCause::EngineExited, at(2))
            .unwrap();
        finalizing.interrupt("interrupted while finalizing", at(5)).unwrap();
        assert_eq!(finalizing.state, AttemptState::Failed);
        assert_eq!(finalizing.end_cause, Some(AttemptEndCause::Interrupted));
        assert_eq!(
            finalizing.ended_at,
            Some(at(2)),
            "interrupt keeps the known run end"
        );
    }

    #[test]
    fn media_file_transitions_are_checked() {
        let mut file = MediaFile::new(
            "f1",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            "C:/rec/a.flv",
            "a.flv",
            at(0),
        );
        assert_eq!(file.state, MediaFileState::Opening);
        assert!(file.close(at(1), 10, None).is_err(), "must finalize first");

        file.mark_writing().unwrap();
        assert_eq!(file.state, MediaFileState::Writing);
        assert!(file.mark_writing().is_err());
        file.begin_finalizing().unwrap();
        assert_eq!(file.state, MediaFileState::Finalizing);
        let empty = file.close(at(2), 0, None).unwrap_err();
        assert_eq!(empty.reason, Some("media file is empty"));
        assert_eq!(file.state, MediaFileState::Finalizing, "zero-byte close must not change state");
        file.close(at(2), 100, Some(12.5)).unwrap();
        assert_eq!(file.state, MediaFileState::Closed);
        assert_eq!(file.size_bytes, 100);
        assert_eq!(file.closed_at, Some(at(2)));
        assert_eq!(file.duration_seconds, Some(12.5));
        assert!(file.close(at(3), 100, None).is_err());
        assert!(file.fail(at(3), "late").is_err());
        assert!(file.mark_missing(at(3), "late").is_err());

        // Opening -> Failed directly.
        let mut never_opened = MediaFile::new(
            "f2",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Video,
            "C:/rec/none.flv",
            "none.flv",
            at(0),
        );
        never_opened.fail(at(1), "never appeared").unwrap();
        assert_eq!(never_opened.state, MediaFileState::Failed);
        assert_eq!(never_opened.closed_at, Some(at(1)));
        assert_eq!(never_opened.error.as_deref(), Some("never appeared"));
        assert!(never_opened.mark_writing().is_err());

        // Finalizing -> Missing.
        let mut missing = MediaFile::new(
            "f3",
            "s1",
            MediaFileOwner::attempt("a1"),
            MediaFileKind::Danmaku,
            "C:/rec/a.xml",
            "a.xml",
            at(0),
        );
        missing.begin_finalizing().unwrap();
        missing.mark_missing(at(2), "gone").unwrap();
        assert_eq!(missing.state, MediaFileState::Missing);
        assert_eq!(missing.closed_at, Some(at(2)));
        assert!(missing.close(at(3), 5, None).is_err());
    }

    #[test]
    fn session_capture_options_default_to_no_content_with_server_timestamps() {
        let options = DanmakuCaptureOptions::default();
        assert!(!options.has_content());
        let parsed: DanmakuCaptureOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(parsed, options);
        let partial: DanmakuCaptureOptions =
            serde_json::from_str(r#"{"gift":true,"raw":true}"#).unwrap();
        assert!(partial.gift && partial.raw && partial.has_content());
        assert!(!partial.chat && !partial.super_chat);
        assert_eq!(
            serde_json::to_value(options).unwrap(),
            serde_json::json!({
                "chat": false,
                "gift": false,
                "super_chat": false,
                "guard": false,
                "room_changes": false,
                "server_timestamp": true,
                "raw": false,
            })
        );
    }

    #[test]
    fn owner_and_states_have_stable_json_names() {
        let owner = MediaFileOwner::attempt("a1");
        assert_eq!(
            serde_json::to_value(&owner).unwrap(),
            serde_json::json!({"kind": "attempt", "id": "a1"})
        );
        assert_eq!(
            serde_json::to_value(AttemptState::Finalizing).unwrap(),
            serde_json::json!("finalizing")
        );
        assert_eq!(
            serde_json::to_value(AttemptState::Cancelled).unwrap(),
            serde_json::json!("cancelled")
        );
        let parsed: AttemptState = serde_json::from_str("\"cancelled\"").unwrap();
        assert_eq!(parsed, AttemptState::Cancelled);
    }

    #[test]
    fn room_metadata_updates_only_when_changed() {
        let mut room = Room::new(5440, true, at(0));
        assert!(!room.update_metadata("", "", 0, 0, "", "", at(1)));
        assert_eq!(room.updated_at, at(0));
        assert!(room.update_metadata("主播", "标题", 9, 1, "生活 · 聊天", "cover", at(2)));
        assert_eq!(room.updated_at, at(2));
        assert_eq!(room.name, "主播");
        assert!(!room.update_metadata("主播", "标题", 9, 1, "生活 · 聊天", "cover", at(3)));
        assert_eq!(room.updated_at, at(2));
    }

    #[test]
    fn attempt_engine_evidence_defaults_for_old_records_and_roundtrips() {
        let old: RecordingAttempt = serde_json::from_str(
            r#"{"id":"a","session_id":"s","room_id":1,"seq":1,"trigger":"auto","engine":"mesio","state":"completed"}"#,
        )
        .unwrap();
        assert_eq!(old.requested_engine, None, "old records have no requested engine");
        assert_eq!(old.fallback_reason, None, "old records are not fallback attempts");

        let mut attempt = RecordingAttempt::new(
            "a",
            "s",
            1,
            1,
            AttemptTrigger::Fallback,
            EngineKind::Ffmpeg,
            at(1),
        );
        attempt.requested_engine = Some(EngineKind::Mesio);
        attempt.fallback_reason = Some("only_audio: mesio 不支持仅录制音频".into());
        let value = serde_json::to_value(&attempt).unwrap();
        assert_eq!(value["engine"], "ffmpeg");
        assert_eq!(value["requested_engine"], "mesio");
        assert_eq!(value["fallback_reason"], "only_audio: mesio 不支持仅录制音频");
        let parsed: RecordingAttempt = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.requested_engine, Some(EngineKind::Mesio));
        assert_eq!(parsed.fallback_reason.as_deref(), Some("only_audio: mesio 不支持仅录制音频"));
        assert_eq!(parsed.engine, EngineKind::Ffmpeg);
        assert_eq!(parsed.trigger, AttemptTrigger::Fallback);
    }

    #[test]
    fn segment_index_and_attempt_warnings_are_optional_for_old_records() {
        let media = MediaFile::default();
        let mut value = serde_json::to_value(&media).unwrap();
        value.as_object_mut().unwrap().remove("segment_index");
        let old_media: MediaFile = serde_json::from_value(value).unwrap();
        assert_eq!(old_media.segment_index, None);

        let mut media = media;
        media.segment_index = Some(3);
        let value = serde_json::to_value(&media).unwrap();
        assert_eq!(value["segment_index"], 3);
        let parsed: MediaFile = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.segment_index, Some(3));

        let mut attempt = RecordingAttempt::new(
            "a-warning",
            "s-warning",
            1,
            1,
            AttemptTrigger::Fallback,
            EngineKind::Ffmpeg,
            at(1),
        );
        attempt
            .warnings
            .push("按大小分段仅内嵌录播姬支持；本次回退到 FFmpeg 后已关闭分段。".into());
        let value = serde_json::to_value(&attempt).unwrap();
        let parsed: RecordingAttempt = serde_json::from_value(value).unwrap();
        assert_eq!(parsed.warnings.len(), 1);
        assert!(parsed.warnings[0].contains("关闭分段"));
    }

    #[test]
    fn danmaku_auth_mode_serde_keeps_old_anonymous_strings_valid() {
        assert_eq!(DanmakuAuthMode::default(), DanmakuAuthMode::Anonymous);
        assert_eq!(
            serde_json::to_value(DanmakuAuthMode::Anonymous).unwrap(),
            serde_json::json!("anonymous")
        );
        assert_eq!(
            serde_json::to_value(DanmakuAuthMode::Authenticated).unwrap(),
            serde_json::json!("authenticated")
        );
        assert_eq!(
            serde_json::to_value(DanmakuAuthMode::Degraded).unwrap(),
            serde_json::json!("degraded")
        );
        for mode in [
            DanmakuAuthMode::Anonymous,
            DanmakuAuthMode::Authenticated,
            DanmakuAuthMode::Degraded,
        ] {
            let json = serde_json::to_string(&mode).unwrap();
            let parsed: DanmakuAuthMode = serde_json::from_str(&json).unwrap();
            assert_eq!(parsed, mode);
            assert_eq!(mode.as_str(), json.trim_matches('"'));
        }
        // The pre-enum store value was the string "anonymous".
        let legacy: DanmakuAuthMode = serde_json::from_str("\"anonymous\"").unwrap();
        assert_eq!(legacy, DanmakuAuthMode::Anonymous);
        // Unknown values are rejected rather than silently treated as anonymous.
        assert!(serde_json::from_str::<DanmakuAuthMode>("\"token\"").is_err());
    }

    #[test]
    fn old_danmaku_session_rows_load_as_anonymous_and_new_auth_fields_are_additive() {
        // A row serialized before this feature: string auth, no new fields.
        let legacy = r#"{
            "id":"dm-old","session_id":"live-old","room_id":5440,
            "state":"receiving","auth":"anonymous","started_at":"2026-01-01T00:00:00Z"
        }"#;
        let row: DanmakuSession = serde_json::from_str(legacy).unwrap();
        assert_eq!(row.auth, DanmakuAuthMode::Anonymous);
        assert_eq!(row.auth_account_id, None);
        assert_eq!(row.auth_account_label, None);
        assert_eq!(row.auth_degraded_reason, None);
        // Anonymous rows do not grow absent auth fields on re-serialization.
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["auth"], "anonymous");
        assert!(value.get("auth_account_id").is_none());
        assert!(value.get("auth_account_label").is_none());
        assert!(value.get("auth_degraded_reason").is_none());

        // A missing auth field falls back to the default Anonymous.
        let legacy_without_auth: DanmakuSession = serde_json::from_str(
            r#"{"id":"dm-x","session_id":"live-x","room_id":1,"started_at":"2026-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        assert_eq!(legacy_without_auth.auth, DanmakuAuthMode::Anonymous);

        let snapshot = DanmakuAuthSnapshot {
            mode: DanmakuAuthMode::Degraded,
            account_id: Some("acct-1".into()),
            account_label: Some("小号".into()),
            degraded_reason: Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE.into()),
        };
        let mut row = row;
        row.apply_auth_snapshot(&snapshot);
        let value = serde_json::to_value(&row).unwrap();
        assert_eq!(value["auth"], "degraded");
        assert_eq!(value["auth_account_id"], "acct-1");
        assert_eq!(value["auth_account_label"], "小号");
        assert_eq!(value["auth_degraded_reason"], "credential_unavailable");
        let parsed: DanmakuSession = serde_json::from_value(value).unwrap();
        assert_eq!(parsed, row);
        // The snapshot itself is non-secret plain data; no cookie fields exist.
        let snapshot_json = serde_json::to_string(&row).unwrap();
        assert!(!snapshot_json.contains("SESSDATA") && !snapshot_json.contains("cookie"));
    }
}
