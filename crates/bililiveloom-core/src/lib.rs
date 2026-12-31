//! Core services for BiliLiveLoom.
//!
//! This crate has no UI dependency. Every user-visible operation is exposed
//! here so the same behavior can be exercised without a window in tests.

mod queue_windows;
pub mod accounts;
pub mod autostart;
pub mod backend;
pub mod bili_api;
pub mod biliup;
pub mod clip_project;
pub mod danmaku;
pub mod download_batch;
mod danmaku_binding;
pub mod embedded_engine;
pub mod engine;
pub(crate) mod engine_routing;
pub mod events;
pub mod ffmpeg;
pub mod ffmpeg_recorder;
pub mod flv_split;
pub mod flows;
pub mod fsutil;
pub mod media;
pub mod mesio;
pub mod models;
pub mod native_engine;
pub mod notifications;
pub mod process;
pub mod preview;
pub mod preview_danmaku;
pub mod recording;
pub mod room_prefs;
mod recording_credentials;
pub use recording_credentials::eligible_for_recording;
pub mod split_recording;
pub mod subscription;
pub mod sync;
pub mod tasks;
pub mod tools;
pub mod webhook;
pub mod webhook_events;
pub mod webhook_ledger;
pub mod webdav;
pub mod workflow;
mod webdav_credentials;

pub use backend::{Backend, default_data_dir, validate_settings};
pub use media::MediaInfo;
pub use models::*;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
pub mod upload_records;
