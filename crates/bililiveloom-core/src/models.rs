//! Serializable domain models shared by the backend, the desktop UI and tests.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const APP_NAME: &str = "BiliLiveLoom";
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn now() -> DateTime<Utc> {
    Utc::now()
}

// ---------------------------------------------------------------------------
// Preferences
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AppearancePref {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearancePref {
    pub const ALL: [(AppearancePref, &'static str); 3] = [
        (AppearancePref::System, "跟随系统"),
        (AppearancePref::Light, "浅色"),
        (AppearancePref::Dark, "深色"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(v, _)| *v == self)
            .map(|(_, l)| *l)
            .unwrap_or("跟随系统")
    }
}

/// What the main window's close button does. `Minimize` keeps the process and
/// recording engines running with a taskbar button; `Background` hides the
/// window and leaves the tray icon (recording continues in the background).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CloseBehavior {
    #[default]
    Exit,
    Minimize,
    Background,
}

impl CloseBehavior {
    pub const ALL: [(CloseBehavior, &'static str); 3] = [
        (CloseBehavior::Exit, "直接退出（先停止录制器与任务）"),
        (CloseBehavior::Minimize, "最小化到任务栏"),
        (CloseBehavior::Background, "隐藏到系统托盘并后台运行"),
    ];
}

/// What clicking the window's minimize button does. `Exit` is intentionally
/// available too because some users treat minimize as a way to dismiss the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MinimizeBehavior {
    #[default]
    Minimize,
    Background,
    Exit,
}

impl MinimizeBehavior {
    pub const ALL: [(MinimizeBehavior, &'static str); 3] = [
        (MinimizeBehavior::Minimize, "最小化到任务栏"),
        (MinimizeBehavior::Background, "隐藏到系统托盘并后台运行"),
        (MinimizeBehavior::Exit, "直接退出（先停止录制器与任务）"),
    ];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecorderEngine {
    #[default]
    /// Older settings wrote `"bililive"` for the removed built-in
    /// BililiveRecorder v2 CLI engine. Map that value to the FFmpeg engine
    /// instead of failing to load or keeping a dead engine selectable.
    #[serde(alias = "bililive")]
    Ffmpeg,
    /// mesio CLI (rust-srec): recorded as FLV by the in-process supervisor.
    Mesio,
    /// Embedded BililiveRecorder FLV engine loaded in-process from the native
    /// engine library. The historical variant name is kept for serialized
    /// settings and recording-domain compatibility.
    BililiveFlv,
}

impl RecorderEngine {
    pub const ALL: [(RecorderEngine, &'static str); 3] = [
        (RecorderEngine::Ffmpeg, "FFmpeg 内置录制器"),
        (RecorderEngine::Mesio, "mesio CLI（FLV，需配置可执行文件）"),
        (RecorderEngine::BililiveFlv, "录播姬（内嵌引擎，FLV）"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("FFmpeg 内置录制器")
    }
    /// Engines whose only supported container is FLV.
    pub fn is_flv_only(self) -> bool {
        matches!(self, Self::Mesio | Self::BililiveFlv)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecorderStreamFormat {
    #[default]
    Auto,
    Flv,
    Fmp4,
    Hls,
    FlvOnly,
    Fmp4Only,
    HlsOnly,
}

impl RecorderStreamFormat {
    pub const ALL: [(RecorderStreamFormat, &'static str); 7] = [
        (RecorderStreamFormat::Auto, "自动（FLV 优先）"),
        (RecorderStreamFormat::Flv, "优先 FLV"),
        (RecorderStreamFormat::Fmp4, "优先 HLS（fMP4）"),
        (RecorderStreamFormat::Hls, "优先 HLS（TS）"),
        (RecorderStreamFormat::FlvOnly, "强制 FLV"),
        (RecorderStreamFormat::Fmp4Only, "强制 HLS（fMP4）"),
        (RecorderStreamFormat::HlsOnly, "强制 HLS（TS）"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("自动")
    }
}

/// User-selectable recording container. `Auto` follows the source stream's
/// native container. Only FFmpeg can remux to an explicit target container;
/// other engines advertise this through engine capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecorderOutputFormat {
    #[default]
    Auto,
    Flv,
    Ts,
    Mkv,
    Mp4,
}

impl RecorderOutputFormat {
    pub const ALL: [(RecorderOutputFormat, &'static str); 5] = [
        (RecorderOutputFormat::Auto, "自动（跟随源容器）"),
        (RecorderOutputFormat::Flv, "FLV"),
        (RecorderOutputFormat::Ts, "TS"),
        (RecorderOutputFormat::Mkv, "MKV"),
        (RecorderOutputFormat::Mp4, "MP4"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(value, _)| *value == self).map(|(_, label)| *label).unwrap_or("自动")
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Auto => "flv",
            Self::Flv => "flv",
            Self::Ts => "ts",
            Self::Mkv => "mkv",
            Self::Mp4 => "mp4",
        }
    }
}

/// Recording rotation policy. Thresholds are applied at keyframe boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecorderSegmentMode {
    #[default]
    Off,
    Time,
    Size,
    TimeOrSize,
}

impl RecorderSegmentMode {
    pub const ALL: [(RecorderSegmentMode, &'static str); 4] = [
        (RecorderSegmentMode::Off, "关闭分段"),
        (RecorderSegmentMode::Time, "按时间分段"),
        (RecorderSegmentMode::Size, "按文件大小分段"),
        (RecorderSegmentMode::TimeOrSize, "按时间或大小分段"),
    ];
    pub const fn uses_time_limit(self) -> bool {
        matches!(self, Self::Time | Self::TimeOrSize)
    }

    pub const fn uses_size_limit(self) -> bool {
        matches!(self, Self::Size | Self::TimeOrSize)
    }

    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(value, _)| *value == self).map(|(_, label)| *label).unwrap_or("关闭分段")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RecorderStreamCodec {
    #[default]
    Auto,
    Avc,
    Hevc,
    Av1,
    AvcOnly,
    HevcOnly,
    Av1Only,
}

impl RecorderStreamCodec {
    pub const ALL: [(RecorderStreamCodec, &'static str); 7] = [
        (RecorderStreamCodec::Auto, "自动（AVC 优先）"),
        (RecorderStreamCodec::Avc, "优先 AVC / H.264"),
        (RecorderStreamCodec::Hevc, "优先 HEVC / H.265"),
        (RecorderStreamCodec::Av1, "优先 AV1"),
        (RecorderStreamCodec::AvcOnly, "强制 AVC / H.264"),
        (RecorderStreamCodec::HevcOnly, "强制 HEVC / H.265"),
        (RecorderStreamCodec::Av1Only, "强制 AV1"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("自动")
    }
}

pub fn default_recorder_quality() -> u32 {
    10000
}

pub fn default_monitor_preview_quality() -> u32 {
    150
}

pub fn default_recorder_name_rule() -> String {
    "{owner}/{year}-{month}-{date} {hour}-{min}-{sec}-{title}".into()
}
fn default_recorder_max_concurrent() -> u32 { 3 }
fn default_recorder_wait_ms() -> u64 { 500 }
fn default_segment_minutes() -> u32 { 90 }
fn default_segment_size_mb() -> u64 { 2048 }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccentPref {
    #[default]
    Blue,
    Jade,
    Violet,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum DensityPref {
    Compact,
    #[default]
    Normal,
    Spacious,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    pub appearance: AppearancePref,
    pub accent: AccentPref,
    pub density: DensityPref,
    pub font_size: u8,
    pub reduce_motion: bool,
    pub high_contrast: bool,
    pub show_room_covers: bool,
    pub compact_room_cards: bool,
    /// Keep recording/tray alive without showing the main window when launched
    /// from the Windows sign-in autostart entry.
    #[serde(default)]
    pub autostart_silent: bool,
    #[serde(default)]
    pub close_behavior: CloseBehavior,
    #[serde(default)]
    pub minimize_behavior: MinimizeBehavior,
    /// Root for generated non-recording outputs.
    pub output_dir: String,
    /// Recorder workspace; the recording engines write their output here.
    pub records_dir: String,
    /// Warn and defer new recordings below this many GiB. Zero disables the check.
    pub recording_space_threshold_gib: u32,
    pub downloads_dir: String,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub danmaku_factory_path: String,
    /// Live-recording engine. Selecting an engine auto-starts it; there is no
    /// separate global start switch.
    #[serde(default)]
    pub recorder_engine: RecorderEngine,
    /// Preferred source quality qn passed to Bilibili play-info (FFmpeg engine).
    #[serde(default = "default_recorder_quality")]
    pub recorder_quality: u32,
    /// Preferred quality qn for monitor-room preview windows. Kept separate
    /// from `recorder_quality` so watching a stream never changes what gets
    /// recorded. Default 150 (高清).
    #[serde(default = "default_monitor_preview_quality")]
    pub monitor_preview_quality: u32,
    /// Stream protocol/format preference for the FFmpeg engine.
    #[serde(default)]
    pub recorder_stream_format: RecorderStreamFormat,
    /// Stream codec preference for the FFmpeg engine.
    #[serde(default)]
    pub recorder_stream_codec: RecorderStreamCodec,
    /// Target container for engines that can remux; Auto follows the source.
    #[serde(default)]
    pub recorder_output_format: RecorderOutputFormat,
    /// Automatic segment rotation mode; Off keeps one file per attempt.
    #[serde(default)]
    pub recorder_segment_mode: RecorderSegmentMode,
    /// Segment duration threshold in minutes (valid 1–1440).
    #[serde(default = "default_segment_minutes")]
    pub recorder_segment_minutes: u32,
    /// Segment size threshold in MiB (valid 16–1048576).
    #[serde(default = "default_segment_size_mb")]
    pub recorder_segment_size_mb: u64,
    /// Naming rule for FFmpeg engine recordings (placeholders like {owner},
    /// {title}, {year}...). `/` separates subdirectories.
    #[serde(default = "default_recorder_name_rule")]
    pub recorder_name_rule: String,
    /// Unified recording options shared by the recording engines where supported.
    #[serde(default = "default_recorder_max_concurrent")]
    pub recorder_max_concurrent: u32,
    #[serde(default = "default_recorder_wait_ms")]
    pub recorder_wait_ms: u64,
    #[serde(default)]
    pub recorder_save_cover: bool,
    #[serde(default)]
    pub recorder_quality_retry: u32,
    #[serde(default = "default_true")]
    pub recorder_record_retry_immediately: bool,
    /// Independent session-bound XML content switches. Each is opt-in and
    /// can be overridden by a room. Only a selected kind starts capture.
    #[serde(default)]
    pub recorder_danmaku_chat: bool,
    #[serde(default)]
    pub recorder_danmaku_gift: bool,
    #[serde(default)]
    pub recorder_danmaku_superchat: bool,
    #[serde(default)]
    pub recorder_danmaku_guard: bool,
    #[serde(default)]
    pub recorder_danmaku_room_change: bool,
    #[serde(default = "default_true")]
    pub recorder_danmaku_server_timestamp: bool,
    #[serde(default)]
    pub recorder_danmaku_raw: bool,
    /// Explicit global recording account, stored as an application-side
    /// `Account.id` (never an alias, cookie, `biliup_account` or biliup's active
    /// account). Empty means anonymous capture, the default. A room can
    /// inherit this value, choose anonymous explicitly, or name its own
    /// account via `RoomOverrides.recording_account`; the resolved selection is
    /// frozen once at `LiveSession` start. An unusable selection falls back to
    /// anonymous and marks the session degraded, never to another account.
    #[serde(default)]
    pub recording_account_id: String,
    #[serde(default)]
    pub recorder_only_audio: bool,
    #[serde(default)]
    pub recorder_custom_host: String,
    #[serde(default)]
    pub recorder_title_keywords: String,
    #[serde(default)]
    pub recorder_handle_time_start: String,
    #[serde(default)]
    pub recorder_handle_time_end: String,
    /// Send an inbox/channel notification when the recorder reports a started
    /// session or a closed output file.
    #[serde(default)]
    pub recorder_notify_start: bool,
    #[serde(default)]
    pub recorder_notify_end: bool,
    /// mesio CLI (rust-srec) executable for the FLV recorder engine.
    #[serde(default)]
    pub mesio_path: String,
    pub biliup_path: String,
    pub biliup_account: String,
    /// -1 removes the aggregate cap. Category caps always apply.
    #[serde(deserialize_with = "deserialize_queue_total")]
    pub max_concurrent: i32,
    pub max_concurrent_encode: usize,
    pub max_concurrent_sync: usize,
    pub max_concurrent_upload: usize,
    pub max_concurrent_download: usize,
    pub max_concurrent_other: usize,
    pub webhook_port: u16,
    pub auto_start_webhook: bool,
    /// Allow custom/blrec WebHook events to reference absolute files outside
    /// the recorder workspace. Off by default: payloads are untrusted input
    /// and automation actions can read/transform the file they name.
    #[serde(default)]
    pub webhook_allow_external_files: bool,
    /// Comma/space separated room ids (or `*` for all) whose WebHook events
    /// are ignored before entering the event ledger / automation rules.
    #[serde(default)]
    pub webhook_blacklist: String,
    pub monitor_interval_secs: u64,
    /// Per-Bilibili recording timing overrides. 0 means inherit the global
    /// setting of the same name (`monitor_interval_secs`,
    /// `recorder_max_concurrent`, `recorder_wait_ms`).
    #[serde(default)]
    pub bili_monitor_interval_secs: u64,
    #[serde(default)]
    pub bili_recorder_max_concurrent: u32,
    #[serde(default)]
    pub bili_recorder_wait_ms: u64,
    /// How often enabled Bilibili series/season subscriptions are checked.
    pub subscription_check_minutes: u64,
    /// 断播归并窗口（分钟）。同一房间上一场录制结束后的该窗口内重新开始录制时，
    /// 自动投稿规则会把新录制追加为上一稿件的分 P；0 表示关闭。
    #[serde(default)]
    pub break_merge_minutes: u64,
    pub notify_webhook_url: String,
    pub notify_task_finished: bool,
    /// Empty values retain the built-in notification wording.
    pub notify_task_title_template: String,
    pub notify_task_body_template: String,
    /// Which terminal task results trigger the external/inbox notification
    /// when `notify_task_finished` is enabled. Defaults preserve old behavior.
    #[serde(default = "default_true")]
    pub notify_task_success: bool,
    #[serde(default = "default_true")]
    pub notify_task_failure: bool,
    #[serde(default = "default_true")]
    pub notify_task_cancelled: bool,
    /// Notify once when a monitored room transitions from not-live to live
    /// (only while the app is running and Bilibili room status is refreshed).
    #[serde(default)]
    pub notify_live_start: bool,
    /// Notify when a subscription check finds new uploads and actually queues
    /// their download tasks. Baseline scans and failed enqueues never notify.
    #[serde(default)]
    pub notify_subscription_new: bool,
    /// Task kinds eligible for the task-finished notification when
    /// `notify_task_finished` is enabled. Missing in old settings -> all kinds.
    #[serde(default = "default_all_task_kinds")]
    pub notify_task_kinds: Vec<TaskKind>,
    /// Additional notification channels (Telegram, ServerChan, ntfy, WeCom,
    /// DingTalk, Bark, generic webhook). Empty means only the legacy
    /// `notify_webhook_url` (if any) is used.
    pub notification_channels: Vec<NotificationChannel>,
    pub default_danmaku: DanmakuOptions,
    pub default_encode: EncodeOptions,
    pub default_upload: UploadDefaults,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UploadDefaults {
    pub tid: u32,
    pub copyright: u8,
    pub source: String,
    pub tags: String,
    pub submit: String,
}


impl Default for UploadDefaults {
    fn default() -> Self {
        Self {
            tid: 171,
            copyright: 1,
            source: String::new(),
            tags: "录播,BiliLive".into(),
            submit: "app".into(),
        }
    }
}

/// Convert the signed setting at the boundary. Only -1 means unlimited.
pub fn queue_total_limit(value: i32) -> Result<Option<usize>, &'static str> {
    match value {
        -1 => Ok(None),
        1..=16 => Ok(Some(value as usize)),
        _ => Err("队列总并发（max_concurrent）请填 -1 或 1–16"),
    }
}

fn deserialize_queue_total<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<i32, D::Error> {
    use serde::de::Error;
    let value = i32::deserialize(deserializer)
        .map_err(|e| D::Error::custom(format!("队列总并发（max_concurrent）：{e}")))?;
    queue_total_limit(value).map_err(D::Error::custom)?;
    Ok(value)
}

impl Settings {
    pub fn for_dir(root: &Path) -> Self {
        Self {
            output_dir: root.join("output").to_string_lossy().into_owned(),
            records_dir: root.join("recordings").to_string_lossy().into_owned(),
            downloads_dir: root.join("downloads").to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    /// Fill paths that were absent in older configuration files.
    pub fn fill_missing(&mut self, root: &Path) {
        // Account references are compared against `Account.id` after trimming
        // (resolution trims the selector), so normalize the stored value too:
        // whitespace-padded ids then work consistently in settings, snapshots
        // and the UI badges instead of only on the resolution path.
        self.recording_account_id = self.recording_account_id.trim().to_string();
        let defaults = Self::for_dir(root);
        if self.output_dir.trim().is_empty() {
            self.output_dir = defaults.output_dir;
        }
        if self.records_dir.trim().is_empty() {
            self.records_dir = defaults.records_dir;
        }
        if self.downloads_dir.trim().is_empty() {
            self.downloads_dir = defaults.downloads_dir;
        }
        if self.webhook_port < 1024 {
            self.webhook_port = 23572;
        }
        if self.monitor_interval_secs < 5 {
            self.monitor_interval_secs = 15;
        }
        if self.subscription_check_minutes == 0 {
            self.subscription_check_minutes = 60;
        }
        if self.recorder_name_rule.trim().is_empty() {
            self.recorder_name_rule = default_recorder_name_rule();
        }
        if !(80..=30000).contains(&self.recorder_quality) {
            self.recorder_quality = default_recorder_quality();
        }
        if self.recorder_max_concurrent == 0 {
            self.recorder_max_concurrent = default_recorder_max_concurrent();
        }
        // A zero stagger explicitly permits concurrent checks without a delay.
        // `bili_*` overrides default to 0 (inherit global settings) via serde
        // `#[serde(default)]`; leave any configured value untouched.
    }

    /// Copy safe for issue reports/diagnostics: webhook URLs and channel
    /// tokens/targets are replaced, while the real settings stay untouched.
    pub fn redacted_for_export(&self) -> Self {
        let mut copy = self.clone();
        if !copy.notify_webhook_url.trim().is_empty() {
            copy.notify_webhook_url = "[REDACTED]".into();
        }
        for channel in &mut copy.notification_channels {
            if !channel.url.trim().is_empty() {
                channel.url = "[REDACTED]".into();
            }
            if !channel.token.trim().is_empty() {
                channel.token = "[REDACTED]".into();
            }
            if !channel.target.trim().is_empty() {
                channel.target = "[REDACTED]".into();
            }
            if !channel.username.trim().is_empty() {
                channel.username = "[REDACTED]".into();
            }
        }
        copy
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: AppearancePref::System,
            accent: AccentPref::Blue,
            density: DensityPref::Normal,
            font_size: 14,
            reduce_motion: false,
            high_contrast: false,
            show_room_covers: true,
            compact_room_cards: false,
            autostart_silent: false,
            close_behavior: CloseBehavior::Exit,
            minimize_behavior: MinimizeBehavior::Minimize,
            output_dir: String::new(),
            records_dir: String::new(),
            downloads_dir: String::new(),
            ffmpeg_path: String::new(),
            ffprobe_path: String::new(),
            danmaku_factory_path: String::new(),
            recorder_engine: RecorderEngine::Ffmpeg,
            recorder_quality: default_recorder_quality(),
            monitor_preview_quality: default_monitor_preview_quality(),
            recorder_stream_format: RecorderStreamFormat::Auto,
            recorder_stream_codec: RecorderStreamCodec::Auto,
            recorder_output_format: RecorderOutputFormat::Auto,
            recorder_segment_mode: RecorderSegmentMode::Off,
            recorder_segment_minutes: default_segment_minutes(),
            recorder_segment_size_mb: default_segment_size_mb(),
            recorder_name_rule: default_recorder_name_rule(),
            recorder_max_concurrent: default_recorder_max_concurrent(),
            recorder_wait_ms: default_recorder_wait_ms(),
            recorder_save_cover: false,
            recorder_quality_retry: 0,
            recorder_record_retry_immediately: true,
            recorder_danmaku_chat: false,
            recorder_danmaku_gift: false,
            recorder_danmaku_superchat: false,
            recorder_danmaku_guard: false,
            recorder_danmaku_room_change: false,
            recorder_danmaku_server_timestamp: true,
            recorder_danmaku_raw: false,
            recording_account_id: String::new(),
            recorder_only_audio: false,
            recorder_custom_host: String::new(),
            recorder_title_keywords: String::new(),
            recorder_handle_time_start: String::new(),
            recorder_handle_time_end: String::new(),
            recorder_notify_start: false,
            recorder_notify_end: false,
            mesio_path: String::new(),
            biliup_path: String::new(),
            biliup_account: String::new(),
            recording_space_threshold_gib: 0,
            max_concurrent: -1,
            max_concurrent_encode: 1,
            max_concurrent_sync: 1,
            max_concurrent_upload: 1,
            max_concurrent_download: 2,
            max_concurrent_other: 2,
            webhook_port: 23572,
            auto_start_webhook: true,
            webhook_allow_external_files: false,
            webhook_blacklist: String::new(),
            monitor_interval_secs: 15,
            bili_monitor_interval_secs: 0,
            bili_recorder_max_concurrent: 0,
            bili_recorder_wait_ms: 0,
            subscription_check_minutes: 60,
            break_merge_minutes: 0,
            notify_webhook_url: String::new(),
            notify_task_finished: false,
            notify_task_title_template: String::new(),
            notify_task_body_template: String::new(),
            notify_task_success: true,
            notify_task_failure: true,
            notify_task_cancelled: true,
            notify_live_start: false,
            notify_subscription_new: false,
            notify_task_kinds: TaskKind::ALL.to_vec(),
            notification_channels: Vec::new(),
            default_danmaku: DanmakuOptions::default(),
            default_encode: EncodeOptions::default(),
            default_upload: UploadDefaults::default(),
        }
    }
}

// ---------------------------------------------------------------------------
// Platform accounts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AccountPlatform {
    #[default]
    Bilibili,
}

impl AccountPlatform {
    pub const ALL: [(Self, &'static str); 1] = [(Self::Bilibili, "B 站")];

    pub fn label(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(value, _)| *value == self)
            .map(|(_, label)| *label)
            .unwrap_or("未知平台")
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Bilibili => "bilibili",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AccountProvider {
    #[default]
    Biliup,
}

impl AccountProvider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Biliup => "biliup",
        }
    }
}

/// Non-secret metadata for one account. Credentials stay in the authentication
/// provider (currently biliup and its own credential directory).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Account {
    /// Stable application-side identifier. Tasks and settings reference this,
    /// never a display nickname or the provider's mutable default account.
    pub id: String,
    #[serde(default)]
    pub platform: AccountPlatform,
    #[serde(default)]
    pub provider: AccountProvider,
    /// The provider's own stable lookup key (a named biliup account).
    pub backend_key: String,
    pub uid: Option<u64>,
    #[serde(default)]
    pub nickname: String,
    #[serde(default)]
    pub avatar: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub expires_at_iso: Option<String>,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub has_access_token: bool,
    #[serde(default)]
    pub last_synced_at: Option<DateTime<Utc>>,
}

impl Account {
    pub fn display_name(&self) -> &str {
        if self.nickname.trim().is_empty() {
            self.backend_key.as_str()
        } else {
            self.nickname.as_str()
        }
    }

    pub fn is_usable(&self) -> bool {
        self.uid.is_some() && matches!(self.status.as_str(), "valid" | "expiring_soon")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AccountStore {
    #[serde(default)]
    pub accounts: Vec<Account>,
    /// biliup still has an unmanaged legacy `cookies.json`. It is surfaced only
    /// as a warning; all application operations use explicit named accounts.
    #[serde(default)]
    pub legacy_default_cookie: bool,
}

/// Persistent metadata sidecar for one application-trash entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrashMeta {
    pub original_path: String,
    pub trashed_at_ms: i64,
    pub size_bytes: u64,
}

/// One entry shown in the application trash list. `original_path` is absent
/// for legacy/hand-copied files without a metadata sidecar.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrashEntry {
    pub trashed_path: String,
    pub name: String,
    pub original_path: Option<String>,
    pub size_bytes: u64,
    pub trashed_at_ms: i64,
}

// ---------------------------------------------------------------------------
// Notification channels
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotificationChannelKind {
    /// Existing JSON POST contract (source/title/body/occurred_at).
    #[default]
    Webhook,
    Telegram,
    ServerChan,
    Ntfy,
    Wecom,
    Dingtalk,
    Bark,
    /// SMTP over implicit TLS (`smtps://host:port`), AUTH LOGIN.
    Email,
}

impl NotificationChannelKind {
    pub const ALL: [(Self, &'static str); 8] = [
        (Self::Webhook, "通用 WebHook"),
        (Self::Telegram, "Telegram Bot"),
        (Self::ServerChan, "Server 酱"),
        (Self::Ntfy, "ntfy"),
        (Self::Wecom, "企业微信群机器人"),
        (Self::Dingtalk, "钉钉机器人"),
        (Self::Bark, "Bark（iOS）"),
        (Self::Email, "邮件 SMTP"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(k, _)| *k == self).map(|(_, l)| *l).unwrap_or("通用 WebHook")
    }
}

/// One outbound notification channel. Secrets are stored in settings.json
/// (plain local data, like the rest of the settings); diagnostics redact them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct NotificationChannel {
    pub id: String,
    pub name: String,
    pub kind: NotificationChannelKind,
    pub enabled: bool,
    /// Server/base URL or webhook URL. Empty uses the kind's official default
    /// where one exists (Telegram, ServerChan, Bark).
    pub url: String,
    /// Bot token, ServerChan SendKey, Bark device key, ntfy bearer token, ...
    pub token: String,
    /// Telegram chat id / ntfy topic; unused by some kinds.
    pub target: String,
    /// SMTP username and sender address for the Email kind.
    pub username: String,
}

/// Strict HTTP(S) URL check used for notification endpoints and the legacy
/// outbound webhook. The `url` parser rejects empty hosts (`http://:80`),
/// invalid ports (`http://host:bad`, `:99999`) and non-HTTP schemes.
pub fn is_valid_http_url(input: &str) -> bool {
    let text = input.trim();
    if text.is_empty() || text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    url::Url::parse(text).is_ok_and(|parsed| {
        matches!(parsed.scheme(), "http" | "https")
            && parsed.host_str().is_some_and(|host| !host.is_empty())
    })
}

/// Deliberately small address sanity check for SMTP envelope fields. It is
/// not intended to accept every RFC 5322 mailbox, only ordinary ASCII
/// addresses and to reject whitespace/header-injection characters.
pub fn is_plausible_email_address(input: &str) -> bool {
    let text = input.trim();
    if text.is_empty() || text.len() > 254 || !text.is_ascii() || text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    let mut parts = text.split('@');
    let Some(local) = parts.next() else { return false };
    let Some(domain) = parts.next() else { return false };
    if parts.next().is_some() || local.is_empty() || local.len() > 64 || domain.is_empty() || domain.len() > 253 {
        return false;
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return false;
    }
    if local.chars().any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>' | '(' | ')' | '[' | ']' | '\\' | ',' | ';' | ':' | '"')) {
        return false;
    }
    if !domain.contains('.') || domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return false;
    }
    domain.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

pub fn notification_member_phones(input: &str) -> Result<Vec<&str>, String> {
    let mut phones = Vec::new();
    for phone in input.split([',', '，']).map(str::trim).filter(|phone| !phone.is_empty()) {
        if !(7..=15).contains(&phone.len()) || !phone.bytes().all(|digit| digit.is_ascii_digit()) {
            return Err("成员手机号应为 7 至 15 位数字，多个号码用逗号分隔".into());
        }
        if !phones.contains(&phone) {
            phones.push(phone);
        }
        if phones.len() > 20 {
            return Err("单个渠道最多提醒 20 位成员".into());
        }
    }
    Ok(phones)
}

impl NotificationChannel {
    pub fn create(kind: NotificationChannelKind, name: &str, url: &str, token: &str, target: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.trim().to_string(),
            kind,
            enabled: true,
            url: url.trim().to_string(),
            token: token.trim().to_string(),
            target: target.trim().to_string(),
            username: String::new(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("请填写渠道名称（用于区分多个通知目标）".into());
        }
        for (label, value) in [("名称", &self.name), ("地址", &self.url), ("密钥 / Token", &self.token), ("目标 / Chat ID / Topic", &self.target), ("用户名 / 发件邮箱", &self.username)] {
            if value.chars().any(|c| c == '\r' || c == '\n') {
                return Err(format!("{label}不能包含换行"));
            }
        }
        let url = self.url.trim();
        if self.kind != NotificationChannelKind::Email && !url.is_empty() && !is_valid_http_url(url) {
            return Err("渠道地址需是带有效主机与端口的 http(s):// 地址，且不能包含空白".into());
        }
        let token = self.token.trim();
        let target = self.target.trim();
        if matches!(self.kind, NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk) {
            notification_member_phones(target)?;
        } else if self.kind != NotificationChannelKind::Email && target.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("目标 / Chat ID / Topic 不能包含空白".into());
        }
        match self.kind {
            NotificationChannelKind::Webhook | NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk => {
                if url.is_empty() {
                    return Err(format!("{} 需要一个 Webhook 地址", self.kind.label()));
                }
            }
            NotificationChannelKind::Telegram => {
                if token.is_empty() {
                    return Err("Telegram 需要 Bot Token".into());
                }
                if target.is_empty() {
                    return Err("Telegram 需要 Chat ID".into());
                }
            }
            NotificationChannelKind::ServerChan => {
                if token.is_empty() {
                    return Err("Server 酱需要 SendKey".into());
                }
            }
            NotificationChannelKind::Ntfy => {
                if url.is_empty() {
                    return Err("ntfy 需要服务器地址（如 https://ntfy.sh）".into());
                }
                if target.is_empty() {
                    return Err("ntfy 需要 topic".into());
                }
                if !target.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
                    return Err("ntfy topic 只能包含字母、数字、-、_、.".into());
                }
            }
            NotificationChannelKind::Bark => {
                if token.is_empty() {
                    return Err("Bark 需要设备 key".into());
                }
            }
            NotificationChannelKind::Email => {
                let username = self.username.trim();
                if !is_plausible_email_address(username) {
                    return Err("邮件 SMTP 需要有效的发件邮箱（同时作为 SMTP 用户名）".into());
                }
                if token.is_empty() {
                    return Err("邮件 SMTP 需要密码或授权码".into());
                }
                let parsed = url::Url::parse(url).map_err(|_| "邮件 SMTP 地址需为 smtps://主机[:端口] 或 smtp://主机[:端口] 的形式".to_string())?;
                if !matches!(parsed.scheme(), "smtps" | "smtp") || parsed.host_str().is_none_or(|h| h.is_empty()) || parsed.username() != "" || parsed.password().is_some() {
                    return Err("邮件 SMTP 地址需为 smtps://主机[:端口]（隐式 TLS）或 smtp://主机[:端口]（STARTTLS），不带账号密码；省略端口时默认分别为 465 / 587，例如 smtps://smtp.qq.com:465".into());
                }
                if target.is_empty() {
                    return Err("邮件 SMTP 需要至少一个收件邮箱（多个用逗号分隔）".into());
                }
                for address in target.split([',', ';']).map(str::trim).filter(|a| !a.is_empty()) {
                    if !is_plausible_email_address(address) {
                        return Err(format!("收件邮箱格式不正确：{address}"));
                    }
                }
                if target.split([',', ';']).map(str::trim).filter(|a| !a.is_empty()).count() > 16 {
                    return Err("邮件 SMTP 最多支持 16 个收件邮箱".into());
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Encoding and danmaku options
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Encoder {
    H264,
    Hevc,
    Av1,
    H264Qsv,
    HevcQsv,
    Av1Qsv,
    H264Nvenc,
    HevcNvenc,
    Av1Nvenc,
    H264Amf,
    HevcAmf,
    /// CPU libx265 with 10-bit 4:2:0 output.
    Hevc10,
    /// CPU SVT-AV1 with 10-bit 4:2:0 output.
    Av1TenBit,
    Copy,
}

impl Encoder {
    pub const ALL: [(Encoder, &'static str); 14] = [
        (Encoder::H264, "H.264 · CPU (libx264)"),
        (Encoder::Hevc, "H.265 · CPU (libx265)"),
        (Encoder::Av1, "AV1 · CPU (SVT-AV1)"),
        (Encoder::Hevc10, "H.265 10-bit · CPU (libx265)"),
        (Encoder::Av1TenBit, "AV1 10-bit · CPU (SVT-AV1)"),
        (Encoder::H264Qsv, "H.264 · Intel QSV"),
        (Encoder::HevcQsv, "H.265 · Intel QSV"),
        (Encoder::Av1Qsv, "AV1 · Intel QSV"),
        (Encoder::H264Nvenc, "H.264 · NVIDIA NVENC"),
        (Encoder::HevcNvenc, "H.265 · NVIDIA NVENC"),
        (Encoder::Av1Nvenc, "AV1 · NVIDIA NVENC"),
        (Encoder::H264Amf, "H.264 · AMD AMF"),
        (Encoder::HevcAmf, "H.265 · AMD AMF"),
        (Encoder::Copy, "仅封装 · 不重新编码"),
    ];

    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("H.264")
    }

    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            Encoder::H264 => "libx264",
            Encoder::Hevc => "libx265",
            Encoder::Av1 => "libsvtav1",
            Encoder::H264Qsv => "h264_qsv",
            Encoder::HevcQsv => "hevc_qsv",
            Encoder::Av1Qsv => "av1_qsv",
            Encoder::H264Nvenc => "h264_nvenc",
            Encoder::HevcNvenc => "hevc_nvenc",
            Encoder::Av1Nvenc => "av1_nvenc",
            Encoder::H264Amf => "h264_amf",
            Encoder::HevcAmf => "hevc_amf",
            Encoder::Hevc10 => "libx265",
            Encoder::Av1TenBit => "libsvtav1",
            Encoder::Copy => "copy",
        }
    }

    pub fn is_qsv(self) -> bool {
        matches!(self, Encoder::H264Qsv | Encoder::HevcQsv | Encoder::Av1Qsv)
    }

    pub fn is_nvenc(self) -> bool {
        matches!(self, Encoder::H264Nvenc | Encoder::HevcNvenc | Encoder::Av1Nvenc)
    }

    pub fn is_amf(self) -> bool {
        matches!(self, Encoder::H264Amf | Encoder::HevcAmf)
    }

    pub fn is_copy(self) -> bool {
        matches!(self, Encoder::Copy)
    }

    pub fn is_av1(self) -> bool {
        matches!(self, Encoder::Av1 | Encoder::Av1Qsv | Encoder::Av1Nvenc | Encoder::Av1TenBit)
    }

    pub fn is_10bit(self) -> bool {
        matches!(self, Encoder::Hevc10 | Encoder::Av1TenBit)
    }

    /// Presets offered in the UI for this encoder.
    pub fn presets(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Encoder::Av1 | Encoder::Av1TenBit => &[
                ("10", "最快 · 10"),
                ("8", "较快 · 8"),
                ("6", "均衡 · 6"),
                ("4", "较慢 · 4"),
            ],
            Encoder::H264 | Encoder::Hevc | Encoder::Hevc10 => &[
                ("veryfast", "很快"),
                ("fast", "较快"),
                ("medium", "均衡"),
                ("slow", "较慢"),
                ("veryslow", "很慢"),
            ],
            Encoder::H264Qsv | Encoder::HevcQsv | Encoder::Av1Qsv => &[
                ("veryfast", "很快"),
                ("faster", "较快"),
                ("medium", "均衡"),
                ("slow", "较慢"),
            ],
            Encoder::H264Nvenc | Encoder::HevcNvenc | Encoder::Av1Nvenc => &[
                ("p1", "最快 · p1"),
                ("p3", "较快 · p3"),
                ("p5", "均衡 · p5"),
                ("p7", "很慢 · p7"),
            ],
            Encoder::H264Amf | Encoder::HevcAmf => &[
                ("balanced", "均衡"),
                ("speed", "更快"),
                ("quality", "更高质量"),
            ],
            Encoder::Copy => &[],
        }
    }

    pub fn default_preset(self) -> &'static str {
        self.presets().first().map(|(v, _)| *v).unwrap_or("")
    }
}

fn default_all_task_kinds() -> Vec<TaskKind> {
    TaskKind::ALL.to_vec()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum QualityMode {
    Crf { value: i32 },
    Bitrate { kbps: u32 },
}

impl Default for QualityMode {
    fn default() -> Self {
        QualityMode::Crf { value: 23 }
    }
}

impl QualityMode {
    pub fn value(self) -> i32 {
        match self {
            QualityMode::Crf { value } => value,
            QualityMode::Bitrate { kbps } => kbps as i32,
        }
    }

    pub fn is_crf(self) -> bool {
        matches!(self, QualityMode::Crf { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Copy,
    Aac,
    Mp3,
    Opus,
    None,
}

impl AudioCodec {
    pub const ALL: [(AudioCodec, &'static str); 5] = [
        (AudioCodec::Copy, "保留原音轨"),
        (AudioCodec::Aac, "AAC"),
        (AudioCodec::Mp3, "MP3"),
        (AudioCodec::Opus, "Opus"),
        (AudioCodec::None, "不要音频"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("保留原音轨")
    }
    pub fn ffmpeg_name(self) -> &'static str {
        match self {
            AudioCodec::Copy => "copy",
            AudioCodec::Aac => "aac",
            AudioCodec::Mp3 => "libmp3lame",
            AudioCodec::Opus => "libopus",
            AudioCodec::None => "none",
        }
    }
    pub fn bitrate_kbps(self) -> Option<u32> {
        match self {
            AudioCodec::Aac | AudioCodec::Mp3 => Some(192),
            AudioCodec::Opus => Some(160),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EncodeOptions {
    pub encoder: Encoder,
    pub quality: QualityMode,
    pub audio: AudioCodec,
    pub preset: String,
    /// Fit inside this frame and pad the remainder (never stretches).
    pub resolution: Option<[u32; 2]>,
    /// Intel QSV decode zero-copy for pure transcodes. Ignored for burn-ins.
    pub hardware_decode: bool,
    /// Output frame rate in fps; 0 keeps the source frame rate.
    pub fps: u32,
    /// Audio bitrate in kbps for AAC/MP3/Opus; 0 uses the codec default
    /// (AAC/MP3 192k, Opus 160k). Must be 0 when audio is Copy or None.
    pub audio_bitrate_kbps: u32,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            encoder: Encoder::H264,
            quality: QualityMode::Crf { value: 23 },
            audio: AudioCodec::Aac,
            preset: "medium".into(),
            resolution: None,
            hardware_decode: false,
            fps: 0,
            audio_bitrate_kbps: 0,
        }
    }
}

impl EncodeOptions {
    pub fn validate(&self) -> Result<(), String> {
        if self.fps > 240 {
            return Err("输出帧率需在 0–240 fps 之间（0 表示保持原帧率）".into());
        }
        if self.encoder.is_copy() && self.fps > 0 {
            return Err("仅封装模式不能修改输出帧率；请改用重新编码，或把帧率设为 0".into());
        }
        if self.audio_bitrate_kbps != 0 && !(32..=512).contains(&self.audio_bitrate_kbps) {
            return Err("音频码率需在 32–512 kbps 之间，或填 0 使用编码器默认".into());
        }
        if self.audio_bitrate_kbps != 0 && matches!(self.audio, AudioCodec::Copy | AudioCodec::None) {
            return Err("保留原音轨或不要音频时不能自定义音频码率；请把音频码率设为 0 或改用可重编码的音频".into());
        }
        if self.encoder.is_copy() {
            if self.audio != AudioCodec::Copy {
                return Err("仅封装模式下，音频必须保留原音轨".into());
            }
            if self.resolution.is_some() {
                return Err("仅封装模式不能同时修改分辨率；请改用重新编码，或取消分辨率限制".into());
            }
            return Ok(());
        }
        match self.quality {
            QualityMode::Crf { value } => {
                let max = if self.encoder.is_av1() { 63 } else { 51 };
                if !(0..=max).contains(&value) {
                    return Err(format!("CRF 需在 0–{max} 之间"));
                }
            }
            QualityMode::Bitrate { kbps } => {
                if !(100..=100_000).contains(&kbps) {
                    return Err("视频码率需在 100–100000 kbps 之间".into());
                }
            }
        }
        if self.encoder.is_qsv() && matches!(self.quality, QualityMode::Crf { value } if value > 51) {
            return Err("QSV 的全局质量值需在 0–51 之间".into());
        }
        if self.encoder.is_nvenc() && matches!(self.quality, QualityMode::Crf { value } if value > 51) {
            return Err("NVENC 的质量值需在 0–51 之间".into());
        }
        if self.encoder.is_amf() && matches!(self.quality, QualityMode::Crf { value } if value > 51) {
            return Err("AMF 的质量值需在 0–51 之间".into());
        }
        let allowed = self.encoder.presets();
        if !allowed.is_empty() && !allowed.iter().any(|(v, _)| *v == self.preset) {
            return Err(format!("编码器 {} 不支持预设“{}”", self.encoder.label(), self.preset));
        }
        if self.hardware_decode && !self.encoder.is_qsv() {
            return Err("只有 Intel QSV 编码器可以使用 QSV 硬件解码".into());
        }
        if let Some([w, h]) = self.resolution {
            if w < 64 || h < 64 || w > 16_384 || h > 16_384 || w % 2 != 0 || h % 2 != 0 {
                return Err("目标分辨率需为 64–16384 之间的偶数".into());
            }
        }
        Ok(())
    }
}

/// Common subset of DanmakuFactory configuration exposed in the UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DanmakuOptions {
    pub resolution: [u32; 2],
    pub font_name: String,
    pub font_size: u32,
    pub scroll_time: f64,
    pub fixed_time: f64,
    pub density: i32,
    pub display_area: f64,
    pub scroll_area: f64,
    /// 1..=255, mirrors DanmakuFactory's `--opacity`.
    pub opacity: u32,
    pub outline: f64,
    pub shadow: f64,
    pub bold: bool,
    pub save_blocked: bool,
    /// One keyword/regex per line. Lines starting with `#` are ignored.
    pub blacklist: String,
    pub blacklist_regex: bool,
}

impl Default for DanmakuOptions {
    fn default() -> Self {
        Self {
            resolution: [1920, 1080],
            font_name: "Microsoft YaHei".into(),
            font_size: 40,
            scroll_time: 12.0,
            fixed_time: 5.0,
            density: 0,
            display_area: 1.0,
            scroll_area: 0.7,
            opacity: 255,
            outline: 1.0,
            shadow: 0.0,
            bold: false,
            save_blocked: true,
            blacklist: String::new(),
            blacklist_regex: false,
        }
    }
}

impl DanmakuOptions {
    pub fn validate(&self) -> Result<(), String> {
        let [w, h] = self.resolution;
        if w < 160 || h < 90 || w > 7680 || h > 4320 {
            return Err("弹幕分辨率需在 160×90 到 7680×4320 之间".into());
        }
        if self.font_name.trim().is_empty() {
            return Err("弹幕字体不能为空".into());
        }
        if !(8..=200).contains(&self.font_size) {
            return Err("弹幕字号需在 8–200 之间".into());
        }
        if !(1.0..=60.0).contains(&self.scroll_time) || !(0.5..=60.0).contains(&self.fixed_time) {
            return Err("滚动/停留时间超出合理范围".into());
        }
        if !(-1..=10_000).contains(&self.density) {
            return Err("同屏密度需为 -1（不重叠）、0（不限）或正整数".into());
        }
        if !(0.05..=1.0).contains(&self.display_area) || !(0.05..=1.0).contains(&self.scroll_area) {
            return Err("显示区域与滚动区域需在 0.05–1.0 之间".into());
        }
        if !(1..=255).contains(&self.opacity) {
            return Err("弹幕不透明度需在 1–255 之间".into());
        }
        if !(0.0..=4.0).contains(&self.outline) || !(0.0..=4.0).contains(&self.shadow) {
            return Err("描边与阴影需在 0–4 之间（DanmakuFactory 的范围）".into());
        }
        let rules: Vec<&str> = blacklist_rules(&self.blacklist).collect();
        if rules.len() > 4096 {
            return Err("黑名单规则不能超过 4096 行".into());
        }
        if rules.iter().any(|line| line.len() > 500) {
            return Err("单条黑名单规则不能超过 500 字符".into());
        }
        Ok(())
    }
}

pub fn blacklist_rules(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#'))
}

// ---------------------------------------------------------------------------
// Task specifications
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Transcode,
    Burn,
    DanmakuConvert,
    AudioExtract,
    Merge,
    Repair,
    Clip,
    HotProgress,
    Download,
    Upload,
    Sync,
    Webdav,
}

impl TaskKind {
    pub const ALL: [TaskKind; 12] = [
        TaskKind::Transcode,
        TaskKind::Burn,
        TaskKind::DanmakuConvert,
        TaskKind::AudioExtract,
        TaskKind::Merge,
        TaskKind::Repair,
        TaskKind::Clip,
        TaskKind::HotProgress,
        TaskKind::Download,
        TaskKind::Upload,
        TaskKind::Sync,
        TaskKind::Webdav,
    ];
    pub fn label(self) -> &'static str {
        match self {
            TaskKind::Transcode => "转码",
            TaskKind::Burn => "弹幕压制",
            TaskKind::DanmakuConvert => "弹幕转换",
            TaskKind::AudioExtract => "音频提取",
            TaskKind::Merge => "视频合并",
            TaskKind::Repair => "FLV 修复",
            TaskKind::Clip => "视频切片",
            TaskKind::HotProgress => "高能进度",
            TaskKind::Download => "视频下载",
            TaskKind::Upload => "B站上传",
            TaskKind::Sync => "文件同步",
            TaskKind::Webdav => "WebDAV 同步",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscodeSpec {
    pub input: String,
    pub output: String,
    pub encode: EncodeOptions,
    #[serde(default)]
    pub trim_start: f64,
    #[serde(default)]
    pub trim_duration: Option<f64>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HotProgressOverlayOptions {
    pub interval_seconds: f64,
    pub height: u32,
    pub color: String,
    pub fill_color: String,
}

impl Default for HotProgressOverlayOptions {
    fn default() -> Self {
        Self { interval_seconds: 10.0, height: 60, color: "#F9F5F3".into(), fill_color: "#333333".into() }
    }
}

impl HotProgressOverlayOptions {
    pub fn validate(&self) -> Result<(), String> {
        if !self.interval_seconds.is_finite() || !(0.5..=600.0).contains(&self.interval_seconds) {
            return Err("高能进度采样间隔需在 0.5–600 秒之间".into());
        }
        if !(20..=300).contains(&self.height) {
            return Err("高能进度条高度需在 20–300 像素之间".into());
        }
        parse_hex_color(&self.color)?;
        parse_hex_color(&self.fill_color)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BurnSpec {
    pub input: String,
    /// `.xml`, `.ass`/`.ssa`, or `.srt`.
    pub subtitle: String,
    pub output: String,
    pub encode: EncodeOptions,
    /// Used when `subtitle` is XML.
    pub danmaku: DanmakuOptions,
    #[serde(default)]
    pub subtitle_offset_seconds: f64,
    #[serde(default)]
    pub trim_start: f64,
    #[serde(default)]
    pub trim_duration: Option<f64>,
    #[serde(default)]
    pub fonts_dir: String,
    #[serde(default)]
    pub overwrite: bool,
    /// Optional animated hot-progress bar overlaid at the bottom of the
    /// burned-in video. Width follows the source; duration follows source.
    #[serde(default)]
    pub hot_progress_overlay: Option<HotProgressOverlayOptions>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DanmakuConvertSpec {
    pub input: String,
    pub output: String,
    pub options: DanmakuOptions,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Mp3,
    Aac,
    Opus,
    Flac,
}

impl AudioFormat {
    pub const ALL: [(AudioFormat, &'static str); 4] = [
        (AudioFormat::Mp3, "MP3 · .mp3"),
        (AudioFormat::Aac, "AAC · .m4a"),
        (AudioFormat::Opus, "Opus · .opus"),
        (AudioFormat::Flac, "FLAC · .flac（无损）"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("MP3")
    }
    pub fn extension(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "mp3",
            AudioFormat::Aac => "m4a",
            AudioFormat::Opus => "opus",
            AudioFormat::Flac => "flac",
        }
    }
    pub fn codec(self) -> &'static str {
        match self {
            AudioFormat::Mp3 => "libmp3lame",
            AudioFormat::Aac => "aac",
            AudioFormat::Opus => "libopus",
            AudioFormat::Flac => "flac",
        }
    }
    pub fn default_bitrate(self) -> u32 {
        match self {
            AudioFormat::Mp3 | AudioFormat::Aac => 192,
            AudioFormat::Opus => 128,
            AudioFormat::Flac => 0,
        }
    }
    pub fn bitrate_bounds(self) -> Option<(u32, u32)> {
        match self {
            AudioFormat::Mp3 | AudioFormat::Aac => Some((64, 320)),
            AudioFormat::Opus => Some((32, 256)),
            AudioFormat::Flac => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioExtractSpec {
    pub input: String,
    pub output: String,
    pub format: AudioFormat,
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MergeSpec {
    pub inputs: Vec<String>,
    pub output: String,
    /// `None` means concat + stream copy. `Some` re-encodes with these options.
    #[serde(default)]
    pub encode: Option<EncodeOptions>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RepairEngine {
    /// In-process BililiveRecorder FLV fixer.
    #[default]
    Bililive,
    /// mesio CLI `--fix` (BiliLive-Tools parity).
    Mesio,
}

impl RepairEngine {
    pub const ALL: [(Self, &'static str); 2] = [
        (Self::Bililive, "录播姬（内嵌库）"),
        (Self::Mesio, "mesio CLI"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(value, _)| *value == self)
            .map(|(_, label)| *label)
            .unwrap_or("录播姬")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RepairSpec {
    pub input: String,
    pub output: String,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub engine: RepairEngine,
}

/// FLV repair is FLV-only since the FFmpeg repair path was removed. Repair
/// specs queued under the old MP4-capable UI are rejected with these explicit
/// messages: they are never converted to FLV or silently routed to FFmpeg.
pub(crate) const REPAIR_INPUT_NOT_FLV: &str = "FLV 修复仅支持 .flv 输入文件；旧版对 .mp4 等格式的修复任务已停用，不会自动转换格式或回退到 FFmpeg。请改用转码等工具处理非 FLV 素材。";
pub(crate) const REPAIR_OUTPUT_NOT_FLV: &str = "FLV 修复输出必须使用 .flv 扩展名；旧版 .mp4 修复任务已停用，不会自动更改输出格式。";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClipSpec {
    pub input: String,
    pub output: String,
    pub start_seconds: f64,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    /// `None` means stream copy (keyframe-aligned, fast).
    #[serde(default)]
    pub encode: Option<EncodeOptions>,
    #[serde(default)]
    pub overwrite: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HotProgressSpec {
    /// `.xml` danmaku or `.ass` subtitle used as the activity signal.
    pub input: String,
    pub output: String,
    pub width: u32,
    pub height: u32,
    pub interval_seconds: f64,
    pub duration_seconds: f64,
    pub color: String,
    pub fill_color: String,
    #[serde(default)]
    pub overwrite: bool,
}

/// Upload lines accepted by biliup 1.5.1 (`upload --line` / `video append --line`).
pub const UPLOAD_LINES: &[&str] = &["bldsa", "cnbldsa", "andsa", "atdsa", "bda2", "cnbd", "anbd", "atbd", "tx", "cntx", "antx", "attx", "txa", "alia", "estx", "akbd"];

/// Explicit anonymous download marker. It is deliberately not a UUID, so it
/// can never collide with a managed account id. Older records with both
/// account fields empty are *unresolved legacy defaults*, not anonymous.
pub const ANONYMOUS_ACCOUNT_ID: &str = "anonymous";

fn default_upload_limit() -> u32 {
    3
}

/// Post-upload plan attached to a new submission: optional season section,
/// a comment (optionally pinned) and whether approved source files may be moved
/// to the application trash. Everything defaults to off/empty.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(default)]
pub struct UploadPost {
    pub season_section: String,
    pub comment: String,
    pub pin_comment: bool,
    pub recycle_source: bool,
    pub recycle_after_submit: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UploadSpec {
    pub files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub part_titles: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_expected_parts: Option<usize>,
    pub title: String,
    #[serde(default)]
    pub desc: String,
    #[serde(default)]
    pub tags: String,
    #[serde(default = "default_tid")]
    pub tid: u32,
    /// 1 original, 2 reprint.
    #[serde(default = "default_one")]
    pub copyright: u8,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub cover: String,
    /// Stable application account id. New tasks must set this; `account`
    /// carries the provider key resolved at admission and is retained for
    /// compatibility with earlier releases.
    #[serde(default)]
    pub account_id: String,
    #[serde(default)]
    pub account: String,
    #[serde(default = "default_submit")]
    pub submit: String,
    /// Space dynamic text posted together with the video (biliup `--dynamic`).
    #[serde(default)]
    pub dynamic: String,
    /// Original works only: prohibit reprinting (biliup `--no-reprint 1`).
    #[serde(default)]
    pub no_reprint: bool,
    /// Make the submission visible only to the uploader (`--is-only-self`).
    #[serde(default)]
    pub only_self: bool,
    #[serde(default)]
    pub dolby: bool,
    #[serde(default)]
    pub hires: bool,
    #[serde(default)]
    pub up_selection_reply: bool,
    #[serde(default)]
    pub up_close_reply: bool,
    #[serde(default)]
    pub up_close_danmu: bool,
    /// Scheduled publish time as a 10-digit Unix timestamp. 0 = publish now.
    /// biliup requires the scheduled time to be at least four hours ahead.
    #[serde(default)]
    pub dtime: i64,
    /// When non-empty, append `files` as new parts to this existing Bilibili
    /// video (BV… or av…) instead of creating a new submission. Title /
    /// description / cover / schedule / visibility metadata is then ignored.
    #[serde(default)]
    pub append_to: String,
    /// Explicit append mode. Keeps the mode even while the target field is
    /// empty/invalid (so an empty append draft can never fall back to a normal
    /// new upload). `append_to` non-empty without this flag is also treated as
    /// append for forward/backward robustness.
    #[serde(default)]
    pub append_only: bool,
    /// Optional biliup upload line (`--line`); empty lets biliup decide.
    #[serde(default)]
    pub line: String,
    /// Maximum concurrent uploads per video (`--limit`), default 3.
    #[serde(default = "default_upload_limit")]
    pub limit: u32,
    /// Ask the platform not to stamp its automatic watermark on this upload
    /// (biliup `--extra-fields '{"watermark":{"state":0}}'`). Only new
    /// submissions use it; append mode never edits the existing video.
    #[serde(default)]
    pub no_watermark: bool,
    /// Post-upload plan (season/comment/pin/recycle). Ignored in append mode.
    #[serde(default)]
    pub post: UploadPost,
}

fn default_tid() -> u32 { 171 }
fn default_one() -> u8 { 1 }
fn default_submit() -> String { "app".into() }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DownloadSpec {
    pub url: String,
    pub output_dir: String,
    /// biliup named account. Empty explicitly requests biliup's anonymous
    /// download path; application UI usually preselects a usable account.
    #[serde(default)]
    pub account: String,
    /// Stable application account id. Empty with an empty `account` means
    /// explicit anonymous download.
    #[serde(default)]
    pub account_id: String,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default)]
    pub all_pages: bool,
    #[serde(default)]
    pub audio_only: bool,
    /// Download only the cover image instead of a video.
    #[serde(default)]
    pub cover_only: bool,
    /// Download only generated/uploader subtitles as SRT.
    #[serde(default)]
    pub subtitle_only: bool,
    /// Preferred subtitle language when `subtitle_only` is set (e.g. zh-CN).
    #[serde(default)]
    pub subtitle_lang: String,
    /// Explicit multi-P selection such as "1-5,7"; mutually exclusive with all_pages.
    #[serde(default)]
    pub pages: String,
}

/// A single-frame preview rendered with the same FFmpeg/libass (and
/// DanmakuFactory for XML) path as the final burn-in task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PreviewSpec {
    pub video: String,
    pub subtitle: String,
    pub time_seconds: f64,
    pub subtitle_offset_seconds: f64,
    pub danmaku: DanmakuOptions,
    pub fonts_dir: String,
}

impl Default for PreviewSpec {
    fn default() -> Self {
        Self {
            video: String::new(),
            subtitle: String::new(),
            time_seconds: 5.0,
            subtitle_offset_seconds: 0.0,
            danmaku: DanmakuOptions::default(),
            fonts_dir: String::new(),
        }
    }
}

impl PreviewSpec {
    pub fn validate(&self) -> Result<(), String> {
        if self.video.trim().is_empty() {
            return Err("请选择要预览的视频".into());
        }
        if self.subtitle.trim().is_empty() {
            return Err("请选择 XML / ASS / SRT 弹幕或字幕文件".into());
        }
        if !self.time_seconds.is_finite() || !(0.0..=604_800.0).contains(&self.time_seconds) {
            return Err("预览时间需在 0–604800 秒（7 天）之间".into());
        }
        if !self.subtitle_offset_seconds.is_finite() || self.subtitle_offset_seconds.abs() > 3600.0 {
            return Err("字幕偏移需在 ±3600 秒之间".into());
        }
        let ext = Path::new(self.subtitle.trim())
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        match ext.as_str() {
            "xml" => self.danmaku.validate()?,
            "ass" | "ssa" | "srt" => {}
            _ => return Err("弹幕预览只支持 B 站 XML、ASS/SSA 与 SRT".into()),
        }
        Ok(())
    }
}

fn default_quality() -> String { "best".into() }

// ---------------------------------------------------------------------------
// Bilibili series/season subscriptions (new uploads are queued automatically)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Subscription {
    pub id: String,
    /// Human name from the Bilibili series/season metadata.
    pub name: String,
    /// Original user-entered URL.
    pub url: String,
    /// "season" (合集) or "series" (系列).
    pub kind: String,
    pub mid: u64,
    pub sub_id: u64,
    pub quality: String,
    /// Explicit biliup account used for automatic downloads.
    pub account: String,
    /// Stable application account id. Empty for legacy records and for
    /// anonymous subscriptions.
    #[serde(default)]
    pub account_id: String,
    /// Base download directory. A sanitized subscription-name folder is created below it.
    pub download_dir: String,
    pub enabled: bool,
    /// The first successful scan records the existing videos as seen without downloading.
    pub baseline_done: bool,
    /// Queue existing archives on the first scan instead of only recording them.
    pub include_existing: bool,
    /// BVIDs already recorded. The first check fills this with the current listing.
    pub seen: Vec<String>,
    pub last_checked: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// How many download tasks the last check queued.
    pub last_found: usize,
    /// How many archives the platform returned in the last successful check.
    #[serde(default)]
    pub last_listed: usize,
    pub created_at: DateTime<Utc>,
}

impl Default for Subscription {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            url: String::new(),
            kind: "season".into(),
            mid: 0,
            sub_id: 0,
            quality: "best".into(),
            account: String::new(),
            account_id: String::new(),
            download_dir: String::new(),
            enabled: true,
            baseline_done: false,
            include_existing: false,
            seen: Vec::new(),
            last_checked: None,
            last_error: None,
            last_found: 0,
            last_listed: 0,
            created_at: now(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SubscriptionStore {
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
}

/// Result of one subscription scan, returned to the UI/toasts and tests.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubscriptionCheck {
    pub subscription_id: String,
    pub name: String,
    /// True when this scan only recorded the existing videos as a baseline.
    pub baseline: bool,
    pub listed: usize,
    pub new_ids: Vec<String>,
    pub queued_task_ids: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncConflict {
    #[default]
    Skip,
    Overwrite,
    Rename,
}

impl SyncConflict {
    pub const ALL: [(SyncConflict, &'static str); 3] = [
        (SyncConflict::Skip, "跳过已存在文件"),
        (SyncConflict::Overwrite, "覆盖目标文件"),
        (SyncConflict::Rename, "重命名新文件（添加序号）"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(v, _)| *v == self).map(|(_, l)| *l).unwrap_or("跳过")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncSpec {
    pub source: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retry_skip_sources: Vec<String>,
    #[serde(default)]
    pub directory_target: bool,
    pub destination: String,
    #[serde(default = "default_true")]
    pub recursive: bool,
    #[serde(default = "default_conflict")]
    pub conflict: SyncConflict,
}

fn default_true() -> bool { true }
fn default_conflict() -> SyncConflict { SyncConflict::Skip }

/// Upload a local file/directory tree to a WebDAV collection. Existing remote
/// files are skipped by default; this mode never deletes remote files.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WebDavSpec {
    pub source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_sources: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub retry_skip_sources: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    pub use_environment_password: bool,
    /// Base collection URL, e.g. https://dav.example.com/dav/backup
    pub base_url: String,
    pub username: String,
    /// Empty password falls back to the BLT_WEBDAV_PASSWORD environment variable.
    pub password: String,
    /// Relative collection under base_url. Empty uploads directly into base_url.
    pub remote_dir: String,
    pub recursive: bool,
    /// Skip existing remote files (default); if false they are overwritten.
    pub skip_existing: bool,
}

impl Default for WebDavSpec {
    fn default() -> Self {
        Self {
            source: String::new(),
            additional_sources: Vec::new(),
            retry_skip_sources: Vec::new(),
            credential_id: None,
            use_environment_password: true,
            base_url: String::new(),
            username: String::new(),
            password: String::new(),
            remote_dir: String::new(),
            recursive: true,
            skip_existing: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskSpec {
    Transcode(TranscodeSpec),
    Burn(BurnSpec),
    DanmakuConvert(DanmakuConvertSpec),
    AudioExtract(AudioExtractSpec),
    Merge(MergeSpec),
    Repair(RepairSpec),
    Clip(ClipSpec),
    HotProgress(HotProgressSpec),
    Download(DownloadSpec),
    Upload(UploadSpec),
    Sync(SyncSpec),
    Webdav(WebDavSpec),
}

impl TaskSpec {
    pub fn kind(&self) -> TaskKind {
        match self {
            TaskSpec::Transcode(_) => TaskKind::Transcode,
            TaskSpec::Burn(_) => TaskKind::Burn,
            TaskSpec::DanmakuConvert(_) => TaskKind::DanmakuConvert,
            TaskSpec::AudioExtract(_) => TaskKind::AudioExtract,
            TaskSpec::Merge(_) => TaskKind::Merge,
            TaskSpec::Repair(_) => TaskKind::Repair,
            TaskSpec::Clip(_) => TaskKind::Clip,
            TaskSpec::HotProgress(_) => TaskKind::HotProgress,
            TaskSpec::Download(_) => TaskKind::Download,
            TaskSpec::Upload(_) => TaskKind::Upload,
            TaskSpec::Sync(_) => TaskKind::Sync,
            TaskSpec::Webdav(_) => TaskKind::Webdav,
        }
    }

    pub fn primary_input(&self) -> &str {
        match self {
            TaskSpec::Transcode(s) => &s.input,
            TaskSpec::Burn(s) => &s.input,
            TaskSpec::DanmakuConvert(s) => &s.input,
            TaskSpec::AudioExtract(s) => &s.input,
            TaskSpec::Merge(s) => s.inputs.first().map(String::as_str).unwrap_or(""),
            TaskSpec::Repair(s) => &s.input,
            TaskSpec::Clip(s) => &s.input,
            TaskSpec::HotProgress(s) => &s.input,
            TaskSpec::Download(s) => &s.url,
            TaskSpec::Upload(s) => s.files.first().map(String::as_str).unwrap_or(""),
            TaskSpec::Sync(s) => &s.source,
            TaskSpec::Webdav(s) => &s.source,
        }
    }

    pub fn title(&self) -> String {
        let base = |p: &str| {
            Path::new(p)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| p.to_string())
        };
        match self {
            TaskSpec::Transcode(s) => format!("转码 · {}", base(&s.input)),
            TaskSpec::Burn(s) => format!("弹幕压制 · {}", base(&s.input)),
            TaskSpec::DanmakuConvert(s) => format!("弹幕转换 · {}", base(&s.input)),
            TaskSpec::AudioExtract(s) => format!("音频提取 · {}", base(&s.input)),
            TaskSpec::Merge(s) => format!("合并 {} 个视频 · {}", s.inputs.len(), base(&s.output)),
            TaskSpec::Repair(s) => format!("修复 · {}", base(&s.input)),
            TaskSpec::Clip(s) => format!("切片 · {}", base(&s.input)),
            TaskSpec::HotProgress(s) => format!("高能进度 · {}", base(&s.input)),
            TaskSpec::Download(s) => format!("下载 · {}", base(&s.url)),
            TaskSpec::Upload(s) => {
                if s.append_only || !s.append_to.trim().is_empty() {
                    format!("追加分P · {} · {}", s.append_to.trim(), base(s.files.first().map(String::as_str).unwrap_or("")))
                } else if s.title.trim().is_empty() {
                    format!("上传 · {}", base(s.files.first().map(String::as_str).unwrap_or("")))
                } else {
                    format!("上传 · {}", truncate_chars(s.title.trim(), 36))
                }
            }
            TaskSpec::Sync(s) => format!("同步 · {}", base(&s.source)),
            TaskSpec::Webdav(s) => format!("WebDAV 上传 · {}", base(&s.source)),
        }
    }
}

#[cfg(test)]
mod account_reference_compat_tests {
    use super::*;

    #[test]
    fn legacy_persisted_account_keys_deserialize_without_ids() {
        let download: TaskSpec = serde_json::from_value(serde_json::json!({
            "kind": "download",
            "url": "https://www.bilibili.com/video/BV1test",
            "output_dir": "C:/recordings",
            "account": "main"
        }))
        .unwrap();
        match download {
            TaskSpec::Download(spec) => {
                assert_eq!(spec.account, "main");
                assert!(spec.account_id.is_empty());
            }
            _ => panic!("download expected"),
        }
        let upload: TaskSpec = serde_json::from_value(serde_json::json!({
            "kind": "upload",
            "files": ["C:/recordings/a.mp4"],
            "title": "旧任务",
            "account": "main"
        }))
        .unwrap();
        match upload {
            TaskSpec::Upload(spec) => {
                assert_eq!(spec.account, "main");
                assert!(spec.account_id.is_empty());
            }
            _ => panic!("upload expected"),
        }
        let action: RuleAction = serde_json::from_value(serde_json::json!({
            "kind": "upload",
            "account": "main"
        }))
        .unwrap();
        match action {
            RuleAction::Upload { account, account_id, .. } => {
                assert_eq!(account, "main");
                assert!(account_id.is_empty());
            }
            _ => panic!("upload rule expected"),
        }
        let subscription: Subscription = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "account": "main"
        }))
        .unwrap();
        assert_eq!(subscription.account, "main");
        assert!(subscription.account_id.is_empty());
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::*;

    #[test]
    fn diagnostic_copy_redacts_webdav_password_and_follow_up() {
        let spec = WebDavSpec {
            source: "C:/recordings".into(),
            base_url: "https://dav.example.com/base".into(),
            username: "recorder".into(),
            password: "super-secret-token".into(),
            remote_dir: "backup".into(),
            recursive: true,
            skip_existing: true,
            ..Default::default()
        };
        let mut task = TaskSnapshot::new(TaskSpec::Webdav(spec.clone()), false);
        task.follow_up = Some(Box::new(TaskSpec::Webdav(spec)));
        let safe = task.redacted_for_export();
        match &safe.spec {
            TaskSpec::Webdav(w) => {
                assert_eq!(w.password, "[REDACTED]");
                assert_eq!(w.username, "recorder");
            }
            other => panic!("unexpected spec: {other:?}"),
        }
        match safe.follow_up.as_deref() {
            Some(TaskSpec::Webdav(w)) => assert_eq!(w.password, "[REDACTED]"),
            other => panic!("unexpected follow-up: {other:?}"),
        }
        let text = serde_json::to_string(&safe).unwrap();
        assert!(!text.contains("super-secret-token"));
        // The queued task itself still has the real password for execution.
        match &task.spec {
            TaskSpec::Webdav(w) => assert_eq!(w.password, "super-secret-token"),
            _ => unreachable!(),
        }
    }

    #[test]
    fn settings_diagnostic_copy_redacts_webhook_and_notification_channels() {
        let mut settings = Settings::default();
        settings.notify_webhook_url = "https://hooks.example.com/secret-webhook-token".into();
        let mut channel = NotificationChannel::create(
            NotificationChannelKind::Telegram,
            "Telegram",
            "https://tg.example.com/private-base",
            "bot-secret-token",
            "private-chat-id",
        );
        channel.id = "ch1".into();
        settings.notification_channels = vec![channel];
        let safe = settings.redacted_for_export();
        let text = serde_json::to_string(&safe).unwrap();
        for secret in ["secret-webhook-token", "private-base", "bot-secret-token", "private-chat-id"] {
            assert!(!text.contains(secret), "diagnostic settings leaked {secret}");
        }
        assert_eq!(safe.notification_channels[0].kind, NotificationChannelKind::Telegram);
        assert_eq!(safe.notification_channels[0].name, "Telegram");
        assert!(safe.notification_channels[0].enabled);
        // Real settings keep their values for execution/backup.
        assert!(settings.notify_webhook_url.contains("secret-webhook-token"));
        assert_eq!(settings.notification_channels[0].token, "bot-secret-token");
    }

    #[test]
    fn upload_schedule_validation_accepts_immediate_and_rejects_invalid_or_too_soon() {
        let mut spec = UploadSpec {
            part_titles: Vec::new(),
            append_expected_parts: None,
            files: vec!["recording.mp4".into()],
            title: "定时投稿测试".into(),
            desc: String::new(), tags: "录播".into(), tid: 171, copyright: 1,
            source: String::new(), cover: String::new(), account_id: String::new(), account: String::new(),
            submit: "app".into(), dynamic: String::new(), no_reprint: false,
            only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, dtime: 0, append_to: String::new(), append_only: false, line: String::new(), limit: 3,
            no_watermark: false,
            post: Default::default(),
        };
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).is_ok());
        spec.dtime = Utc::now().timestamp() + 5 * 3600;
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).is_ok());
        spec.dtime = Utc::now().timestamp() + 60 * 60;
        let err = validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err();
        assert!(err.contains("4 小时"), "{err}");
        spec.dtime = -1;
        let err = validate_spec(&TaskSpec::Upload(spec)).unwrap_err();
        assert!(err.contains("格式无效"), "{err}");
    }

    #[test]
    fn append_submission_validates_only_target_files_and_submit_endpoint() {
        let mut spec = UploadSpec {
            part_titles: Vec::new(),
            append_expected_parts: None,
            files: vec!["C:/rec/part3.mp4".into()],
            title: String::new(), desc: String::new(), tags: String::new(), tid: 0,
            copyright: 99, source: String::new(), cover: "missing-cover.jpg".into(),
            account_id: String::new(), account: String::new(), submit: "app".into(), dynamic: "ignored".into(),
            no_reprint: true, only_self: true, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, dtime: -1, append_to: "BV1GJ411x7h7".into(), append_only: true, line: String::new(), limit: 3,
            no_watermark: false,
            post: Default::default(),
        };
        // Metadata that would be invalid for a new post is deliberately ignored in append mode.
        validate_spec(&TaskSpec::Upload(spec.clone())).unwrap();
        spec.append_to = "av170001".into();
        validate_spec(&TaskSpec::Upload(spec.clone())).unwrap();
        for bad in ["", "BV", "BV1GJ411x7h7 --yes", "https://www.bilibili.com/video/BV1GJ411x7h7", "av", "av12x", "--submit"] {
            spec.append_to = bad.into();
            assert!(validate_spec(&TaskSpec::Upload(spec.clone())).is_err(), "bad target accepted: {bad:?}");
        }
        spec.append_to = "BV1GJ411x7h7".into();
        spec.files.clear();
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err().contains("至少选择"));
        spec.files = vec!["C:/rec/part3.mp4".into(), " ".into()];
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err().contains("空路径"));
        spec.files = vec!["C:/rec/part3.mp4".into()];
        spec.submit = "b-cut-android".into();
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).is_err());
        spec.submit = "app".into();
        // Explicit append mode with an empty target must NEVER fall back to a
        // normal new upload, even if previously hidden new-post fields are valid.
        spec.append_only = true;
        spec.append_to = String::new();
        spec.title = "看起来合法的旧标题".into();
        spec.copyright = 1;
        spec.tid = 171;
        spec.dtime = 0;
        let err = validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err();
        assert!(err.contains("不能为空"), "empty append target must fail with a clear error, got: {err}");
        assert_eq!(TaskSpec::Upload(spec.clone()).title(), "追加分P ·  · part3.mp4");
        // A non-empty append_to without the explicit flag is still treated as append.
        spec.append_only = false;
        spec.append_to = "BV1GJ411x7h7".into();
        validate_spec(&TaskSpec::Upload(spec.clone())).unwrap();
        spec.append_only = true;
        let task = TaskSpec::Upload(spec);
        assert_eq!(task.title(), "追加分P · BV1GJ411x7h7 · part3.mp4");
    }

    #[test]
    fn upload_metadata_validation_caps_tags_and_checks_tid_range() {
        let mut spec = UploadSpec {
            part_titles: Vec::new(),
            append_expected_parts: None,
            files: vec!["recording.mp4".into()],
            title: "投稿校验".into(), desc: String::new(), tags: (1..=12).map(|i| format!("标签{i}")).collect::<Vec<_>>().join(","),
            tid: 171, copyright: 1, source: String::new(), cover: String::new(), account_id: String::new(), account: String::new(),
            submit: "app".into(), dynamic: String::new(), no_reprint: false, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false,
            dtime: 0, append_to: String::new(), append_only: false, line: String::new(), limit: 3,
            no_watermark: false,
            post: Default::default(),
};
        validate_spec(&TaskSpec::Upload(spec.clone())).unwrap();
        spec.tags = (1..=12).map(|i| format!("标签{i}")).collect::<Vec<_>>().join("，");
        validate_spec(&TaskSpec::Upload(spec.clone())).unwrap();
        spec.tags = (1..=13).map(|i| format!("标签{i}")).collect::<Vec<_>>().join(",");
        let err = validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err();
        assert!(err.contains("最多 12 个") && err.contains("13"), "{err}");
        spec.tags = "录播,, ,测试".into();
        spec.tid = 0;
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err().contains("tid"));
        spec.tid = 100_000;
        assert!(validate_spec(&TaskSpec::Upload(spec.clone())).unwrap_err().contains("tid"));
        spec.tid = 99999;
        validate_spec(&TaskSpec::Upload(spec)).unwrap();
    }

    #[test]
    fn upload_template_default_and_missing_serde_fields_use_limit_three() {
        let defaults = UploadTemplate::default();
        assert_eq!(defaults.limit, 3);
        assert!(defaults.line.is_empty());
        let mut legacy = serde_json::to_value(&defaults).unwrap();
        let obj = legacy.as_object_mut().unwrap();
        obj.remove("line");
        obj.remove("limit");
        let restored: UploadTemplate = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.limit, 3, "pre-0.49 templates missing limit default to 3");
        assert!(restored.line.is_empty());
    }
}

fn validate_append_target(value: &str) -> Result<(), String> {
    let target = value.trim();
    let lower = target.to_ascii_lowercase();
    let valid = if let Some(rest) = lower.strip_prefix("bv") {
        (8..=16).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_alphanumeric())
    } else if let Some(rest) = lower.strip_prefix("av") {
        (1..=15).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_digit())
    } else {
        false
    };
    if valid {
        Ok(())
    } else {
        Err("目标稿件需填写 BV 号（如 BV1GJ411x7h7）或 av 号（如 av170001）".into())
    }
}

pub(crate) fn validate_upload_interaction(
    submit: &str,
    up_selection_reply: bool,
    up_close_reply: bool,
    up_close_danmu: bool,
) -> Result<(), String> {
    if up_selection_reply && up_close_reply {
        return Err("精选评论与关闭评论不能同时开启".into());
    }
    if submit != "app" && (up_selection_reply || up_close_reply || up_close_danmu) {
        return Err("精选评论、关闭评论和关闭弹幕仅支持 app 提交接口".into());
    }
    Ok(())
}

/// Validate a task before it enters the persistent queue. Filesystem existence is
/// checked by the worker (and by preflight where appropriate) so queued jobs can
/// point at recordings that arrive later through automation.
pub fn validate_spec(spec: &TaskSpec) -> Result<(), String> {
    let non_empty = |name: &str, value: &str| -> Result<(), String> {
        if value.trim().is_empty() {
            Err(format!("{name}不能为空"))
        } else {
            Ok(())
        }
    };
    match spec {
        TaskSpec::Transcode(s) => {
            non_empty("输入文件", &s.input)?;
            non_empty("输出文件", &s.output)?;
            s.encode.validate()?;
            validate_trim(s.trim_start, s.trim_duration)?;
        }
        TaskSpec::Burn(s) => {
            non_empty("视频文件", &s.input)?;
            non_empty("弹幕/字幕文件", &s.subtitle)?;
            non_empty("输出文件", &s.output)?;
            s.encode.validate()?;
            if s.encode.encoder.is_copy() {
                return Err("弹幕压制必须重新编码视频，不能使用“仅封装”".into());
            }
            if !s.subtitle_offset_seconds.is_finite() || s.subtitle_offset_seconds.abs() > 3600.0 {
                return Err("字幕偏移需在 ±3600 秒之间".into());
            }
            validate_trim(s.trim_start, s.trim_duration)?;
            let ext = extension_lower(&s.subtitle);
            if !matches!(ext.as_str(), "xml" | "ass" | "ssa" | "srt") {
                return Err("弹幕/字幕文件只支持 .xml、.ass、.ssa、.srt".into());
            }
            if ext == "xml" {
                s.danmaku.validate()?;
            }
            if let Some(overlay) = &s.hot_progress_overlay {
                overlay.validate()?;
            }
        }
        TaskSpec::DanmakuConvert(s) => {
            non_empty("XML 文件", &s.input)?;
            non_empty("输出 ASS", &s.output)?;
            s.options.validate()?;
            if extension_lower(&s.output) != "ass" {
                return Err("弹幕转换的输出文件需使用 .ass 扩展名".into());
            }
        }
        TaskSpec::AudioExtract(s) => {
            non_empty("输入文件", &s.input)?;
            non_empty("输出文件", &s.output)?;
            let expected = s.format.extension();
            if extension_lower(&s.output) != expected {
                return Err(format!("{} 输出需使用 .{expected} 扩展名", s.format.label()));
            }
            if let Some((lo, hi)) = s.format.bitrate_bounds() {
                let rate = s.bitrate_kbps.unwrap_or_else(|| s.format.default_bitrate());
                if !(lo..=hi).contains(&rate) {
                    return Err(format!("码率需在 {lo}–{hi} kbps 之间"));
                }
            } else if s.bitrate_kbps.is_some() {
                return Err("FLAC 是无损格式，不设置码率".into());
            }
        }
        TaskSpec::Merge(s) => {
            if s.inputs.len() < 2 {
                return Err("至少选择两个输入视频".into());
            }
            if s.inputs.iter().any(|p| p.trim().is_empty()) {
                return Err("合并列表中存在空路径".into());
            }
            non_empty("输出文件", &s.output)?;
            if let Some(enc) = &s.encode {
                enc.validate()?;
            }
        }
        TaskSpec::Repair(s) => {
            non_empty("输入 FLV", &s.input)?;
            non_empty("输出文件", &s.output)?;
            if extension_lower(&s.input) != "flv" {
                return Err(REPAIR_INPUT_NOT_FLV.into());
            }
            if extension_lower(&s.output) != "flv" {
                return Err(REPAIR_OUTPUT_NOT_FLV.into());
            }
        }
        TaskSpec::Clip(s) => {
            non_empty("输入文件", &s.input)?;
            non_empty("输出文件", &s.output)?;
            if !s.start_seconds.is_finite() || s.start_seconds < 0.0 {
                return Err("起点必须是 ≥0 的秒数".into());
            }
            if let Some(d) = s.duration_seconds {
                if !d.is_finite() || d <= 0.0 {
                    return Err("切片时长必须大于 0 秒".into());
                }
            }
            if let Some(enc) = &s.encode {
                enc.validate()?;
            }
        }
        TaskSpec::HotProgress(s) => {
            non_empty("弹幕/字幕文件", &s.input)?;
            non_empty("PNG 输出", &s.output)?;
            if extension_lower(&s.output) != "png" {
                return Err("高能进度输出需使用 .png".into());
            }
            if !(100..=8000).contains(&s.width) || !(20..=1000).contains(&s.height) {
                return Err("进度图宽度需在 100–8000、高度 20–1000 之间".into());
            }
            if !s.interval_seconds.is_finite() || s.interval_seconds <= 0.0 {
                return Err("采样间隔必须大于 0 秒".into());
            }
            if !s.duration_seconds.is_finite() || s.duration_seconds <= 0.0 {
                return Err("视频时长必须大于 0 秒".into());
            }
            parse_hex_color(&s.color)?;
            parse_hex_color(&s.fill_color)?;
        }
        TaskSpec::Upload(s) => {
            if !s.part_titles.is_empty() {
                if s.append_only || !s.append_to.trim().is_empty() {
                    return Err("当前追加通道只能使用文件名作为分 P 标题".into());
                }
                if s.part_titles.len() != s.files.len()
                    || s.part_titles.iter().any(|title| title.trim().is_empty())
                {
                    return Err("每个投稿视频都需要一个有效分 P 标题".into());
                }
            }
            if s.append_only || !s.append_to.trim().is_empty() {
                // Append mode never edits existing metadata, so only the target
                // id, file list and submit endpoint are meaningful.
                if s.files.is_empty() {
                    return Err("至少选择一个视频文件".into());
                }
                if s.files.iter().any(|p| p.trim().is_empty()) {
                    return Err("追加列表中存在空路径".into());
                }
                if s.append_to.trim().is_empty() {
                    return Err("目标稿件 BV / av 号不能为空".into());
                }
                validate_append_target(&s.append_to)?;
                if !matches!(s.submit.as_str(), "app" | "web") {
                    return Err("提交接口只支持 app 或 web".into());
                }
                return Ok(());
            }
            if s.files.is_empty() {
                return Err("至少选择一个视频文件".into());
            }
            if s.files.iter().any(|p| p.trim().is_empty()) {
                return Err("上传列表中存在空路径".into());
            }
            let title = s.title.trim();
            if title.is_empty() {
                return Err("投稿标题不能为空".into());
            }
            if title.chars().count() > 80 {
                return Err("投稿标题不能超过 80 个字符".into());
            }
            if !(1..=99999).contains(&s.tid) {
                return Err("投稿分区 tid 需在 1–99999 之间".into());
            }
            let tag_count = s
                .tags
                .split([',', '，'])
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
                .count();
            if tag_count > 12 {
                return Err(format!("视频标签最多 12 个（当前 {tag_count} 个）"));
            }
            if s.copyright != 1 && s.copyright != 2 {
                return Err("投稿类型只能是自制或转载".into());
            }
            if s.copyright == 2 && s.source.trim().is_empty() {
                return Err("转载投稿需填写来源".into());
            }
            if !matches!(s.submit.as_str(), "app" | "web") {
                return Err("提交接口只支持 app 或 web".into());
            }
            validate_upload_interaction(&s.submit, s.up_selection_reply, s.up_close_reply, s.up_close_danmu)?;
            if s.dynamic.chars().count() > 2000 {
                return Err("空间动态不能超过 2000 个字符".into());
            }
            if s.dtime < 0 {
                return Err("定时发布时间格式无效，请填写 YYYY-MM-DD HH:MM（本地时间，24 小时制）".into());
            }
            if s.dtime > 0 && s.dtime < now().timestamp() + 4 * 3600 {
                return Err("定时发布时间需至少比当前时间晚 4 小时".into());
            }
            let section = s.post.season_section.trim();
            if !section.is_empty()
                && (section.len() > 24 || !section.chars().all(|c| c.is_ascii_digit()))
            {
                return Err("合集小节 ID 只能是数字（可留空表示不加入合集）".into());
            }
            if s.post.comment.chars().count() > 1000 {
                return Err("投稿后评论不能超过 1000 个字符".into());
            }
            if s.post.pin_comment && s.post.comment.trim().is_empty() {
                return Err("勾选置顶评论时必须填写评论内容".into());
            }
        }
        TaskSpec::Download(s) => {
            non_empty("下载链接", &s.url)?;
            non_empty("下载目录", &s.output_dir)?;
            crate::download_batch::parse_download_url(&s.url)?;
            if s.quality.trim().is_empty() {
                return Err("请选择清晰度".into());
            }
            let q = s.quality.trim();
            if q.starts_with('-') || !q.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+')) {
                return Err("清晰度格式无效，应为 best、1080p 等名称或 biliup 格式 ID".into());
            }
            let modes = [s.audio_only, s.cover_only, s.subtitle_only].iter().filter(|x| **x).count();
            if modes > 1 {
                return Err("音频、封面、字幕三种仅下载模式只能选择一种".into());
            }
            if s.all_pages && !s.pages.trim().is_empty() {
                return Err("“全部选集”与指定分 P 范围不能同时启用".into());
            }
            if !s.pages.trim().is_empty() {
                let valid = s.pages.split(',').all(|part| {
                    let part = part.trim();
                    if let Some((a, b)) = part.split_once('-') {
                        matches!((a.trim().parse::<u32>(), b.trim().parse::<u32>()), (Ok(a), Ok(b)) if a >= 1 && a <= b)
                    } else {
                        part.parse::<u32>().is_ok_and(|n| n >= 1)
                    }
                });
                if !valid {
                    return Err("分 P 范围格式应类似 1-5,7（序号从 1 开始）".into());
                }
            }
            if s.subtitle_only {
                let lang = s.subtitle_lang.trim();
                if !lang.is_empty() && !lang.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
                    return Err("字幕语言代码只能包含字母、数字、连字符".into());
                }
            }
        }
        TaskSpec::Sync(s) => {
            non_empty("同步源", &s.source)?;
            non_empty("同步目标", &s.destination)?;
            for source in &s.additional_sources {
                non_empty("同步源", source)?;
            }
        }
        TaskSpec::Webdav(s) => {
            non_empty("WebDAV 同步源", &s.source)?;
            for source in &s.additional_sources {
                non_empty("WebDAV 同步源", source)?;
            }
            if let Some(id) = &s.credential_id {
                if uuid::Uuid::parse_str(id).is_err() || !s.password.is_empty() {
                    return Err("WebDAV 凭据引用无效".into());
                }
            }
            non_empty("WebDAV 地址", &s.base_url)?;
            let base = s.base_url.trim();
            let lower = base.to_ascii_lowercase();
            if !(lower.starts_with("https://") || lower.starts_with("http://")) {
                return Err("WebDAV 地址需以 https:// 或 http:// 开头".into());
            }
            if base.chars().any(|c| c.is_whitespace() || c.is_control()) || base.contains('?') || base.contains('#') {
                return Err("WebDAV 地址不能包含空格、查询参数或片段；请填写集合目录的 URL".into());
            }
            let parsed = url::Url::parse(base).map_err(|_| "WebDAV 地址格式无效".to_string())?;
            if s.credential_id.is_some() && parsed.scheme() != "https" {
                return Err("保存的 WebDAV 凭据只能用于 HTTPS".into());
            }
            if parsed.host_str().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
                return Err("请在独立字段填写 WebDAV 用户名和密码".into());
            }
            for (label, value) in [("用户名", &s.username), ("密码", &s.password)] {
                if value.chars().any(|c| c == '\r' || c == '\n') {
                    return Err(format!("WebDAV {label}不能包含换行"));
                }
            }
            let remote = s.remote_dir.trim().trim_matches('/');
            if remote.contains('\\') {
                return Err("WebDAV 远端子目录请用 / 分隔".into());
            }
            if !remote.is_empty() {
                for segment in remote.split('/') {
                    if segment.is_empty() || segment == "." || segment == ".." {
                        return Err("WebDAV 远端子目录不能包含空段、. 或 ..".into());
                    }
                    if segment.chars().any(|c| c.is_control() || c == '?' || c == '#') {
                        return Err("WebDAV 远端子目录包含非法字符".into());
                    }
                }
            }
        }
    }
    Ok(())
}

fn validate_trim(start: f64, duration: Option<f64>) -> Result<(), String> {
    if !start.is_finite() || start < 0.0 {
        return Err("裁剪起点必须是 ≥0 的秒数".into());
    }
    if let Some(d) = duration {
        if !d.is_finite() || d <= 0.0 {
            return Err("裁剪时长必须大于 0 秒".into());
        }
    }
    Ok(())
}

pub fn extension_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default()
}

pub fn parse_hex_color(text: &str) -> Result<[u8; 3], String> {
    let value = text.trim().trim_start_matches('#');
    if value.len() != 6 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(format!("颜色“{text}”需为 #RRGGBB 格式"));
    }
    Ok([
        u8::from_str_radix(&value[0..2], 16).unwrap(),
        u8::from_str_radix(&value[2..4], 16).unwrap(),
        u8::from_str_radix(&value[4..6], 16).unwrap(),
    ])
}

pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if value >= 100.0 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn human_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "—".into();
    }
    let total = seconds.round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

// ---------------------------------------------------------------------------
// Tasks and presets
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

impl TaskStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, TaskStatus::Succeeded | TaskStatus::Failed | TaskStatus::Cancelled)
    }
    pub fn label(self) -> &'static str {
        match self {
            TaskStatus::Queued => "排队中",
            TaskStatus::Running => "处理中",
            TaskStatus::Succeeded => "已完成",
            TaskStatus::Failed => "失败",
            TaskStatus::Cancelled => "已取消",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSnapshot {
    /// Stable reference for a task admitted from a published flow revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flow_run_id: Option<String>,
    pub id: String,
    pub spec: TaskSpec,
    pub title: String,
    pub status: TaskStatus,
    pub progress: f64,
    pub stage: String,
    pub logs: Vec<String>,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub outputs: Vec<String>,
    /// True when a rule created this task.
    #[serde(default)]
    pub automated: bool,
    /// Optional human source label for automated tasks (e.g. "订阅 · 名称").
    #[serde(default)]
    pub origin: Option<String>,
    /// Optional task created automatically after this one succeeds. The built-in
    /// Create workflow uses it for "burn, then upload" without relying on the UI
    /// staying open.
    #[serde(default)]
    pub follow_up: Option<Box<TaskSpec>>,
    /// This task was stopped by a feature switch in an older release.
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_confirmation: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_windows: Vec<DailyWindow>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub synced_single_source: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync_completed_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sync_completed_targets: Vec<String>,
}

fn is_false(value: &bool) -> bool {
    !value
}

impl TaskSnapshot {
    pub fn new(spec: TaskSpec, automated: bool) -> Self {
        Self {
            flow_run_id: None,
            id: uuid::Uuid::new_v4().to_string(),
            title: spec.title(),
            spec,
            status: TaskStatus::Queued,
            progress: 0.0,
            stage: "等待执行".into(),
            logs: Vec::new(),
            error: None,
            created_at: now(),
            started_at: None,
            finished_at: None,
            outputs: Vec::new(),
            automated,
            origin: None,
            follow_up: None,
            needs_confirmation: false,
            allowed_windows: Vec::new(),
            synced_single_source: false,
            sync_completed_sources: Vec::new(),
            sync_completed_targets: Vec::new(),
        }
    }

    /// A copy safe to put in a diagnostics export / issue report. Secrets in
    /// specs (currently a WebDAV password) are replaced without touching the
    /// real queued task. Follow-up specs are redacted recursively too.
    pub fn redacted_for_export(&self) -> Self {
        let mut copy = self.clone();
        redact_spec_for_export(&mut copy.spec);
        if let Some(next) = copy.follow_up.as_deref_mut() {
            redact_spec_for_export(next);
        }
        copy
    }
}

fn redact_spec_for_export(spec: &mut TaskSpec) {
    if let TaskSpec::Webdav(webdav) = spec {
        if !webdav.password.is_empty() {
            webdav.password = "[REDACTED]".into();
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TasksFile {
    pub tasks: Vec<TaskSnapshot>,
    #[serde(default)]
    pub execution_gates_migrated: bool,
    /// Downloads persisted before their subscription's seen list was saved.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pending_subscription_downloads: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodePreset {
    pub id: String,
    pub name: String,
    pub encode: EncodeOptions,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DanmakuPreset {
    pub id: String,
    pub name: String,
    pub options: DanmakuOptions,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PresetStore {
    #[serde(default)]
    pub encodes: Vec<EncodePreset>,
    #[serde(default)]
    pub danmakus: Vec<DanmakuPreset>,
    /// Reusable upload metadata templates (no files, no credentials).
    #[serde(default)]
    pub uploads: Vec<UploadTemplate>,
    #[serde(default)]
    pub synchronizers: Vec<SynchronizerPreset>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SynchronizerPreset {
    pub id: String,
    pub name: String,
    pub target: SynchronizerTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SynchronizerTarget {
    Local { directory: String, recursive: bool, conflict: SyncConflict },
    WebDav {
        base_url: String,
        username: String,
        remote_dir: String,
        recursive: bool,
        skip_existing: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential_id: Option<String>,
    },
}

impl SynchronizerPreset {
    pub fn task(&self, mut sources: Vec<String>) -> Result<TaskSpec, String> {
        if sources.is_empty() {
            return Err("请选择要同步的文件或目录".into());
        }
        let source = sources.remove(0);
        Ok(match &self.target {
            SynchronizerTarget::Local { directory, recursive, conflict } => TaskSpec::Sync(SyncSpec {
                source, additional_sources: sources, retry_skip_sources: Vec::new(), directory_target: true,
                destination: directory.clone(), recursive: *recursive, conflict: *conflict,
            }),
            SynchronizerTarget::WebDav { base_url, username, remote_dir, recursive, skip_existing, credential_id } => TaskSpec::Webdav(WebDavSpec {
                source, additional_sources: sources, base_url: base_url.clone(), username: username.clone(),
                remote_dir: remote_dir.clone(), recursive: *recursive, skip_existing: *skip_existing,
                credential_id: credential_id.clone(), use_environment_password: false, ..WebDavSpec::default()
            }),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UploadTemplate {
    pub id: String,
    pub name: String,
    pub title: String,
    pub part_title: String,
    pub desc: String,
    pub tags: String,
    pub tid: u32,
    pub copyright: u8,
    pub source: String,
    pub submit: String,
    pub dynamic: String,
    pub no_reprint: bool,
    pub only_self: bool,
    pub dolby: bool,
    pub hires: bool,
    pub up_selection_reply: bool,
    pub up_close_reply: bool,
    pub up_close_danmu: bool,
    #[serde(default)]
    pub line: String,
    #[serde(default = "default_upload_limit")]
    pub limit: u32,
    #[serde(default)]
    pub no_watermark: bool,
    /// Cover design preset: 0 = 16:9 (default), 1 = 4:3.
    #[serde(default)]
    pub cover_ratio: u8,
    /// Cover design preset: 0 = crop to fill (default), 1 = fit with padding.
    #[serde(default)]
    pub cover_fit: u8,
    pub created_at: DateTime<Utc>,
}

impl Default for UploadTemplate {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            title: String::new(),
            part_title: String::new(),
            desc: String::new(),
            tags: String::new(),
            tid: 0,
            copyright: 0,
            source: String::new(),
            submit: String::new(),
            dynamic: String::new(),
            no_reprint: false,
            only_self: false,
            dolby: false,
            hires: false,
            up_selection_reply: false,
            up_close_reply: false,
            up_close_danmu: false,
            line: String::new(),
            limit: default_upload_limit(),
            no_watermark: false,
            cover_ratio: 0,
            cover_fit: 0,
            created_at: DateTime::<Utc>::default(),
        }
    }
}

impl UploadTemplate {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("请填写模板名称".into());
        }
        if self.title.chars().count() > 80 {
            return Err("模板标题不能超过 80 个字符".into());
        }
        if self.tid == 0 {
            return Err("模板分区不能为 0".into());
        }
        if self.copyright != 1 && self.copyright != 2 {
            return Err("模板投稿类型只能是自制或转载".into());
        }
        if self.copyright == 2 && self.source.trim().is_empty() {
            return Err("转载模板需填写来源".into());
        }
        if !matches!(self.submit.as_str(), "app" | "web") {
            return Err("模板提交接口只支持 app 或 web".into());
        }
        validate_upload_interaction(&self.submit, self.up_selection_reply, self.up_close_reply, self.up_close_danmu)?;
        if self.dynamic.chars().count() > 2000 {
            return Err("模板空间动态不能超过 2000 个字符".into());
        }
        if !self.line.trim().is_empty() && !UPLOAD_LINES.contains(&self.line.trim()) {
            return Err("模板上传线路不在 biliup 支持列表内".into());
        }
        if !(1..=16).contains(&self.limit) {
            return Err("模板单文件并发上传数需在 1–16 之间".into());
        }
        if self.cover_ratio > 1 {
            return Err("模板封面比例只能是 16:9 或 4:3".into());
        }
        if self.cover_fit > 1 {
            return Err("模板封面适配方式只能是居中裁切或按比例留边".into());
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Live recording and automation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RecorderRoom {
    pub id: String,
    pub room_id: u32,
    pub short_id: u32,
    pub uid: u64,
    pub group_id: Option<String>,
    pub name: String,
    pub title: String,
    /// Latest known room cover URL (empty when unknown). Mirrors the
    /// canonical `Room.cover` / `LiveRoomInfo.cover` so the desktop card can
    /// render it without waiting for room info to arrive.
    pub cover: String,
    pub parent_area_name: Option<String>,
    pub area_name: Option<String>,
    pub is_streaming: bool,
    pub is_recording: bool,
    /// Authoritative per-room auto-record switch from the recording store.
    /// Every room is polled; `true` auto-starts recording while live.
    pub auto_record: bool,
    /// Latest automatic-retry state after a failed attempt while the room was
    /// still live. Absent when there is no failure to report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RecorderRoomRetry>,
}

/// Failure/retry summary for a room card: how many consecutive automatic
/// attempts failed, why, and when the next attempt is scheduled.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct RecorderRoomRetry {
    pub attempts: u32,
    /// Scheduled time of the next automatic attempt. `None` while the retry
    /// attempt is already running or no retry has been scheduled.
    pub next_retry_at: Option<DateTime<Utc>>,
    /// Stable failure kind code; see `recording::FailureKind`.
    pub failure_kind: String,
    pub message: String,
    pub failed_at: Option<DateTime<Utc>>,
}

impl RecorderRoom {
    pub fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            format!("直播间 {}", self.room_id)
        } else {
            self.name.clone()
        }
    }
}

/// Room persisted by the in-process FFmpeg recorder (not a BililiveRecorder
/// workspace room). The FFmpeg engine auto-checks these rooms and records
/// when they go live.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct FfmpegManagedRoom {
    pub room_id: u32,
    /// Auto-record switch mirrored from the authoritative recording store.
    pub auto_record: bool,
    pub name: String,
    pub title: String,
    /// Mirror of the recording-store `Room.skip_live` current-live skip marker.
    #[serde(default)]
    pub skip_live: Option<crate::recording::SkippedLive>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RecorderCached {
    pub running: bool,
    #[serde(default)]
    pub engine: RecorderEngine,
    pub pid: Option<u32>,
    pub binary_path: String,
    pub version: String,
    pub error: Option<String>,
    pub rooms: Vec<RecorderRoom>,
    pub last_sync: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct LiveRoomInfo {
    pub room_id: u32,
    pub short_id: u32,
    pub uid: u64,
    pub uname: String,
    pub avatar: String,
    pub title: String,
    pub area: String,
    /// 0 offline, 1 live, 2 replay/round-play.
    pub live_status: u8,
    pub online: u64,
    pub cover: String,
    /// Bilibili `live_time` parsed as the broadcast start (Beijing time, UTC
    /// stored). `None` when the API returned a zero/unparsable value.
    #[serde(default)]
    pub live_started_at: Option<DateTime<Utc>>,
}

impl LiveRoomInfo {
    pub fn live_label(&self) -> &'static str {
        match self.live_status {
            1 => "直播中",
            2 => "轮播中",
            _ => "未开播",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookEvent {
    pub id: String,
    /// Normalised type, e.g. `FileClosed`, `StreamStarted`.
    pub event_type: String,
    /// Raw type from the engine, e.g. `recording.output.closed`.
    pub raw_type: String,
    #[serde(default)]
    pub occurred_at: Option<DateTime<Utc>>,
    pub received_at: DateTime<Utc>,
    #[serde(default)]
    pub room_id: Option<u32>,
    #[serde(default)]
    pub room_name: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub relative_path: Option<String>,
    /// Trusted recording root for in-process FFmpeg events when a room has its
    /// own output directory. External webhook normalizers leave this empty.
    #[serde(default)]
    pub records_root: Option<String>,
    /// Absolute file path reported by custom/blrec WebHooks. Trusted only
    /// inside the recorder workspace unless `webhook_allow_external_files` is
    /// explicitly enabled in Settings.
    #[serde(default)]
    pub absolute_path: Option<String>,
    #[serde(default)]
    pub file_size: Option<u64>,
    #[serde(default)]
    pub duration_seconds: Option<f64>,
    pub raw: serde_json::Value,
}

impl WebhookEvent {
    pub fn label(&self) -> &'static str {
        match self.event_type.as_str() {
            "StreamStarted" => "直播开始",
            "StreamEnded" => "直播结束",
            "SessionStarted" => "录制会话开始",
            "SessionEnded" => "录制会话结束",
            "FileOpening" => "文件开始写入",
            "FileClosed" => "录制文件完成",
            "recording.failed" => "录制失败",
            "recording.start_failed" => "启动录制失败",
            "recording.stalled" => "录制停滞",
            _ => "其他事件",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleAction {
    Transcode {
        #[serde(default)]
        encode: EncodeOptions,
    },
    Burn {
        #[serde(default)]
        danmaku: DanmakuOptions,
        #[serde(default)]
        encode: EncodeOptions,
    },
    Sync {
        destination: String,
        #[serde(default = "default_true")]
        recursive: bool,
        #[serde(default = "default_conflict")]
        conflict: SyncConflict,
    },
    SyncPreset {
        preset: SynchronizerPreset,
        #[serde(default)]
        recording_directory: bool,
    },
    Workflow {
        workflow: crate::workflow::Workflow,
    },
    Upload {
        #[serde(default = "default_upload_title")]
        title_template: String,
        #[serde(default = "default_tid")]
        tid: u32,
        #[serde(default = "default_upload_tags")]
        tags: String,
        #[serde(default = "default_one")]
        copyright: u8,
        #[serde(default)]
        source: String,
        #[serde(default)]
        account: String,
        #[serde(default)]
        account_id: String,
    },
    Notify {
        #[serde(default = "default_notify_title")]
        title_template: String,
        #[serde(default = "default_notify_body")]
        body_template: String,
    },
}

fn default_upload_title() -> String { "{title}".into() }
fn default_upload_tags() -> String { "录播,BiliLive".into() }
fn default_notify_title() -> String { "录播文件已完成".into() }
fn default_notify_body() -> String { "{room_name} · {title} · {file_name}".into() }

impl RuleAction {
    pub fn label(&self) -> &'static str {
        match self {
            RuleAction::Transcode { .. } => "转码为 MP4",
            RuleAction::Burn { .. } => "压制弹幕 / 字幕",
            RuleAction::Sync { .. } => "同步录制目录",
            RuleAction::SyncPreset { .. } => "调用同步器",
            RuleAction::Workflow { .. } => "多步骤流程",
            RuleAction::Upload { .. } => "自动投稿到 B 站",
            RuleAction::Notify { .. } => "写入通知",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRule {
    pub id: String,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Empty means every recognised completion event.
    #[serde(default = "default_rule_event")]
    pub event_type: String,
    /// Empty means every room.
    #[serde(default)]
    pub room_id: Option<u32>,
    #[serde(default)]
    pub title_contains: String,
    pub action: RuleAction,
    #[serde(default)]
    pub timing: AutomationTiming,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub event_source_filter: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutomationTiming {
    pub processing: Vec<DailyWindow>,
    pub uploading: Vec<DailyWindow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyWindow {
    pub start: u16,
    pub end: u16,
}

fn default_rule_event() -> String { "FileClosed".into() }

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RuleRun {
    pub id: String,
    pub rule_id: String,
    pub rule_name: String,
    pub event_id: String,
    #[serde(default)]
    pub event_source: String,
    #[serde(default)]
    pub recording_span: Option<(DateTime<Utc>, DateTime<Utc>)>,
    #[serde(default)]
    pub retry_in_flight: bool,
    pub status: String,
    pub message: String,
    #[serde(default)]
    pub task_id: Option<String>,
    pub created_at: DateTime<Utc>,
    /// Notification created by a `notify` action (for inbox navigation/tests).
    #[serde(default)]
    pub notification_id: Option<String>,
    /// Event summary for display and for retrying a failed action.
    #[serde(default)]
    pub event_type: String,
    #[serde(default)]
    pub room_id: Option<u32>,
    #[serde(default)]
    pub event_title: String,
    #[serde(default)]
    pub relative_path: Option<String>,
    /// Snapshots needed to retry the failed step exactly once.
    #[serde(default)]
    pub event: Option<WebhookEvent>,
    #[serde(default)]
    pub rule: Option<AutomationRule>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub updated_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub workflow_steps: std::collections::BTreeMap<String, crate::workflow::StepState>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub workflow_candidates: std::collections::BTreeMap<String, crate::upload_records::UploadFileFingerprint>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workflow_cleanup: Vec<(crate::upload_records::UploadFileFingerprint, crate::workflow::CleanupState)>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AutomationStore {
    pub rules: Vec<AutomationRule>,
    pub runs: Vec<RuleRun>,
    /// `rule_id:event_id` keys that have already been processed.
    pub processed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct InboxStore {
    pub items: Vec<Notification>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Notification {
    pub id: String,
    pub title: String,
    pub body: String,
    /// "info", "success", "warning", or "danger"
    pub tone: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub read: bool,
}

// ---------------------------------------------------------------------------
// Tools and app snapshot
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolInfo {
    pub key: String,
    pub label: String,
    pub path: String,
    pub available: bool,
    pub version: String,
    pub detail: String,
    pub required_for: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolsStatus {
    pub tools: Vec<ToolInfo>,
    pub ffmpeg_encoders: Vec<String>,
    pub probed_at: Option<DateTime<Utc>>,
}

impl ToolsStatus {
    pub fn get(&self, key: &str) -> Option<&ToolInfo> {
        self.tools.iter().find(|t| t.key == key)
    }
    pub fn available(&self, key: &str) -> bool {
        self.get(key).is_some_and(|t| t.available)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebhookStatus {
    pub running: bool,
    pub address: String,
    pub received: u64,
    pub rejected: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DashboardStats {
    pub queued: usize,
    pub running: usize,
    pub failed: usize,
    pub completed: usize,
    pub recordings: usize,
    pub active_recordings: usize,
    pub recorded_bytes: u64,
    pub recordings_duration: f64,
    pub unread_notifications: usize,
}

/// Everything the UI needs for a frame. Cloned only when the backend revision changes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSnapshot {
    pub revision: u64,
    pub data_dir: String,
    pub settings: Settings,
    #[serde(default)]
    pub accounts: AccountStore,
    /// Recording-domain store (room pool, overrides, sessions, attempts,
    /// media files). It is the single source for recording history and
    /// statistics; `recorder` remains only as live engine state.
    #[serde(default)]
    pub recording: crate::recording::RecordingStore,
    pub tasks: Vec<TaskSnapshot>,
    pub presets: PresetStore,
    pub automation: AutomationStore,
    pub inbox: InboxStore,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
    /// Persistent submission records (outcome, audit, post steps, recycle).
    #[serde(default)]
    pub upload_records: Vec<crate::upload_records::UploadRecord>,
    pub recorder: RecorderCached,
    pub tools: ToolsStatus,
    pub webhook: WebhookStatus,
    pub recent_webhook_events: Vec<crate::webhook_ledger::WebhookLedgerEntry>,
    pub stats: DashboardStats,
    pub room_cache: Vec<(u32, LiveRoomInfo)>,
    #[serde(default)]
    pub state_error: Option<String>,
}

impl TaskSpec {
    pub fn output_path(&self) -> Option<&str> {
        match self {
            TaskSpec::Transcode(s) => Some(&s.output),
            TaskSpec::Burn(s) => Some(&s.output),
            TaskSpec::DanmakuConvert(s) => Some(&s.output),
            TaskSpec::AudioExtract(s) => Some(&s.output),
            TaskSpec::Merge(s) => Some(&s.output),
            TaskSpec::Repair(s) => Some(&s.output),
            TaskSpec::Clip(s) => Some(&s.output),
            TaskSpec::HotProgress(s) => Some(&s.output),
            TaskSpec::Download(s) => Some(&s.output_dir),
            TaskSpec::Upload(_) | TaskSpec::Sync(_) | TaskSpec::Webdav(_) => None,
        }
    }

}
