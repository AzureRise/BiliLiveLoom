//! Recording domain foundation.
//!
//! This module is deliberately pure: it contains no threads, process handling,
//! network access or engine integration. It defines the room pool and
//! per-field room overrides, the recorded entities and their checked state
//! transitions, and durable storage with restart recovery.

pub mod bililive;
pub mod config;
pub mod failure;
pub mod history;
pub mod model;
pub mod monitor;
pub mod store;

pub use bililive::{
    BililiveEventDisposition, BililiveEventOutcome, apply_live_event,
    apply_live_event_with_records_dir, expire_ending_sessions, finish_open_sessions_now,
    normalize_relative_path,
};
pub use config::{
    AttemptConfigSnapshot, ConfigError, ConfigSource, RecordingAccountSelection, EffectiveConfig,
    MAX_RECORDING_ACCOUNT_ID_CHARS, Resolved, RoomOverrides, recording_account_id_is_valid,
    resolve_effective_config,
};
pub use failure::{
    FailureKind, RoomRetryState, classify_engine_exit, classify_start_error,
    is_shared_or_cancelled_start_error, retry_delay,
};
pub use model::{
    AttemptEndCause, AttemptError, AttemptState, AttemptTrigger, DANMAKU_AUTH_DEGRADED_AUTH_FAILED,
    DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE, DanmakuAnchorQuality, DanmakuAuthMode,
    DanmakuAuthSnapshot, DanmakuBinding, DanmakuBindingState, DanmakuCaptureOptions,
    DanmakuKindCounts, DanmakuSession, DanmakuSessionCounters, DanmakuSessionState,
    DanmakuSessionStopReason, EngineKind, LiveEndReason, LiveSession, LiveSessionState, MediaFile,
    MediaFileKind, MediaFileOwner, MediaFileState, RecordingAttempt, Room, SkippedLive,
    TransitionError,
};
pub use monitor::project_recorder_room;
pub use store::{
    FileObservation, LoadOutcome, OpenOutcome,
    RecoveryReport, RecordingStore, SCHEMA_VERSION, STORE_DIR, STORE_FILE, StoreError,
    StoreViolation, store_path,
};
