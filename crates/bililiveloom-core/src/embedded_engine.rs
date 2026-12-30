//! Embedded BililiveRecorder FLV engine integration.
//!
//! The in-process C ABI host lives in `native_engine.rs`. This module owns the
//! product contract around it:
//!
//! * engine asset discovery (NativeAOT preferred, hostfxr as the fallback
//!   layout) from the development/CI environment override or the packaged
//!   `tools/bililive-engine` directory (there is no user-selectable engine
//!   directory);
//! * mapping Loom's effective recording request onto the engine options;
//! * the engine's `<base>_PARTnnn.flv` writer layout (part names are final),
//!   including the `PartOpened` and `PartClosed`/`hasMedia` facts needed to
//!   register valid parts and discard empty ones without polluting history; and
//! * crash recovery for leftover part files.
//!
//! No child CLI or daemon participates in this engine.

use crate::ffmpeg_recorder::{StreamChoice, RECORD_REFERER, RECORD_USER_AGENT};
use crate::models::RecorderSegmentMode;
use crate::recording::AttemptConfigSnapshot;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(windows)]
use crate::native_engine::{
    self, EngineEvent, NativeRecording, RecordingOptions, EVENT_ERROR, EVENT_PART_CLOSED,
    EVENT_PART_OPENED, EVENT_PROGRESS, EVENT_STATE_CHANGED,
};

pub const ENGINE_DLL: &str = "BililiveFlvEngine.dll";
const RUNTIME_CONFIG: &str = "BililiveFlvEngine.runtimeconfig.json";
pub const PACKAGED_ENGINE_REL: &str = "tools/bililive-engine";
pub const ENGINE_DIR_ENV: &str = "BILILIVELOOM_NATIVE_ENGINE_DIR";
pub const RUNTIME_DIR_ENV: &str = "BILILIVELOOM_NATIVE_RUNTIME_DIR";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineLayout {
    /// Self-contained native DLL (no .NET runtime required).
    NativeAot,
    /// Managed assembly plus an app-local .NET runtime/hostfxr layout.
    HostFxr,
}

impl EngineLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::NativeAot => "NativeAOT",
            Self::HostFxr => "hostfxr",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetSource {
    /// `BILILIVELOOM_NATIVE_ENGINE_DIR` (development/CI override).
    Environment,
    /// `<exe dir>/tools/bililive-engine` in the packaged application.
    Packaged,
    /// Repository `native/dist` or local build outputs, development only.
    Development,
}

impl AssetSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Environment => "环境变量指定目录",
            Self::Packaged => "应用 tools 目录",
            Self::Development => "开发目录",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineAssets {
    pub engine_dir: PathBuf,
    /// Runtime root for the hostfxr layout (`host/fxr` and
    /// `shared/Microsoft.NETCore.App` live below it). `None` for NativeAOT.
    pub runtime_root: Option<PathBuf>,
    pub layout: EngineLayout,
    pub source: AssetSource,
}

impl EngineAssets {
    pub fn dll(&self) -> PathBuf {
        self.engine_dir.join(ENGINE_DLL)
    }
}

/// Resolve the embedded engine directory and layout for this process.
///
/// Precedence: `BILILIVELOOM_NATIVE_ENGINE_DIR`, packaged
/// `tools/bililive-engine` beside the executable, then repository development
/// outputs (`native/dist/engine/win-x64/aot` preferred over hostfxr). A bad
/// environment directory is reported as an error, never silently replaced.
/// There is no user-selectable engine directory.
pub fn resolve() -> Result<EngineAssets, String> {
    // Unit tests can force a specific (or missing) engine directory on the
    // calling thread without touching the process-wide environment override.
    #[cfg(test)]
    if let Some(forced) = TEST_ENGINE_DIR.with(|slot| slot.borrow().clone()) {
        let env_runtime = env::var_os(RUNTIME_DIR_ENV).map(PathBuf::from);
        return match forced {
            Some(dir) => assets_at(
                &dir,
                AssetSource::Environment,
                env_runtime,
            ),
            None => Err("测试强制：内嵌录播姬引擎不可用".to_string()),
        };
    }
    let env_engine = env::var_os(ENGINE_DIR_ENV).map(PathBuf::from);
    let env_runtime = env::var_os(RUNTIME_DIR_ENV).map(PathBuf::from);
    let exe_dir = crate::tools::exe_dir();
    let dev_roots = development_roots(&exe_dir);
    resolve_with(env_engine.as_deref(), env_runtime.as_deref(), &exe_dir, &dev_roots)
}

#[cfg(test)]
thread_local! {
    /// `None`: no override; `Some(None)`: force unavailable;
    /// `Some(Some(dir))`: force this engine directory.
    static TEST_ENGINE_DIR: std::cell::RefCell<Option<Option<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test guard: force the embedded engine directory on the current thread.
/// Restores the previous override when dropped.
#[cfg(test)]
pub(crate) struct TestEngineDirGuard {
    previous: Option<Option<PathBuf>>,
}

#[cfg(test)]
impl Drop for TestEngineDirGuard {
    fn drop(&mut self) {
        TEST_ENGINE_DIR.with(|slot| *slot.borrow_mut() = self.previous.take());
    }
}

#[cfg(test)]
pub(crate) fn force_test_engine_dir(dir: Option<&Path>) -> TestEngineDirGuard {
    let previous = TEST_ENGINE_DIR.with(|slot| {
        let mut slot = slot.borrow_mut();
        std::mem::replace(&mut *slot, Some(dir.map(Path::to_path_buf)))
    });
    TestEngineDirGuard { previous }
}

/// Result of one embedded FLV repair.
#[derive(Debug, Clone, Default)]
pub struct EmbeddedRepair {
    /// Produced media-bearing FLV paths in part order.
    pub outputs: Vec<PathBuf>,
    /// Concise, human-readable log lines derived from the library's `FixResult`
    /// (statistics and bounded pipeline comments). Empty when there is nothing
    /// worth logging.
    pub log_lines: Vec<String>,
}

/// Repair an FLV with the embedded engine and return the produced media FLV
/// paths in part order plus log lines summarizing the library's `FixResult`.
/// Parts explicitly flagged `outputHasMedia=false` are not returned. This is a
/// synchronous call; cancellation is not exposed by the current repair ABI.
pub fn repair_flv(
    input: &Path,
    output_base: &Path,
) -> Result<EmbeddedRepair, String> {
    #[cfg(windows)]
    {
        let assets = resolve()?;
        let engine = native_engine::load(&assets.engine_dir, assets.runtime_root.as_deref())?;
        let outcome = engine.repair(input, output_base)?;
        let mut outputs = Vec::new();
        for (index, path) in outcome.result.output_paths.iter().enumerate() {
            if outcome.result.output_has_media.get(index) == Some(&Some(false)) {
                continue;
            }
            outputs.push(PathBuf::from(path));
        }
        if outputs.is_empty() {
            return Err("内嵌录播姬修复未产生包含媒体的 FLV 输出".to_string());
        }
        Ok(EmbeddedRepair {
            log_lines: repair_log_lines(&outcome.result, &outputs),
            outputs,
        })
    }
    #[cfg(not(windows))]
    {
        let _ = (input, output_base);
        Err("内嵌录播姬引擎当前仅支持 Windows".to_string())
    }
}

/// Summarize the bounded `FixResult` the engine already reports (statistics
/// and comments) for the task log. No ABI change is needed: the Rust host
/// already parses the repair-finished event.
#[cfg(windows)]
fn repair_log_lines(result: &native_engine::FixResult, media_outputs: &[PathBuf]) -> Vec<String> {
    const MAX_LOGGED_COMMENTS: usize = 8;
    let mut lines = Vec::new();
    let total = result.total_comment_count.max(0) as usize;
    let shown = result.comments.len().min(MAX_LOGGED_COMMENTS);
    let ignored_outputs = result.output_paths.len().saturating_sub(media_outputs.len());
    let mut summary = format!(
        "[内嵌录播姬] 修复完成：输入 {} 字节 → 输出 {} 字节，共 {} 个输出（含媒体 {} 个",
        result.input_bytes,
        result.output_bytes,
        result.output_paths.len(),
        media_outputs.len()
    );
    if ignored_outputs > 0 {
        summary.push_str(&format!("，忽略不含媒体的输出 {ignored_outputs} 个"));
    }
    summary.push_str(&format!(
        "）；修复记录 {total} 条（需人工处理 {}，无法修复 {}，时间戳跳变 {}，重复数据 {}）",
        result.action_required_comments,
        result.unrepairable_comments,
        result.timestamp_jump_comments,
        result.repeating_data_comments
    ));
    lines.push(summary);
    for comment in result.comments.iter().take(MAX_LOGGED_COMMENTS) {
        lines.push(format!("[内嵌录播姬] {comment}"));
    }
    if total > shown {
        lines.push(format!(
            "[内嵌录播姬] 其余 {} 条修复记录未展开（总计 {total} 条）",
            total - shown
        ));
    }
    lines
}

fn resolve_with(
    env_engine: Option<&Path>,
    env_runtime: Option<&Path>,
    exe_dir: &Path,
    dev_roots: &[PathBuf],
) -> Result<EngineAssets, String> {
    if let Some(dir) = env_engine {
        return assets_at(dir, AssetSource::Environment, env_runtime.map(Path::to_path_buf))
            .map_err(|err| format!("环境变量 {ENGINE_DIR_ENV} 指向的内嵌录播姬引擎目录无效：{err}"));
    }
    let packaged = exe_dir.join(PACKAGED_ENGINE_REL);
    if packaged.join(ENGINE_DLL).is_file() {
        return assets_at(&packaged, AssetSource::Packaged, env_runtime.map(Path::to_path_buf));
    }
    for root in dev_roots {
        let aot = root.join("dist/engine/win-x64/aot");
        if aot.join(ENGINE_DLL).is_file() {
            return assets_at(&aot, AssetSource::Development, env_runtime.map(Path::to_path_buf));
        }
        let hostfxr = root.join("dist/engine/win-x64/hostfxr/engine");
        if hostfxr.join(ENGINE_DLL).is_file() {
            return assets_at(
                &hostfxr,
                AssetSource::Development,
                env_runtime.map(Path::to_path_buf),
            );
        }
        // Local `dotnet build` output used by native_engine_host tests. The
        // app-local runtime bundle is optional; without it the engine may
        // still load a machine-installed runtime.
        let local_build = root.join("BililiveFlvEngine/bin/Release/net10.0");
        if local_build.join(ENGINE_DLL).is_file() {
            let runtime = env_runtime.map(Path::to_path_buf).or_else(|| {
                let bundle = root.join("artifacts/runtime-bundle");
                bundle.is_dir().then_some(bundle)
            });
            return assets_at(&local_build, AssetSource::Development, runtime);
        }
    }
    Err(format!(
        "未找到内嵌录播姬引擎（{ENGINE_DLL}）。请将引擎放在程序旁 `{PACKAGED_ENGINE_REL}` 目录；开发/CI 可设置 {ENGINE_DIR_ENV}。"
    ))
}

fn development_roots(exe_dir: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push = |start: &Path| {
        for ancestor in start.ancestors().take(8) {
            let native = ancestor.join("native");
            if native.is_dir() && !roots.contains(&native) {
                roots.push(native);
            }
        }
    };
    push(exe_dir);
    if let Ok(cwd) = env::current_dir() {
        push(&cwd);
    }
    if let Ok(manifest) = env::var("CARGO_MANIFEST_DIR") {
        push(Path::new(&manifest));
    }
    roots
}

fn assets_at(
    dir: &Path,
    source: AssetSource,
    runtime_override: Option<PathBuf>,
) -> Result<EngineAssets, String> {
    let dir = std::path::absolute(dir).map_err(|err| {
        format!("无法解析引擎目录 {}：{err}", dir.display())
    })?;
    let dll = dir.join(ENGINE_DLL);
    if !dll.is_file() {
        return Err(format!(
            "目录 {} 中没有 {ENGINE_DLL}",
            dir.display()
        ));
    }
    let layout = if dir.join(RUNTIME_CONFIG).is_file() {
        EngineLayout::HostFxr
    } else {
        EngineLayout::NativeAot
    };
    let runtime_root = if layout == EngineLayout::HostFxr {
        runtime_override.or_else(|| {
            let bundled = dir.join("runtime");
            bundled.is_dir().then_some(bundled)
        })
    } else {
        None
    };
    Ok(EngineAssets {
        engine_dir: dir,
        runtime_root,
        layout,
        source,
    })
}

/// A recording request in Loom's terms, before it is mapped to the engine's
/// `RecordingOptions`. Kept separate from the Windows-only native struct so
/// tests and the rest of the supervisor do not depend on the loader.
#[derive(Debug, Clone)]
pub struct RecordingRequest {
    pub url: String,
    pub output_path: PathBuf,
    pub cookie: Option<String>,
    pub headers: Vec<String>,
    pub segment_mode: RecorderSegmentMode,
    pub segment_minutes: Option<u32>,
    pub segment_size_mb: Option<u64>,
    pub only_audio: bool,
    pub split_on_script_tag: bool,
    pub disable_split_on_h264_annex_b: bool,
    pub use_system_proxy: bool,
    pub proxy: Option<String>,
    pub timeout_watchdog_ms: Option<u32>,
    pub connect_timeout_ms: Option<i32>,
}

impl RecordingRequest {
    /// Build the request for the chosen Bilibili stream and the recording
    /// session's frozen configuration snapshot. Bilibili live playback headers
    /// match FFmpeg's recording path; cookies are not held by the recording
    /// settings.
    pub fn from_snapshot(
        choice: &StreamChoice,
        output: &Path,
        config: &AttemptConfigSnapshot,
    ) -> Self {
        Self {
            url: choice.url.clone(),
            output_path: output.to_path_buf(),
            cookie: None,
            headers: vec![
                format!("User-Agent: {RECORD_USER_AGENT}"),
                format!("Referer: {RECORD_REFERER}"),
                "Origin: https://live.bilibili.com".into(),
            ],
            segment_mode: config.segment_mode,
            segment_minutes: Some(config.segment_minutes),
            segment_size_mb: Some(config.segment_size_mb),
            only_audio: config.only_audio,
            // Upstream's default split policy is kept: Loom's explicit segment
            // settings drive time/size rotation, not these two internal rules.
            split_on_script_tag: false,
            disable_split_on_h264_annex_b: false,
            use_system_proxy: false,
            proxy: None,
            timeout_watchdog_ms: Some(10_000),
            connect_timeout_ms: Some(10_000),
        }
    }
}

#[cfg(windows)]
fn recording_options(request: &RecordingRequest) -> Result<RecordingOptions, String> {
    if request.url.trim().is_empty() {
        return Err("内嵌录播姬缺少直播流 URL".into());
    }
    if !request.output_path.is_absolute() {
        return Err(format!(
            "内嵌录播姬需要绝对输出路径：{}",
            request.output_path.display()
        ));
    }
    if !request
        .output_path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("flv"))
    {
        return Err(format!(
            "内嵌录播姬只输出 FLV，输出路径必须以 .flv 结尾：{}",
            request.output_path.display()
        ));
    }
    let max_duration_minutes = request.segment_minutes
        .filter(|minutes| request.segment_mode.uses_time_limit() && *minutes > 0)
        .map(f64::from);
    let max_size_megabytes = request.segment_size_mb
        .filter(|megabytes| request.segment_mode.uses_size_limit() && *megabytes > 0)
        .map(|megabytes| megabytes as f64);
    Ok(RecordingOptions {
        url: request.url.clone(),
        output_base_path: request.output_path.to_string_lossy().into_owned(),
        cookie: request
            .cookie
            .clone()
            .map(|cookie| cookie.trim().to_string())
            .filter(|cookie| !cookie.is_empty()),
        headers: (!request.headers.is_empty()).then(|| request.headers.clone()),
        max_duration_minutes,
        max_size_megabytes,
        timeout_watchdog_ms: request.timeout_watchdog_ms.unwrap_or(10_000),
        connect_timeout_ms: request.connect_timeout_ms.unwrap_or(10_000),
        use_system_proxy: request.use_system_proxy,
        proxy: request
            .proxy
            .clone()
            .map(|proxy| proxy.trim().to_string())
            .filter(|proxy| !proxy.is_empty()),
        split_on_script_tag: request.split_on_script_tag,
        disable_split_on_h264_annex_b: request.disable_split_on_h264_annex_b,
        audio_only: request.only_audio,
    })
}

/// One closed engine part. `has_media` is the engine's probe result:
/// `Some(false)` must never become media; `None` means the probe failed and the
/// file size decides; `Some(true)` is a valid part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativePartRecord {
    pub path: PathBuf,
    pub has_media: Option<bool>,
}

/// One `PartOpened` fact from the engine. The path is already the part's final
/// name (`<base>_PARTnnn.flv`); the supervisor emits per-part events and rows
/// once the part is known to contain media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeOpenPart {
    pub path: PathBuf,
    pub session_id: Option<String>,
    pub opened_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Facts observed from the engine's ordered callback stream. The supervisor
/// reads this snapshot on its own tick; callbacks never touch backend locks.
#[derive(Debug, Clone, Default)]
pub struct NativeReport {
    pub state: String,
    pub started: bool,
    pub total_output_bytes: u64,
    pub opened_parts: Vec<NativeOpenPart>,
    pub closed_parts: Vec<NativePartRecord>,
    pub fatal_error: Option<String>,
    pub end_reason: Option<String>,
}

impl NativeReport {
    pub fn started(&self) -> bool {
        self.started
            || self.total_output_bytes > 0
            || self
                .closed_parts
                .iter()
                .any(|part| part.has_media == Some(true))
            || !self.opened_parts.is_empty()
    }
}

/// Shared, callback-safe access to a `NativeReport`.
#[derive(Clone)]
pub struct NativeReportHandle(Arc<Mutex<NativeReport>>);

impl NativeReportHandle {
    #[cfg(test)]
    pub(crate) fn new(report: NativeReport) -> Self {
        Self(Arc::new(Mutex::new(report)))
    }

    pub fn snapshot(&self) -> NativeReport {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn started(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .started()
    }

    pub fn total_output_bytes(&self) -> u64 {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .total_output_bytes
    }
}

#[cfg(windows)]
fn apply_event(report: &Mutex<NativeReport>, event: EngineEvent) {
    let mut report = report
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match event.kind {
        EVENT_STATE_CHANGED => {
            if let Some(state) = event.state() {
                report.state = state.to_string();
                if state == "recording" {
                    report.started = true;
                }
            }
            if let Some(reason) = event.end_reason() {
                report.end_reason = Some(reason.to_string());
            }
        }
        EVENT_PART_OPENED => {
            report.started = true;
            if let Some(path) = event.path() {
                report.opened_parts.push(NativeOpenPart {
                    path: PathBuf::from(path),
                    session_id: event
                        .value
                        .get("sessionId")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string),
                    opened_at: event
                        .value
                        .get("fileOpenTime")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
                        .map(|time| time.with_timezone(&chrono::Utc)),
                });
            }
        }
        EVENT_PART_CLOSED => {
            if let Some(path) = event.path() {
                let has_media = event.has_media();
                if has_media == Some(true) {
                    report.started = true;
                }
                report.closed_parts.push(NativePartRecord {
                    path: PathBuf::from(path),
                    has_media,
                });
            }
        }
        EVENT_ERROR => {
            // Non-fatal diagnostics are upstream warnings; only fatal errors
            // fail an attempt. `is_fatal_error` fails closed on missing metadata.
            if event.is_fatal_error() {
                report.fatal_error = Some(event.summary());
            }
        }
        EVENT_PROGRESS => {
            report.started = true;
            if let Some(bytes) = event
                .value
                .get("totalOutputBytes")
                .and_then(serde_json::Value::as_u64)
            {
                report.total_output_bytes = report.total_output_bytes.max(bytes);
            }
        }
        _ => {}
    }
}

/// A successfully completed session must have no fatal error and a successful
/// final end reason. `error` and any non-success end reason (including a
/// fatal `"error"` reason even if no error event was observed) fail the attempt
/// and feed the one-time FFmpeg fallback.
pub fn session_succeeded(error: Option<&str>, end_reason: Option<&str>) -> bool {
    error.is_none()
        && matches!(
            end_reason,
            None | Some("upstream-ended") | Some("user-stop")
        )
}

/// Loaded embedded engine ready to start a session.
#[cfg(windows)]
pub struct EmbeddedEngine(native_engine::NativeEngine);
#[cfg(not(windows))]
pub enum EmbeddedEngine {}

impl EmbeddedEngine {
    pub fn load(assets: &EngineAssets) -> Result<Self, String> {
        #[cfg(windows)]
        {
            native_engine::load(&assets.engine_dir, assets.runtime_root.as_deref()).map(Self)
        }
        #[cfg(not(windows))]
        {
            let _ = assets;
            Err("内嵌录播姬引擎当前仅支持 Windows".to_string())
        }
    }

    pub fn start(
        self,
        request: &RecordingRequest,
    ) -> Result<(NativeRecorder, NativeReportHandle), String> {
        #[cfg(windows)]
        {
            let options = recording_options(request)?;
            let report = Arc::new(Mutex::new(NativeReport::default()));
            let callback_report = report.clone();
            let recording = NativeRecording::spawn(
                self.0,
                options,
                move |event| apply_event(&callback_report, event),
                || {},
            )?;
            Ok((
                NativeRecorder { recording },
                NativeReportHandle(report),
            ))
        }
        #[cfg(not(windows))]
        {
            let _ = request;
            match self {}
        }
    }
}

/// Bound native session handle with a bounded orderly shutdown.
#[cfg(windows)]
pub struct NativeRecorder {
    recording: NativeRecording,
}

#[cfg(windows)]
impl NativeRecorder {
    pub fn stop(&self) {
        self.recording.stop();
    }

    pub fn cut(&self) {
        self.recording.cut();
    }

    pub fn is_finished(&self) -> bool {
        self.recording.is_finished()
    }

    pub fn error(&self) -> Option<String> {
        self.recording.error()
    }

    pub fn end_reason(&self) -> Option<String> {
        self.recording.end_reason()
    }

    pub fn join_within(self, timeout: Duration) -> Result<Option<String>, String> {
        self.recording.join_within(timeout)
    }
}

/// Non-Windows placeholder. `EmbeddedEngine::load` always fails there, so no
/// value can exist; the methods keep the supervisor cross-platform compilable.
#[cfg(not(windows))]
pub enum NativeRecorder {}

#[cfg(not(windows))]
impl NativeRecorder {
    pub fn stop(&self) {
        match *self {}
    }

    pub fn cut(&self) {
        match *self {}
    }

    pub fn is_finished(&self) -> bool {
        match *self {}
    }

    pub fn error(&self) -> Option<String> {
        match *self {}
    }

    pub fn end_reason(&self) -> Option<String> {
        match *self {}
    }

    pub fn join_within(self, _timeout: Duration) -> Result<Option<String>, String> {
        match self {}
    }
}

/// Existing part files for an intended final path, sorted by part index. The
/// embedded writer opens `<stem>_PARTnnn<ext>` instead of `final_path`.
/// Case-folded comparison key for paths that may be reported with different
/// casing (Windows file names are case-insensitive). Only used for duplicate
/// detection/comparison; the stored value is always the on-disk path.
pub fn part_path_key(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text
    }
}

/// Resolve `path` to the directory entry's on-disk spelling (same case-folded
/// key) when it exists; otherwise return it unchanged. Used so stored media
/// paths always carry the real file-name casing even when a callback reports a
/// different case variant.
pub fn on_disk_spelling(path: &Path) -> PathBuf {
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let key = part_path_key(path);
    let Ok(entries) = fs::read_dir(parent) else {
        return path.to_path_buf();
    };
    for entry in entries.flatten() {
        let candidate = entry.path();
        if part_path_key(&candidate) == key {
            return candidate;
        }
    }
    path.to_path_buf()
}

/// Existing part files for an intended final path, sorted by part index. The
pub fn part_paths(final_path: &Path) -> Vec<PathBuf> {
    let dir = final_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = final_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let ext = final_path
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_else(|| "flv".into())
        .to_lowercase();
    // Windows file names are case-insensitive: match the `_PART` prefix and
    // the extension (`.flv` / `.FLV`) case-insensitively while returning the
    // on-disk path spelling.
    let prefix = format!("{stem}_part");
    let suffix = format!(".{ext}");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut parts: Vec<(u64, PathBuf)> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter_map(|path| {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                return None;
            };
            let lowered = name.to_lowercase();
            let Some(index) = lowered
                .strip_prefix(&prefix)
                .and_then(|rest| rest.strip_suffix(&suffix))
            else {
                return None;
            };
            // Upstream formats with D3 (`_PART000`, `_PART999`) and keeps
            // counting (`_PART1000`) for long sessions. Accept at least three
            // digits; this still rejects unrelated `{stem}_PART1.flv` files.
            if index.len() < 3 || !index.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            index.parse::<u64>().ok().map(|index| (index, path))
        })
        .collect();
    // Numeric order, not lexicographic: "PART999" must precede "PART1000".
    parts.sort_by_key(|(index, _)| *index);
    parts.into_iter().map(|(_, path)| path).collect()
}

fn suffixed(path: &Path, index: u32) -> PathBuf {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let ext = path.extension().map(|ext| ext.to_string_lossy().into_owned());
    match ext {
        Some(ext) if !ext.is_empty() => parent.join(format!("{stem} ({index}).{ext}")),
        _ => parent.join(format!("{stem} ({index})")),
    }
}

/// Path the engine opens for part `index`. The part path is final: the
/// supervisor must not rename it after the session ends.
pub fn part_path(final_path: &Path, index: u32) -> PathBuf {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = final_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".into());
    let ext = final_path
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .filter(|ext| !ext.is_empty())
        .unwrap_or_else(|| "flv".into());
    parent.join(format!("{stem}_PART{index:03}.{ext}"))
}

/// Part ordinal parsed from a path produced by [`part_path`]. Accepts the
/// engine's minimum three-digit rendering and larger numeric indices.
pub fn part_index(final_path: &Path, part: &Path) -> Option<u32> {
    let stem = final_path.file_stem()?.to_string_lossy().to_lowercase();
    let ext = final_path
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .filter(|ext| !ext.is_empty())
        .unwrap_or_else(|| "flv".into())
        .to_lowercase();
    let name = part.file_name()?.to_str()?;
    let lowered = name.to_lowercase();
    let rest = lowered
        .strip_prefix(&format!("{stem}_part"))?
        .strip_suffix(&format!(".{ext}"))?;
    if rest.len() < 3 || !rest.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

/// Collision-safe intended path. Both the final file and leftover `_PARTnnn`
/// files reserve a name because the engine opens parts with `FileMode.Create`.
/// Same-base per-part XML files (`<stem>_PARTnnn.xml`) reserve the name too so
/// a new part can never collide with an existing danmaku sidecar (R7).
pub fn unique_output_path(candidate: &Path) -> PathBuf {
    if !candidate.exists() && part_paths(candidate).is_empty() && !part_xml_exists(candidate) {
        return candidate.to_path_buf();
    }
    for index in 2..=9999u32 {
        let next = suffixed(candidate, index);
        if !next.exists() && part_paths(&next).is_empty() && !part_xml_exists(&next) {
            return next;
        }
    }
    candidate.to_path_buf()
}

/// Whether any `<stem>_PART<digits>.xml` sidecar exists for an intended final
/// path (the XML counterpart of [`part_paths`], which lists only video parts).
fn part_xml_exists(final_path: &Path) -> bool {
    let dir = final_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = final_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let prefix = format!("{}_part", stem.to_lowercase());
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return false;
        };
        let lowered = name.to_lowercase();
        let Some(rest) = lowered.strip_prefix(&prefix) else {
            return false;
        };
        let Some(index) = rest.strip_suffix(".xml") else {
            return false;
        };
        index.len() >= 3 && index.chars().all(|ch| ch.is_ascii_digit())
    })
}

#[derive(Debug, Default, Clone)]
pub struct PartCollection {
    /// Valid final part paths in part order. Embedded part names are already
    /// final; nothing is renamed.
    pub valid: Vec<NativePartRecord>,
    /// Parts explicitly flagged `hasMedia: false` or left zero-byte.
    pub ignored_empty: usize,
    /// Closed parts reported by the engine but already missing on disk.
    pub missing: usize,
    pub warnings: Vec<String>,
}

/// Collect valid embedded parts using the ordered `PartClosed`/`hasMedia` facts,
/// augmented by a filesystem scan so a missing callback cannot silently leave
/// data behind. Part paths are final and are never renamed. `hasMedia == false`
/// and zero-byte files are removed and never become media rows; valid parts are
/// returned in part order.
pub fn collect_valid_parts(
    final_path: &Path,
    closed: &[NativePartRecord],
) -> PartCollection {
    let mut merged: Vec<NativePartRecord> = Vec::new();
    for record in closed {
        if !merged
            .iter()
            .any(|known| part_path_key(&known.path) == part_path_key(&record.path))
        {
            merged.push(record.clone());
        }
    }
    for scanned in part_paths(final_path) {
        if !merged
            .iter()
            .any(|known| part_path_key(&known.path) == part_path_key(&scanned))
        {
            merged.push(NativePartRecord {
                path: scanned,
                has_media: None,
            });
        }
    }
    let mut result = PartCollection::default();
    for record in merged {
        if record.has_media == Some(false) {
            match fs::remove_file(&record.path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => result
                    .warnings
                    .push(format!("无法移除空分段 {}：{err}", record.path.display())),
            }
            result.ignored_empty += 1;
            continue;
        }
        match fs::metadata(&record.path) {
            Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {
                result.valid.push(record)
            }
            Ok(_) => {
                match fs::remove_file(&record.path) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => result
                        .warnings
                        .push(format!("无法移除空分段 {}：{err}", record.path.display())),
                }
                result.ignored_empty += 1;
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => result.missing += 1,
            Err(err) => result
                .warnings
                .push(format!("无法读取分段 {}：{err}", record.path.display())),
        }
    }
    result
}

/// Result of a bounded crash-recovery scan.
#[derive(Debug, Default, Clone)]
pub struct RecoveryReport {
    /// Valid final part paths left untouched for the user to keep.
    pub preserved: Vec<PathBuf>,
    /// Zero-byte leftover parts removed by the recovery pass.
    pub removed_empty: usize,
    pub failures: Vec<String>,
    /// True when the scan hit its entry/depth limit.
    pub truncated: bool,
}

fn intended_final_path(part: &Path) -> Option<PathBuf> {
    let name = part.file_name()?.to_str()?;
    // Recovery only needs to recognize embedded `_PARTnnn` files; matching the
    // `.flv`/`.FLV` extension and `_PART` marker case-insensitively is what
    // matters on Windows.
    let lowered = name.to_lowercase();
    let full_stem = lowered.strip_suffix(".flv")?;
    let index = full_stem.rfind("_part")?;
    let digits = &full_stem[index + 5..];
    if digits.len() < 3 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let base = &full_stem[..index];
    if base.is_empty() {
        return None;
    }
    Some(
        part.parent()
            .unwrap_or_else(|| Path::new("."))
            .join(format!("{base}.flv")),
    )
}

/// Inspect leftover engine part files found under `root`. Embedded part names
/// are final, so recovery must not rename them: non-empty parts are preserved
/// in place and zero-byte parts (which can carry no media) are removed. The walk
/// is bounded (50k entries, depth 8) and runs at first supervisor start only,
/// after shutdown has drained every runtime.
pub fn recover_leftover_parts(root: &Path) -> RecoveryReport {
    let mut report = RecoveryReport::default();
    if !root.is_dir() {
        return report;
    }
    let mut pending = vec![(root.to_path_buf(), 0u32)];
    let mut seen = 0usize;
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > 50_000 {
                report.truncated = true;
                break;
            }
            let path = entry.path();
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if depth < 8 {
                    pending.push((path, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            if intended_final_path(&path).is_none() {
                continue;
            }
            match fs::metadata(&path) {
                Ok(metadata) if metadata.len() == 0 => match fs::remove_file(&path) {
                    Ok(()) => report.removed_empty += 1,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => report
                        .failures
                        .push(format!("无法移除空分段 {}：{err}", path.display())),
                },
                Ok(_) => report.preserved.push(path),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => report
                    .failures
                    .push(format!("无法读取分段 {}：{err}", path.display())),
            }
        }
        if report.truncated {
            break;
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Settings;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "blt-embedded-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_aot(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(ENGINE_DLL), b"fake native engine").unwrap();
    }

    fn write_hostfxr(dir: &Path) {
        write_aot(dir);
        fs::write(dir.join(RUNTIME_CONFIG), b"{}").unwrap();
        let fxr = dir.join("runtime/host/fxr/10.0.0");
        fs::create_dir_all(&fxr).unwrap();
        fs::write(fxr.join("hostfxr.dll"), b"fake hostfxr").unwrap();
    }

    #[test]
    fn environment_packaged_and_development_assets_resolve_in_order() {
        let base = temp_dir("assets");
        let env_dir = base.join("env-hostfxr");
        write_hostfxr(&env_dir);
        let exe_dir = base.join("app");
        let packaged = exe_dir.join(PACKAGED_ENGINE_REL);
        write_aot(&packaged);

        // The environment override wins over the packaged directory.
        let assets = resolve_with(Some(&env_dir), None, &exe_dir, &[]).unwrap();
        assert_eq!(assets.engine_dir, std::path::absolute(&env_dir).unwrap());
        assert_eq!(assets.layout, EngineLayout::HostFxr);
        assert_eq!(assets.source, AssetSource::Environment);
        assert_eq!(
            assets.runtime_root.as_deref(),
            Some(std::path::absolute(env_dir.join("runtime")).unwrap().as_path())
        );

        let assets = resolve_with(None, None, &exe_dir, &[]).unwrap();
        assert_eq!(assets.engine_dir, std::path::absolute(&packaged).unwrap());
        assert_eq!(assets.layout, EngineLayout::NativeAot);
        assert_eq!(assets.source, AssetSource::Packaged);

        // Without any packaged layout, repository development outputs are used;
        // the NativeAOT dist directory is preferred over the hostfxr layout.
        let native = base.join("native");
        let aot = native.join("dist/engine/win-x64/aot");
        let hostfxr = native.join("dist/engine/win-x64/hostfxr/engine");
        write_aot(&aot);
        write_hostfxr(&hostfxr);
        let assets = resolve_with(None, None, &base.join("no-app"), &[native.clone()]).unwrap();
        assert_eq!(assets.engine_dir, std::path::absolute(&aot).unwrap());
        assert_eq!(assets.layout, EngineLayout::NativeAot);
        assert_eq!(assets.source, AssetSource::Development);

        fs::remove_file(aot.join(ENGINE_DLL)).unwrap();
        let assets = resolve_with(None, None, &base.join("no-app"), &[native]).unwrap();
        assert_eq!(assets.engine_dir, std::path::absolute(&hostfxr).unwrap());
        assert_eq!(assets.layout, EngineLayout::HostFxr);
        assert_eq!(assets.source, AssetSource::Development);
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn invalid_environment_dir_does_not_fall_back_and_missing_assets_explain_the_contract() {
        let base = temp_dir("assets-invalid");
        let missing = base.join("missing");
        let err = resolve_with(Some(&missing), None, &base.join("app"), &[]).unwrap_err();
        assert!(err.contains("环境变量"), "{err}");
        assert!(err.contains(ENGINE_DLL), "{err}");

        let err = resolve_with(None, None, &base.join("app"), &[]).unwrap_err();
        assert!(err.contains("未找到内嵌录播姬引擎"), "{err}");
        assert!(err.contains(PACKAGED_ENGINE_REL), "{err}");
        fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn session_success_respects_fatal_and_non_success_end_reasons() {
        assert!(session_succeeded(None, Some("upstream-ended")));
        assert!(session_succeeded(None, Some("user-stop")));
        assert!(session_succeeded(None, None));
        assert!(!session_succeeded(None, Some("error")));
        assert!(!session_succeeded(None, Some("watchdog")));
        assert!(!session_succeeded(Some("fatal"), Some("upstream-ended")));
    }

    #[cfg(windows)]
    #[test]
    fn recording_options_map_headers_cookie_audio_split_and_segment_thresholds() {
        let output = PathBuf::from("C:/ recordings/主播.flv");
        let mut request = RecordingRequest {
            url: "https://a.example/live/avc.flv?k=1".into(),
            output_path: output.clone(),
            cookie: Some("  SESSDATA=abc  ".into()),
            headers: vec![
                format!("User-Agent: {RECORD_USER_AGENT}"),
                format!("Referer: {RECORD_REFERER}"),
                "Origin: https://live.bilibili.com".into(),
            ],
            segment_mode: RecorderSegmentMode::Time,
            segment_minutes: Some(90),
            segment_size_mb: Some(1024),
            only_audio: true,
            split_on_script_tag: true,
            disable_split_on_h264_annex_b: true,
            use_system_proxy: true,
            proxy: Some("  http://127.0.0.1:7890  ".into()),
            timeout_watchdog_ms: Some(5_000),
            connect_timeout_ms: Some(6_000),
        };
        let options = recording_options(&request).unwrap();
        assert_eq!(options.url, request.url);
        assert_eq!(
            options.output_base_path,
            output.to_string_lossy().into_owned()
        );
        assert_eq!(options.cookie.as_deref(), Some("SESSDATA=abc"));
        let headers = options.headers.as_ref().unwrap();
        assert_eq!(headers.len(), 3);
        assert!(headers[0].starts_with("User-Agent: Mozilla/"));
        assert!(headers[1].starts_with("Referer: https://live.bilibili.com/"));
        assert_eq!(headers[2], "Origin: https://live.bilibili.com");
        assert!(options.audio_only);
        assert_eq!(options.max_duration_minutes, Some(90.0));
        assert_eq!(options.max_size_megabytes, None);
        assert!(options.split_on_script_tag);
        assert!(options.disable_split_on_h264_annex_b);
        assert!(options.use_system_proxy);
        assert_eq!(options.proxy.as_deref(), Some("http://127.0.0.1:7890"));
        assert_eq!(options.timeout_watchdog_ms, 5_000);
        assert_eq!(options.connect_timeout_ms, 6_000);

        request.segment_mode = RecorderSegmentMode::Size;
        request.segment_minutes = None;
        request.segment_size_mb = Some(512);
        let options = recording_options(&request).unwrap();
        assert_eq!(options.max_duration_minutes, None);
        assert_eq!(options.max_size_megabytes, Some(512.0));

        request.segment_mode = RecorderSegmentMode::TimeOrSize;
        request.segment_minutes = Some(90);
        let options = recording_options(&request).unwrap();
        assert_eq!(options.max_duration_minutes, Some(90.0));
        assert_eq!(options.max_size_megabytes, Some(512.0));

        request.segment_mode = RecorderSegmentMode::Off;
        let options = recording_options(&request).unwrap();
        assert_eq!(options.max_duration_minutes, None);
        assert_eq!(options.max_size_megabytes, None);

        // Only FLV output and an absolute path are valid for this writer.
        request.output_path = PathBuf::from("C:/recordings/out.mp4");
        assert!(recording_options(&request).is_err());
        request.output_path = PathBuf::from("relative.flv");
        assert!(recording_options(&request).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn effective_request_uses_bilibili_headers_and_engine_defaults() {
        let settings = Settings::for_dir(Path::new("C:/blt-embedded-test"));
        let effective = crate::recording::EffectiveConfig::resolve(
            &settings,
            &crate::recording::RoomOverrides::default(),
        )
        .unwrap();
        let config = AttemptConfigSnapshot::from_effective(&effective);
        let choice = StreamChoice {
            url: "https://a.example/live/avc.flv".into(),
            protocol: "http_stream".into(),
            format: "flv".into(),
            codec: "avc".into(),
            qn: 10000,
        };
        let output = PathBuf::from("C:/blt-embedded-test/recordings/主播.flv");
        let request = RecordingRequest::from_snapshot(&choice, &output, &config);
        assert_eq!(request.url, choice.url);
        assert_eq!(request.output_path, output);
        assert_eq!(request.cookie, None);
        assert_eq!(
            request.headers,
            vec![
                format!("User-Agent: {RECORD_USER_AGENT}"),
                format!("Referer: {RECORD_REFERER}"),
                "Origin: https://live.bilibili.com".to_string(),
            ]
        );
        assert!(!request.only_audio);
        assert!(!request.split_on_script_tag);
        assert!(!request.disable_split_on_h264_annex_b);
        assert_eq!(request.segment_mode, RecorderSegmentMode::Off);
        assert_eq!(request.timeout_watchdog_ms, Some(10_000));
        assert_eq!(request.connect_timeout_ms, Some(10_000));
    }

    #[test]
    fn valid_embedded_parts_keep_final_names_and_empty_parts_are_removed() {
        let dir = temp_dir("parts");
        let output = dir.join("主播 20261228.flv");
        let part = |index: u32| dir.join(format!("主播 20261228_PART{index:03}.flv"));
        fs::write(part(0), b"first").unwrap();
        fs::write(part(1), b"headers-only").unwrap();
        fs::write(part(2), b"second").unwrap();
        fs::write(part(3), b"").unwrap();
        // A stray lookalike that the engine did not report and the scan must
        // not adopt.
        fs::write(dir.join("主播 20261228_PART004.backup.flv"), b"x").unwrap();
        let closed = vec![
            NativePartRecord { path: part(0), has_media: Some(true) },
            NativePartRecord { path: part(1), has_media: Some(false) },
            NativePartRecord { path: part(2), has_media: None },
            NativePartRecord { path: part(3), has_media: Some(true) },
        ];
        let result = collect_valid_parts(&output, &closed);
        let paths: Vec<_> = result.valid.iter().map(|part| part.path.clone()).collect();
        assert_eq!(paths, vec![part(0), part(2)]);
        assert_eq!(result.ignored_empty, 2);
        assert_eq!(result.missing, 0);
        assert!(result.warnings.is_empty(), "{:?}", result.warnings);
        assert_eq!(fs::read(part(0)).unwrap(), b"first");
        assert_eq!(fs::read(part(2)).unwrap(), b"second");
        assert!(!part(1).exists() && !part(3).exists());
        assert!(!output.exists(), "parts are final and must not be renamed");
        assert!(dir.join("主播 20261228_PART004.backup.flv").is_file());
        assert_eq!(part_paths(&output).len(), 2);
        assert_eq!(part_index(&output, &part(0)), Some(0));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn leftover_parts_reserve_the_stem_and_crash_recovery_preserves_data() {
        let dir = temp_dir("recover");
        let nested = dir.join("主播").join("2026");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("直播_PART000.flv"), b"part0").unwrap();
        fs::write(nested.join("直播_PART001.flv"), b"part1").unwrap();
        fs::write(nested.join("直播_PART002.flv"), b"").unwrap();
        fs::write(nested.join("直播_PART000.backup.flv"), b"backup").unwrap();
        fs::write(nested.join("说明.flv"), b"main").unwrap();
        let intended = nested.join("直播.flv");
        assert_eq!(unique_output_path(&intended).file_name().unwrap(), "直播 (2).flv");
        let report = recover_leftover_parts(&dir);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.preserved.len(), 2);
        assert_eq!(report.removed_empty, 1);
        assert_eq!(fs::read(nested.join("直播_PART000.flv")).unwrap(), b"part0");
        assert_eq!(fs::read(nested.join("直播_PART001.flv")).unwrap(), b"part1");
        assert_eq!(fs::read(nested.join("说明.flv")).unwrap(), b"main");
        assert!(!nested.join("直播_PART002.flv").exists());
        assert!(nested.join("直播_PART000.backup.flv").is_file());
        assert!(!nested.join("直播.flv").exists());
        assert!(!nested.join("直播 (2).flv").exists());
        assert_eq!(part_paths(&nested.join("直播.flv")).len(), 2);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn four_digit_part_indices_are_adopted_and_recovered() {
        let dir = temp_dir("four-digit");
        fs::write(dir.join("long_PART1000.flv"), b"part1000").unwrap();
        fs::write(dir.join("long_PART999.flv"), b"part999").unwrap();
        assert_eq!(part_paths(&dir.join("long.flv")).len(), 2);
        assert_eq!(part_index(&dir.join("long.flv"), &dir.join("long_PART1000.flv")), Some(1000));
        let report = recover_leftover_parts(&dir);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.preserved.len(), 2);
        assert!(dir.join("long_PART999.flv").is_file());
        assert!(dir.join("long_PART1000.flv").is_file());
        assert!(!dir.join("long.flv").exists());
        fs::remove_dir_all(&dir).ok();
    }

    #[cfg(windows)]
    fn event(kind: i32, json: &str) -> EngineEvent {
        EngineEvent {
            kind,
            value: serde_json::from_str(json).unwrap(),
            raw: json.to_string(),
        }
    }

    #[cfg(windows)]
    #[test]
    fn native_events_track_started_bytes_parts_fatal_error_and_end_reason() {
        let report = Mutex::new(NativeReport::default());
        apply_event(
            &report,
            event(EVENT_STATE_CHANGED, r#"{"type":1,"state":"starting"}"#),
        );
        assert!(!report.lock().unwrap().started());
        apply_event(
            &report,
            event(
                EVENT_PART_OPENED,
                r#"{"type":2,"path":"C:/rec/主播_PART000.flv","sessionId":"upstream-1","fileOpenTime":"2026-12-28T12:00:00+00:00"}"#,
            ),
        );
        apply_event(
            &report,
            event(
                EVENT_PROGRESS,
                r#"{"type":5,"totalOutputBytes":1024,"totalInputBytes":2048}"#,
            ),
        );
        apply_event(
            &report,
            event(
                EVENT_PART_CLOSED,
                r#"{"type":3,"path":"C:/rec/主播_PART000.flv","hasMedia":false}"#,
            ),
        );
        {
            let snapshot = report.lock().unwrap();
            assert!(snapshot.started());
            assert_eq!(snapshot.total_output_bytes, 1024);
            assert_eq!(snapshot.closed_parts.len(), 1);
            assert_eq!(snapshot.closed_parts[0].has_media, Some(false));
            assert_eq!(snapshot.opened_parts.len(), 1);
            assert_eq!(snapshot.opened_parts[0].path, PathBuf::from("C:/rec/主播_PART000.flv"));
            assert_eq!(snapshot.opened_parts[0].session_id.as_deref(), Some("upstream-1"));
            assert!(snapshot.opened_parts[0].opened_at.is_some());
            assert!(snapshot.fatal_error.is_none());
        }
        // Missing `fatal` metadata fails closed as a fatal engine error.
        apply_event(
            &report,
            event(
                EVENT_ERROR,
                r#"{"type":4,"state":"recording-error","message":"boom"}"#,
            ),
        );
        apply_event(
            &report,
            event(
                EVENT_STATE_CHANGED,
                r#"{"type":1,"state":"stopped","endReason":"error"}"#,
            ),
        );
        let snapshot = report.lock().unwrap();
        assert_eq!(snapshot.fatal_error.as_deref(), Some("recording-error: boom"));
        assert_eq!(snapshot.end_reason.as_deref(), Some("error"));
        assert!(!session_succeeded(
            snapshot.fatal_error.as_deref(),
            snapshot.end_reason.as_deref()
        ));
    }

    #[test]
    fn embedded_part_discovery_and_names_are_case_insensitive_for_windows_bases() {
        let dir = temp_dir("case-parts");
        fs::write(dir.join("Show_PART000.FLV"), b"part").unwrap();
        fs::write(dir.join("show_part001.flv"), b"part").unwrap();
        let intended = dir.join("SHOW.flv");
        let parts = part_paths(&intended);
        assert_eq!(parts.len(), 2, "uppercase extension and mixed-case marker are recognized: {parts:?}");
        assert!(parts.iter().any(|p| p == &dir.join("Show_PART000.FLV")));
        assert_eq!(part_index(&intended, &dir.join("Show_PART000.FLV")), Some(0));
        assert_eq!(part_index(&intended, &dir.join("show_part001.flv")), Some(1));
        // A case-variant base must not reuse the physical part names.
        let unique = unique_output_path(&intended);
        assert_ne!(unique, intended);
        // XML sidecars reserve the base too.
        let dir2 = temp_dir("case-xml");
        fs::write(dir2.join("Show_PART000.flv"), b"part").unwrap();
        fs::write(dir2.join("Show_PART000.xml"), b"<i/>").unwrap();
        let unique2 = unique_output_path(&dir2.join("Show.flv"));
        assert_ne!(unique2, dir2.join("Show.flv"));
        assert_eq!(part_path_key(Path::new("C:/Rec/Show_PART000.FLV")), part_path_key(Path::new("c:/rec/show_part000.flv")));
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&dir2).unwrap();
    }

    #[test]
    fn leftover_part_recovery_recognizes_uppercase_part_files() {
        let dir = temp_dir("case-recovery");
        fs::write(dir.join("Keep_PART000.FLV"), b"media").unwrap();
        fs::write(dir.join("Empty_PART001.flv"), Vec::<u8>::new()).unwrap();
        fs::write(dir.join("other.flv"), b"not a part").unwrap();
        let report = recover_leftover_parts(&dir);
        assert_eq!(report.preserved.len(), 1, "{report:?}");
        assert!(report.preserved[0].ends_with("Keep_PART000.FLV"));
        assert_eq!(report.removed_empty, 1);
        assert!(!dir.join("Empty_PART001.flv").exists());
        assert!(dir.join("other.flv").exists(), "non-part files are untouched");
        fs::remove_dir_all(&dir).unwrap();
    }
}
