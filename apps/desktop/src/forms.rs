//! Durable UI drafts. Nothing here performs I/O; page code turns these drafts
//! into core task specs and validates them through the same backend as the CLI.

use bililiveloom_core::models::*;
use bililiveloom_core::recording::RoomOverrides;
use bililiveloom_core::sync::SyncPlan;
use bililiveloom_core::Backend;
use cpui::Bitmap;
use std::collections::HashMap;
use std::path::Path;

/// Scene metadata for one file when a submission batches files from different
/// recording sessions (or a file whose session differs from the batch base).
#[derive(Clone)]
pub struct UploadFileScene {
    pub title: String,
    pub user: String,
    pub room_id: u32,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub has_danmaku: Option<bool>,
    pub cover: Option<String>,
}

pub struct UploadRecordingContext {
    pub title: String,
    pub user: String,
    pub room_id: u32,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub cover: Option<String>,
    pub use_cover: bool,
    /// Paths imported from this session, with their recorded paired XML status.
    pub files_with_danmaku: HashMap<String, bool>,
    /// Optional per-file scene overrides. Files not listed here fall back to
    /// the batch-level fields above.
    pub file_scenes: HashMap<String, UploadFileScene>,
}

impl UploadRecordingContext {
    /// Files added separately may come from unrelated streams. Only bind
    /// metadata to the exact file, including a workbench's future output.
    pub fn bind(slot: &mut Option<Self>, file: &str, scene: UploadFileScene) {
        let context = slot.get_or_insert_with(|| Self {
            title: scene.title.clone(),
            user: scene.user.clone(),
            room_id: scene.room_id,
            started_at: scene.started_at,
            cover: scene.cover.clone(),
            use_cover: true,
            files_with_danmaku: HashMap::new(),
            file_scenes: HashMap::new(),
        });
        context.file_scenes.insert(file.trim().to_owned(), scene);
    }

    pub fn forget(slot: &mut Option<Self>, file: &str) {
        if let Some(context) = slot {
            context.files_with_danmaku.remove(file.trim());
            context.file_scenes.remove(file.trim());
            if context.files_with_danmaku.is_empty() && context.file_scenes.is_empty() {
                *slot = None;
            }
        }
    }
}

/// Resolved scene/time/danmaku information for one upload part.
#[derive(Clone, PartialEq, Eq)]
pub struct UploadSceneView {
    pub title: String,
    pub user: String,
    pub room_id: Option<u32>,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub has_danmaku: Option<bool>,
}

impl UploadSceneView {
    /// Human label combining streamer / room / start time for previews.
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.user.trim().is_empty() {
            parts.push(self.user.trim().to_string());
        }
        if let Some(room) = self.room_id {
            parts.push(format!("房间 {room}"));
        }
        parts.push(self.started_at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string());
        parts.join(" · ")
    }
}

/// One row of the per-part batch preview. Built from the same resolved data
/// used to build `UploadSpec`, so preview and submission cannot diverge.
#[derive(Clone, PartialEq, Eq)]
pub struct UploadPartPreview {
    pub index: usize,
    pub file: String,
    pub name: String,
    pub scene: Option<UploadSceneView>,
    /// Effective title for this part, including the implicit filename default.
    pub rendered_title: String,
    pub title_missing: Vec<&'static str>,
}

pub struct UploadTextPreview {
    pub text: String,
    pub missing: Vec<&'static str>,
}

struct UploadTemplateVariables<'a> {
    file: Option<(&'a Path, usize)>,
    time: chrono::DateTime<chrono::Local>,
    title: &'a str,
    user: &'a str,
    room_id: Option<u32>,
    has_danmaku: Option<bool>,
}

/// Single-pass rendering keeps variable-looking text in the source metadata literal.
fn render_upload_template_vars(template: &str, vars: UploadTemplateVariables<'_>) -> UploadTextPreview {
    let file = vars.file.map(|(path, _)| path);
    let time = |format| Some(vars.time.format(format).to_string());
    let non_empty = |text: &str| {
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let replacements = [
        ("{{filename}}", file.and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned())),
        ("{{stem}}", file.and_then(Path::file_stem).map(|name| name.to_string_lossy().into_owned())),
        ("{{index}}", vars.file.map(|(_, index)| index.to_string())),
        ("{{now}}", time("%Y.%m.%d")),
        ("{{yyyy}}", time("%Y")),
        ("{{MM}}", time("%m")),
        ("{{dd}}", time("%d")),
        ("{{HH}}", time("%H")),
        ("{{mm}}", time("%M")),
        ("{{ss}}", time("%S")),
        ("{{title}}", non_empty(vars.title)),
        ("{{user}}", non_empty(vars.user)),
        ("{{roomId}}", vars.room_id.map(|room_id| room_id.to_string())),
        ("{{hasDanmaStr}}", vars.has_danmaku.map(|has_danmaku| if has_danmaku { "有弹幕".into() } else { String::new() })),
    ];
    let mut preview = UploadTextPreview {
        text: String::with_capacity(template.len()),
        missing: Vec::new(),
    };
    let mut rest = template;
    'scan: while !rest.is_empty() {
        for (token, value) in &replacements {
            if rest.starts_with(token) {
                if let Some(value) = value {
                    preview.text.push_str(value);
                } else {
                    preview.text.push_str(token);
                    if !preview.missing.contains(token) {
                        preview.missing.push(*token);
                    }
                }
                rest = &rest[token.len()..];
                continue 'scan;
            }
        }
        let ch = rest.chars().next().expect("non-empty template tail");
        preview.text.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    preview
}

pub fn upload_tag_values(tags: &str) -> impl Iterator<Item = &str> {
    tags.split([',', '，', '\r', '\n'])
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateTab {
    Basic,
    Upload,
    Danmaku,
    Ffmpeg,
}

pub struct CreateForm {
    /// Cache both hits and misses. Reading recording sidecars is not a frame operation.
    pub upload_scene: Option<(String, u64, Option<UploadFileScene>)>,
    matched_cover: Option<(String, String)>,
    pub batch_sources: Vec<String>,
    pub video: String,
    pub subtitle: String,
    pub output: String,
    pub output_edited: bool,
    pub encode: EncodeOptions,
    pub danmaku: DanmakuOptions,
    pub subtitle_offset: f64,
    pub trim_enabled: bool,
    pub trim_start: f64,
    pub trim_duration: f64,
    pub fonts_dir: String,
    pub overwrite: bool,
    pub burn_hot_progress: bool,
    pub burn_hot_progress_interval: f64,
    pub burn_hot_progress_height: u32,
    pub burn_hot_progress_color: String,
    pub burn_hot_progress_fill_color: String,
    pub tab: CreateTab,
    pub presets: bililiveloom_core::flows::StepPresets,
    pub auto_upload: bool,
    pub upload_output: bool,
    pub preview_time: f64,
    pub preview_path: Option<String>,
    pub preview_bitmap: Option<Bitmap>,
    pub preview_error: Option<String>,
    /// The exact spec whose frame is currently decoded in `preview_bitmap`.
    pub preview_applied_spec: Option<PreviewSpec>,
    /// Spec sent to the in-flight preview worker, if any.
    pub preview_pending_spec: Option<PreviewSpec>,
}

impl CreateForm {
    pub fn new(settings: &Settings) -> Self {
        Self {
            upload_scene: None,
            matched_cover: None,
            batch_sources: Vec::new(),
            video: String::new(),
            subtitle: String::new(),
            output: String::new(),
            output_edited: false,
            encode: settings.default_encode.clone(),
            danmaku: settings.default_danmaku.clone(),
            subtitle_offset: 0.0,
            trim_enabled: false,
            trim_start: 0.0,
            trim_duration: 60.0,
            fonts_dir: String::new(),
            overwrite: false,
            burn_hot_progress: false,
            burn_hot_progress_interval: 10.0,
            burn_hot_progress_height: 60,
            burn_hot_progress_color: "#F9F5F3".into(),
            burn_hot_progress_fill_color: "#333333".into(),
            tab: CreateTab::Basic,
            presets: Default::default(),
            auto_upload: false,
            upload_output: false,
            preview_time: 5.0,
            preview_path: None,
            preview_bitmap: None,
            preview_error: None,
            preview_applied_spec: None,
            preview_pending_spec: None,
        }
    }

    pub fn preview_spec(&self) -> PreviewSpec {
        PreviewSpec {
            video: self.video.trim().to_string(),
            subtitle: self.subtitle.trim().to_string(),
            time_seconds: self.preview_time,
            subtitle_offset_seconds: self.subtitle_offset,
            danmaku: self.danmaku.clone(),
            fonts_dir: self.fonts_dir.trim().to_string(),
        }
    }

    pub fn sync_output(&mut self, backend: &Backend) {
        if self.output_edited {
            return;
        }
        let video = self.video.trim();
        let subtitle = self.subtitle.trim();
        if !video.is_empty() {
            // Video + subtitle burns; video alone is a plain transcode.
            let (suffix, ext) = if subtitle.is_empty() { ("-转码", "mp4") } else { ("-成片", "mp4") };
            self.output = backend.suggest_output(video, suffix, ext);
        } else if !subtitle.is_empty() && extension_lower(subtitle) == "xml" {
            self.output = backend.suggest_output(subtitle, "", "ass");
        } else {
            self.output.clear();
        }
    }

    pub fn clear_media(&mut self) {
        self.upload_scene = None;
        self.matched_cover = None;
        self.video.clear();
        self.subtitle.clear();
        self.output.clear();
        self.output_edited = false;
        self.trim_enabled = false;
        self.auto_upload = false;
        self.upload_output = false;
        // Hot-progress overlay state belongs to the current burn materials; the
        // reusable interval/size/colour settings stay in the form.
        self.burn_hot_progress = false;
        self.preview_path = None;
        self.preview_bitmap = None;
        self.preview_error = None;
        self.preview_applied_spec = None;
        self.preview_pending_spec = None;
    }

    pub fn burn_spec(&self) -> BurnSpec {
        BurnSpec {
            input: self.video.trim().to_string(),
            subtitle: self.subtitle.trim().to_string(),
            output: self.output.trim().to_string(),
            encode: self.encode.clone(),
            danmaku: self.danmaku.clone(),
            subtitle_offset_seconds: self.subtitle_offset,
            trim_start: if self.trim_enabled { self.trim_start.max(0.0) } else { 0.0 },
            trim_duration: if self.trim_enabled { Some(self.trim_duration) } else { None },
            fonts_dir: self.fonts_dir.trim().to_string(),
            overwrite: self.overwrite,
            hot_progress_overlay: if self.burn_hot_progress {
                Some(HotProgressOverlayOptions {
                    interval_seconds: self.burn_hot_progress_interval,
                    height: self.burn_hot_progress_height,
                    color: self.burn_hot_progress_color.trim().to_string(),
                    fill_color: self.burn_hot_progress_fill_color.trim().to_string(),
                })
            } else {
                None
            },
        }
    }

    pub fn transcode_spec(&self) -> TranscodeSpec {
        TranscodeSpec {
            input: self.video.trim().to_string(),
            output: self.output.trim().to_string(),
            encode: self.encode.clone(),
            trim_start: 0.0,
            trim_duration: None,
            overwrite: self.overwrite,
        }
    }

    pub fn danmaku_convert_spec(&self) -> DanmakuConvertSpec {
        DanmakuConvertSpec {
            input: self.subtitle.trim().to_string(),
            output: self.output.trim().to_string(),
            options: self.danmaku.clone(),
            overwrite: self.overwrite,
        }
    }

    /// Which workbench flow the current materials select. This is the single
    /// source of truth for the submit handler, summary text and validation.
    pub fn planned_flow(&self) -> Result<CreateFlow, String> {
        let video = self.video.trim();
        let subtitle = self.subtitle.trim();
        match (video.is_empty(), subtitle.is_empty()) {
            (true, true) => Err("请选择视频，或 XML 弹幕文件".into()),
            (false, false) => Ok(CreateFlow::Burn),
            (false, true) => Ok(CreateFlow::Transcode),
            (true, false) => {
                let ext = extension_lower(subtitle);
                if ext == "xml" {
                    Ok(CreateFlow::DanmakuConvert)
                } else if matches!(ext.as_str(), "ass" | "ssa" | "srt") {
                    Err("仅选择字幕不能单独处理：需要同时选择视频".into())
                } else {
                    Err("弹幕/字幕文件只支持 .xml、.ass、.ssa、.srt".into())
                }
            }
        }
    }

    pub fn validate_for_submit(&self) -> Result<CreateSubmission, String> {
        let flow = self.planned_flow()?;
        let spec = match flow {
            CreateFlow::Burn => TaskSpec::Burn(self.burn_spec()),
            CreateFlow::Transcode => TaskSpec::Transcode(self.transcode_spec()),
            CreateFlow::DanmakuConvert => TaskSpec::DanmakuConvert(self.danmaku_convert_spec()),
        };
        validate_spec(&spec)?;
        Ok(CreateSubmission { flow, spec })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CreateFlow {
    Burn,
    Transcode,
    DanmakuConvert,
}

impl CreateFlow {
    /// Customer-facing description of what pressing “启动！” will enqueue.
    pub fn label(self) -> &'static str {
        match self {
            CreateFlow::Burn => "视频 + 弹幕 → 压制并可选上传",
            CreateFlow::Transcode => "仅视频 → 转码",
            CreateFlow::DanmakuConvert => "仅 XML → 弹幕转换（不上传）",
        }
    }
}

#[derive(Debug)]
pub struct CreateSubmission {
    pub flow: CreateFlow,
    pub spec: TaskSpec,
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum ToolsTab {
    Transcode,
    Audio,
    Danmaku,
    HotProgress,
    Clip,
    Merge,
    Repair,
}

impl ToolsTab {
    pub fn accepts_batch(self) -> bool {
        matches!(self, Self::Transcode | Self::Repair | Self::Audio | Self::Danmaku | Self::HotProgress)
    }

    pub fn request_key(self, action: &str) -> String {
        format!("tools.{self:?}.{action}")
    }

    pub const ALL: [(ToolsTab, &'static str, &'static str); 7] = [
        (ToolsTab::Clip, "切片", "单段快切、多段导出和 LosslessCut 工程"),
        (ToolsTab::Transcode, "转码", "换编码、压体积或调整分辨率"),
        (ToolsTab::Merge, "视频合并", "按列表顺序拼接多段同参数视频"),
        (ToolsTab::Repair, "FLV修复", "用内嵌录播姬库或 mesio CLI --fix 修复损坏的 FLV"),
        (ToolsTab::Danmaku, "弹幕转换", "用 DanmakuFactory 把 B 站 XML 转成可编辑字幕"),
        (ToolsTab::Audio, "音频提取", "从视频中导出 MP3 / AAC / Opus / FLAC"),
        (ToolsTab::HotProgress, "高能进度", "按弹幕密度画透明 PNG 曲线，无需打开播放器"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(t, _, _)| *t == self).map(|(_, l, _)| *l).unwrap_or("转码")
    }
    pub fn hint(self) -> &'static str {
        Self::ALL.iter().find(|(t, _, _)| *t == self).map(|(_, _, h)| *h).unwrap_or("")
    }
}

pub struct ToolsForm {
    pub batch_inputs: Vec<String>,
    pub batch_report: Vec<crate::pages::media_batch::ReportRow>,
    pub preview_timestamp: f64,
    pub preview_frame: Option<(String, f64, Option<EncodeOptions>, cpui::Bitmap)>,
    pub preview_encoded: bool,
    pub tab: ToolsTab,
    pub input: String,
    pub output: String,
    pub output_edited: bool,
    pub overwrite: bool,
    pub repair_engine: RepairEngine,
    pub encode: EncodeOptions,
    pub audio_format: AudioFormat,
    pub audio_bitrate: Option<u32>,
    pub danmaku: DanmakuOptions,
    pub presets: bililiveloom_core::flows::StepPresets,
    pub clip_preset: Option<bililiveloom_core::flows::AppliedPreset<EncodeOptions>>,
    pub merge_preset: Option<bililiveloom_core::flows::AppliedPreset<EncodeOptions>>,
    pub trim_start: f64,
    pub trim_duration: Option<f64>,
    pub hot_width: u32,
    pub hot_height: u32,
    pub hot_interval: f64,
    pub hot_duration: f64,
    pub hot_color: String,
    pub hot_fill: String,
    pub clip_start: f64,
    pub clip_editor: crate::pages::tools::clip::Editor,
    pub clip_duration: f64,
    pub clip_use_duration: bool,
    pub clip_reencode: bool,
    pub clip_encode: EncodeOptions,
    pub merge_inputs: Vec<String>,
    pub merge_groups: Vec<Vec<String>>,
    pub merge_reencode: bool,
    pub merge_encode: EncodeOptions,
}

impl ToolsForm {
    pub fn new(settings: &Settings) -> Self {
        Self {
            batch_inputs: Vec::new(),
            batch_report: Vec::new(),
            preview_timestamp: 0.0,
            preview_frame: None,
            preview_encoded: false,
            tab: ToolsTab::Transcode,
            input: String::new(),
            output: String::new(),
            output_edited: false,
            overwrite: false,
            repair_engine: RepairEngine::default(),
            encode: settings.default_encode.clone(),
            audio_format: AudioFormat::Mp3,
            audio_bitrate: None,
            danmaku: settings.default_danmaku.clone(),
            presets: Default::default(),
            clip_preset: None,
            merge_preset: None,
            trim_start: 0.,
            trim_duration: None,
            hot_width: 1280,
            hot_height: 60,
            hot_interval: 30.0,
            hot_duration: 600.0,
            hot_color: "#F9F5F3".into(),
            hot_fill: "#333333".into(),
            clip_start: 0.0,
            clip_editor: Default::default(),
            clip_duration: 30.0,
            clip_use_duration: true,
            clip_reencode: false,
            clip_encode: EncodeOptions::default(),
            merge_inputs: Vec::new(),
            merge_groups: Vec::new(),
            merge_reencode: false,
            merge_encode: EncodeOptions::default(),
        }
    }

    /// Restore task-specific choices after a task's "reuse the same input"
    /// action reopened a tools tab. `DesktopApp::use_in_tools` resets the form
    /// (including the overwrite switch); the overwrite preference and, for FLV
    /// repair, the engine selected when the task was created are carried over
    /// so the reopened tool reproduces that task instead of silently falling
    /// back to defaults.
    pub fn apply_retool_defaults(&mut self, overwrite: bool, repair_engine: Option<RepairEngine>) {
        self.overwrite = overwrite;
        if let Some(engine) = repair_engine {
            self.repair_engine = engine;
        }
    }

    pub fn sync_output(&mut self, backend: &Backend) {
        if self.output_edited {
            return;
        }
        let input = if self.tab == ToolsTab::Merge {
            self.merge_inputs.first().map(String::as_str).unwrap_or("")
        } else {
            self.input.trim()
        };
        if input.is_empty() {
            return;
        }
        self.output = self.suggest_output(backend, input);
    }

    pub fn set_inputs(&mut self, backend: &Backend, mut inputs: Vec<String>) {
        if inputs.is_empty() {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        inputs.retain(|path| seen.insert(crate::pages::media_batch::path_key(path)));
        self.input = inputs[0].clone();
        self.batch_inputs = if inputs.len() > 1 { inputs } else { Vec::new() };
        self.output_edited = false;
        self.sync_output(backend);
    }

    pub fn suggest_output(&self, backend: &Backend, input: &str) -> String {
        let (suffix, ext): (&str, &str) = match self.tab {
            ToolsTab::Transcode => ("-转码", "mp4"),
            ToolsTab::Audio => ("-音频", self.audio_format.extension()),
            ToolsTab::Danmaku => ("", "ass"),
            ToolsTab::HotProgress => ("-高能进度", "png"),
            ToolsTab::Clip => ("-切片", "mp4"),
            ToolsTab::Merge => ("-合并", "mp4"),
            ToolsTab::Repair => ("-修复", "flv"),
        };
        backend.suggest_output(input, suffix, ext)
    }

    pub fn build(&self) -> Result<TaskSpec, String> {
        self.build_for_input(self.input.trim().into(), self.output.trim().into(), self.overwrite)
    }

    pub fn build_for_input(&self, input: String, output: String, overwrite: bool) -> Result<TaskSpec, String> {
        let spec = match self.tab {
            ToolsTab::Transcode => TaskSpec::Transcode(TranscodeSpec {
                input,
                output,
                encode: self.encode.clone(),
                trim_start: self.trim_start,
                trim_duration: self.trim_duration,
                overwrite,
            }),
            ToolsTab::Audio => TaskSpec::AudioExtract(AudioExtractSpec {
                input,
                output,
                format: self.audio_format,
                bitrate_kbps: if self.audio_format == AudioFormat::Flac { None } else { self.audio_bitrate },
                overwrite,
            }),
            ToolsTab::Danmaku => TaskSpec::DanmakuConvert(DanmakuConvertSpec {
                input,
                output,
                options: self.danmaku.clone(),
                overwrite,
            }),
            ToolsTab::HotProgress => TaskSpec::HotProgress(HotProgressSpec {
                input,
                output,
                width: self.hot_width,
                height: self.hot_height,
                interval_seconds: self.hot_interval,
                duration_seconds: self.hot_duration,
                color: self.hot_color.clone(),
                fill_color: self.hot_fill.clone(),
                overwrite,
            }),
            ToolsTab::Clip => TaskSpec::Clip(ClipSpec {
                input,
                output,
                start_seconds: self.clip_start,
                duration_seconds: if self.clip_use_duration { Some(self.clip_duration) } else { None },
                encode: if self.clip_reencode { Some(self.clip_encode.clone()) } else { None },
                overwrite,
            }),
            ToolsTab::Merge => TaskSpec::Merge(MergeSpec {
                inputs: self.merge_inputs.iter().map(|s| s.trim().to_string()).collect(),
                output,
                encode: if self.merge_reencode { Some(self.merge_encode.clone()) } else { None },
                overwrite,
            }),
            ToolsTab::Repair => TaskSpec::Repair(RepairSpec {
                input,
                output,
                overwrite,
                engine: self.repair_engine,
            }),
        };
        validate_spec(&spec)?;
        Ok(spec)
    }
}

pub struct AccountsForm {
    /// ASCII alias passed to biliup's named-account store. Kept in the UI
    /// draft until login launches; credentials are never handled here.
    pub new_name: String,
    pub validation_error: Option<String>,
}

impl AccountsForm {
    pub fn new(accounts: &[Account]) -> Self {
        Self {
            new_name: next_account_name(accounts),
            validation_error: None,
        }
    }
}

pub fn next_account_name(accounts: &[Account]) -> String {
    for index in 1..=999 {
        let candidate = if index == 1 {
            "main".to_string()
        } else {
            format!("account-{index}")
        };
        if !accounts.iter().any(|account| account.backend_key == candidate) {
            return candidate;
        }
    }
    "account".into()
}

fn upload_file_stem(file: &str) -> String {
    std::path::Path::new(file).file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| path_file_name(file))
}

#[cfg(test)]
#[test]
fn auto_cover_prefers_sidecar_and_leaves_ties_unselected() {
    let dir = std::env::temp_dir().join(format!("blll-cover-match-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p1 = dir.join("主播_2026-12-30_20-00-00_01.mp4");
    let sidecar = p1.with_extension("cover.jpg");
    let matching = p1.with_extension("png");
    let tied = p1.with_extension("webp");
    for path in [&p1, &matching, &tied] {
        std::fs::write(path, b"fixture").unwrap();
    }
    assert!(find_upload_cover(&p1.to_string_lossy()).is_none());
    std::fs::write(&sidecar, b"fixture").unwrap();
    assert_eq!(find_upload_cover(&p1.to_string_lossy()).as_deref(), sidecar.to_str());
    for path in [&p1, &matching, &tied, &sidecar] { std::fs::remove_file(path).unwrap(); }
    std::fs::remove_dir(dir).unwrap();
}

fn find_upload_cover(file: &str) -> Option<String> {
    let video = std::path::Path::new(file);
    let directory = video.parent().filter(|path| !path.as_os_str().is_empty())?;
    let stem = upload_file_stem(file).to_lowercase();
    let normalize = |value: &str| {
        let mut value = value.strip_suffix(".cover").unwrap_or(value);
        while let Some((head, tail)) = value.rsplit_once(['_', '-', ' ', '.']) {
            if !matches!(tail, "cover" | "copy" | "x264" | "x265" | "hevc" | "av1" | "h264" | "h265") {
                break;
            }
            value = head;
        }
        if let Some((head, tail)) = value.rsplit_once('_') {
            let part = tail.strip_prefix('p').unwrap_or(tail);
            if !part.is_empty() && part.len() <= 2 && part.bytes().all(|c| c.is_ascii_digit())
                && (tail.starts_with('p') || head.contains('_'))
            {
                value = head;
            }
        }
        value.split(|c: char| !c.is_alphanumeric()).filter(|token| !token.is_empty())
            .collect::<Vec<_>>().join(" ")
    };
    let normalized = normalize(&stem);
    let mut best = None;
    let mut rank = 0;
    let mut tied = false;
    for entry in std::fs::read_dir(directory).ok()?.flatten() {
        let path = entry.path();
        let Some(extension) = path.extension() else { continue };
        let extension = extension.to_string_lossy().to_ascii_lowercase();
        if !matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp") || !path.is_file() {
            continue;
        }
        let image = path.file_stem()?.to_string_lossy().to_lowercase();
        let score = if extension == "jpg" && image.strip_suffix(".cover") == Some(stem.as_str()) {
            3
        } else if image == stem {
            2
        } else if normalized.split_whitespace().count() >= 2 && normalize(&image) == normalized {
            1
        } else {
            0
        };
        if score > rank {
            best = Some(path.to_string_lossy().into_owned());
            rank = score;
            tied = false;
        } else if score != 0 && score == rank {
            tied = true;
        }
    }
    if tied { None } else { best }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PublishTab {
    Upload,
    Download,
    Sync,
    Subscribe,
}

impl PublishTab {
    pub const ALL: [(PublishTab, &'static str); 4] = [
        (PublishTab::Upload, "B站投稿"),
        (PublishTab::Download, "视频下载"),
        (PublishTab::Sync, "文件同步"),
        (PublishTab::Subscribe, "视频订阅"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(t, _)| *t == self).map(|(_, l)| *l).unwrap_or("发布中心")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UploadView {
    #[default]
    Edit,
    Records,
}

pub struct UploadPlan {
    pub spec: UploadSpec,
    pub parts: Vec<UploadPartPreview>,
}

impl UploadPlan {
    pub fn from_spec(spec: UploadSpec) -> Self {
        let parts = spec.files.iter().enumerate().map(|(i,file)| UploadPartPreview {
            index: i + 1 + spec.append_expected_parts.unwrap_or(0),
            file: file.clone(),
            name: path_file_name(file),
            scene: None,
            rendered_title: spec.part_titles.get(i).cloned().unwrap_or_else(|| upload_file_stem(file)),
            title_missing: Vec::new(),
        }).collect();
        Self { spec, parts }
    }
}

pub struct PublishForm {
    pub upload_view: UploadView,
    pub upload_status: crate::pages::publish::upload::Status,
    pub upload_record_task_filter: Option<String>,
    pub tab: PublishTab,
    pub upload_files: Vec<String>,
    pub upload_title: String,
    pub upload_part_title: String,
    pub upload_part_titles: std::collections::HashMap<String, String>,
    pub upload_selected_part: Option<String>,
    pub upload_desc: String,
    pub upload_tags: String,
    pub upload_tid: u32,
    pub upload_copyright: u8,
    pub upload_source: String,
    pub upload_cover: String,
    pub upload_cover_cleared: bool,
    matched_cover: Option<(String, String)>,
    pub upload_account: String,
    pub upload_submit: String,
    pub upload_submit_pref: usize,
    pub upload_dynamic: String,
    pub upload_line: String,
    pub upload_limit: u32,
    /// Optional local wall-clock schedule, e.g. "2026-12-27 20:00".
    pub upload_dtime: String,
    pub upload_no_reprint: bool,
    pub upload_only_self: bool,
    pub upload_dolby: bool,
    pub upload_hires: bool,
    /// Ask the platform not to stamp its automatic watermark (extra_fields).
    pub upload_no_watermark: bool,
    /// Post-upload plan (season/comment/pin/recycle), frozen into the queued
    /// upload specification and then into the submission record.
    pub upload_post: UploadPost,
    /// Cover design preset: 0 = 16:9, 1 = 4:3.
    pub cover_ratio: usize,
    /// Cover design preset: 0 = crop to fill, 1 = fit with padding.
    pub cover_fit: usize,
    pub upload_up_selection_reply: bool,
    pub upload_up_close_reply: bool,
    pub upload_up_close_danmu: bool,
    pub upload_template_id: String,
    pub upload_template_name: String,
    /// Keep rendered dates stable while the user previews, preflights or confirms a draft.
    upload_template_time: chrono::DateTime<chrono::Local>,
    pub upload_recording: Option<UploadRecordingContext>,
    /// Append current files as new parts to an existing video instead of
    /// creating a new submission.
    pub upload_append_mode: bool,
    pub upload_append_to: String,
    /// Last append-target lookup: `(account id, normalised target, result)`.
    /// Verified before appending; stale when account or target changes.
    pub remote_video: Option<(
        String,
        String,
        Result<bililiveloom_core::biliup::RemoteVideo, String>,
    )>,
    /// Last read-only "my submissions" list for the selected account.
    pub remote_videos: Option<(String, Result<Vec<bililiveloom_core::biliup::RemoteVideo>, String>)>,
    /// Target picked from `remote_videos` (BV id); selecting triggers a fresh
    /// ownership lookup before appending.
    pub remote_video_pick: String,
    /// Structured preflight outcome (summary + per-field precheck report).
    pub preflight: Option<bililiveloom_core::biliup::PreflightOutcome>,
    /// Last read-only category list query for the selected account.
    pub upload_categories: Option<(
        String,
        Result<Vec<bililiveloom_core::biliup::RemoteCategory>, String>,
    )>,
    /// Last read-only recommended-tags query.
    pub upload_tag_suggestions: Option<Result<Vec<String>, String>>,
    /// Spec of the currently in-flight read-only preflight; used to discard
    /// stale failures as well as stale successes after the draft changes.
    pub preflight_spec: Option<UploadSpec>,
    pub download_url: String,
    pub download_dir: String,
    pub download_account: String,
    pub download_quality: usize,
    pub download_all_pages: bool,
    /// 0 video, 1 audio, 2 cover, 3 subtitles.
    pub download_mode: usize,
    pub download_pages: String,
    pub download_subtitle_lang: String,
    pub sub_url: String,
    pub sub_include_existing: bool,
    pub sub_quality: usize,
    pub sub_dir: String,
    pub sub_account: String,
    /// Inline editor for an existing subscription (quality may change without
    /// re-establishing its seen baseline).
    pub sub_edit_id: Option<String>,
    pub sub_edit_quality: usize,
    pub sub_edit_dir: String,
    pub sub_edit_account: String,
    pub sub_edit_error: Option<String>,
    pub sync_sources: Vec<String>,
    pub sync_editor: Option<SyncEditor>,
    pub flow_sync_editor: Option<(String, SyncEditor)>,
    pub sync_delete: Option<(String, String)>,
    pub sync_preset_id: String,
    pub sync_preset: Option<SynchronizerPreset>,
    pub sync_preview: Option<SyncPlan>,
    pub webdav_preview: Option<Vec<bililiveloom_core::webdav::RemoteFile>>,
}

#[derive(Default)]
pub struct SyncEditor {
    pub id: Option<String>,
    pub name: String,
    pub directory: String,
    pub webdav: bool,
    pub base_url: String,
    pub username: String,
    pub password: String,
    pub remote_dir: String,
    pub overwrite: bool,
    pub credential_id: Option<String>,
    pub recursive: bool,
    pub conflict: SyncConflict,
    pub error: Option<String>,
}

pub const DOWNLOAD_QUALITIES: [&str; 6] = ["best", "4k", "1080p", "720p", "480p", "audio"];
pub const DOWNLOAD_QUALITY_LABELS: [&str; 6] = [
    "最佳可用清晰度",
    "4K（需要登录/大会员）",
    "1080P（需要登录）",
    "720P",
    "480P",
    "仅音频",
];

pub const SUB_QUALITIES: [(&str, &str); 6] = [
    ("best", "最佳可用清晰度"),
    ("4k", "4K（需要登录/大会员）"),
    ("1080p", "1080P（需要登录）"),
    ("720p", "720P"),
    ("480p", "480P"),
    ("360p", "360P"),
];

impl PublishForm {
    pub fn new(settings: &Settings) -> Self {
        let submit_pref = if settings.default_upload.submit == "web" { 1 } else { 0 };
        Self {
            tab: PublishTab::Upload,
            upload_view: UploadView::Edit,
            upload_status: Default::default(),
            upload_record_task_filter: None,
            upload_files: Vec::new(),
            upload_title: String::new(),
            upload_part_title: String::new(),
            upload_part_titles: Default::default(),
            upload_selected_part: None,
            upload_desc: String::new(),
            upload_tags: settings.default_upload.tags.clone(),
            upload_tid: settings.default_upload.tid,
            upload_copyright: settings.default_upload.copyright,
            upload_source: settings.default_upload.source.clone(),
            upload_cover: String::new(),
            upload_cover_cleared: false,
            matched_cover: None,
            upload_account: settings.biliup_account.clone(),
            upload_submit: submit_pref_label(submit_pref).into(),
            upload_submit_pref: submit_pref,
            upload_dynamic: String::new(),
            upload_line: String::new(),
            upload_limit: 3,
            upload_dtime: String::new(),
            upload_no_reprint: false,
            upload_only_self: false,
            upload_dolby: false,
            upload_hires: false,
            upload_no_watermark: false,
            upload_post: UploadPost::default(),
            cover_ratio: 0,
            cover_fit: 0,
            upload_up_selection_reply: false,
            upload_up_close_reply: false,
            upload_up_close_danmu: false,
            upload_template_id: String::new(),
            upload_template_name: String::new(),
            upload_template_time: chrono::Local::now(),
            upload_recording: None,
            upload_append_mode: false,
            upload_append_to: String::new(),
            remote_video: None,
            remote_videos: None,
            remote_video_pick: String::new(),
            preflight: None,
            upload_categories: None,
            upload_tag_suggestions: None,
            preflight_spec: None,
            download_url: String::new(),
            download_dir: settings.downloads_dir.clone(),
            download_account: settings.biliup_account.clone(),
            download_quality: 0,
            download_all_pages: false,
            download_mode: 0,
            download_pages: String::new(),
            download_subtitle_lang: String::new(),
            sub_url: String::new(),
            sub_include_existing: false,
            sub_quality: 0,
            sub_dir: settings.downloads_dir.clone(),
            sub_account: settings.biliup_account.clone(),
            sub_edit_id: None,
            sub_edit_quality: 0,
            sub_edit_dir: String::new(),
            sub_edit_account: String::new(),
            sub_edit_error: None,
            sync_sources: Vec::new(),
            sync_editor: None,
            flow_sync_editor: None,
            sync_delete: None,
            sync_preset_id: String::new(),
            sync_preset: None,
            sync_preview: None,
            webdav_preview: None,
        }
    }

    fn first_upload_file(&self) -> Option<&str> {
        self.upload_files.iter().map(|file| file.trim()).find(|file| !file.is_empty())
    }

    /// A file with a known scene never borrows a different session's cover.
    pub fn recording_cover(&self) -> Option<&str> {
        let file = self.first_upload_file()?;
        let context = self.upload_recording.as_ref()?;
        if let Some(scene) = context.file_scenes.get(file) {
            return scene.cover.as_deref().filter(|s| !s.trim().is_empty());
        }
        if context.files_with_danmaku.contains_key(file) {
            return context.cover.as_deref();
        }
        None
    }

    pub(crate) fn swap_workbench_cover_cache(&mut self, create: &mut CreateForm) {
        std::mem::swap(&mut self.matched_cover, &mut create.matched_cover);
    }

    pub fn refresh_upload_cover(&mut self) {
        let Some(first) = self.first_upload_file() else {
            self.matched_cover = None;
            return;
        };
        if self.matched_cover.as_ref().is_some_and(|(file, _)| file == first) {
            return;
        }
        self.matched_cover = Some((first.to_owned(), find_upload_cover(first).unwrap_or_default()));
    }

    pub fn effective_upload_cover(&self) -> &str {
        let manual = self.upload_cover.trim();
        if !manual.is_empty() {
            return manual;
        }
        if self.upload_cover_cleared {
            return "";
        }
        if self.upload_recording.as_ref().is_some_and(|context| context.use_cover) {
            if let Some(cover) = self.recording_cover() {
                return cover;
            }
        } else if self.recording_cover().is_some() {
            return "";
        }
        self.matched_cover.as_ref()
            .filter(|(file, _)| self.first_upload_file() == Some(file.as_str()))
            .map(|(_, cover)| cover.as_str()).unwrap_or_default()
    }

    fn part_preview(&self, file: &str, index: usize) -> UploadTextPreview {
        let template = self.upload_part_titles.get(file).map(String::as_str)
            .filter(|text| !text.trim().is_empty()).unwrap_or(&self.upload_part_title);
        if self.upload_append_mode || template.trim().is_empty() {
            return UploadTextPreview { text: upload_file_stem(file), missing: Vec::new() };
        }
        self.preview_upload_file_text(template, Some(file), index)
    }

    pub fn part_title(&self, file: &str, index: usize) -> String {
        self.part_preview(file, index).text.trim().to_owned()
    }

    pub fn upload_part_offset(&self) -> usize {
        if !self.upload_append_mode {
            return 0;
        }
        self.remote_video.as_ref()
            .filter(|(account, target, _)| account == &self.upload_account && target == self.upload_append_to.trim())
            .and_then(|(_, _, result)| result.as_ref().ok())
            .map_or(0, |video| (video.part_count as usize).max(video.parts.len()))
    }

    pub fn validate_part_titles(&self) -> Result<(), String> {
        if !self.upload_append_mode { return Ok(()); }
        let offset = self.upload_part_offset();
        for (index, file) in self.upload_files.iter().enumerate() {
            if self.part_title(file, index + 1 + offset) != upload_file_stem(file) {
                return Err("当前投稿通道只支持使用文件名作为分 P 标题。请清除自定义标题后提交。".into());
            }
        }
        Ok(())
    }

    pub fn preview_upload_text(&self, template: &str) -> UploadTextPreview {
        self.preview_upload_file_text(template, self.first_upload_file(), 1)
    }

    /// Resolve the scene/time/danmaku metadata for one file: a per-file scene
    /// override wins, otherwise the batch recording context (for files that
    /// belong to it) applies. Unmatched files have no recording variables.
    pub fn upload_scene_for_file(&self, file: &str) -> Option<UploadSceneView> {
        let file = file.trim();
        let context = self.upload_recording.as_ref()?;
        if let Some(scene) = context.file_scenes.get(file) {
            let has_danmaku = scene
                .has_danmaku
                .or_else(|| context.files_with_danmaku.get(file).copied());
            return Some(UploadSceneView {
                title: scene.title.clone(),
                user: scene.user.clone(),
                room_id: (scene.room_id > 0).then_some(scene.room_id),
                started_at: scene.started_at,
                has_danmaku,
            });
        }
        let has_danmaku = context.files_with_danmaku.get(file).copied()?;
        Some(UploadSceneView {
            title: context.title.clone(),
            user: context.user.clone(),
            room_id: (context.room_id > 0).then_some(context.room_id),
            started_at: context.started_at,
            has_danmaku: Some(has_danmaku),
        })
    }

    fn preview_upload_file_text(&self, template: &str, file: Option<&str>, index: usize) -> UploadTextPreview {
        let path = file.map(|file| (Path::new(file), index));
        let resolved = file.and_then(|file| self.upload_scene_for_file(file));
        let vars = if let Some(scene) = resolved.as_ref() {
            UploadTemplateVariables {
                file: path,
                time: scene.started_at.with_timezone(&chrono::Local),
                title: &scene.title,
                user: &scene.user,
                room_id: scene.room_id,
                has_danmaku: scene.has_danmaku,
            }
        } else {
            UploadTemplateVariables {
                file: path,
                time: self.upload_template_time,
                title: "",
                user: "",
                room_id: None,
                has_danmaku: None,
            }
        };
        render_upload_template_vars(template, vars)
    }

    pub fn upload_plan(&self) -> UploadPlan {
        let append_mode = self.upload_append_mode;
        let files: Vec<_> = self.upload_files.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        let mut missing = Vec::with_capacity(files.len());
        let titles: Vec<_> = files.iter().enumerate().map(|(i,file)| {
            let part = self.part_preview(file, i + 1);
            missing.push(part.missing);
            part.text.trim().to_owned()
        }).collect();
        let customized = files.iter().zip(&titles).any(|(file, title)| upload_file_stem(file) != *title);
        let spec = UploadSpec {
            append_expected_parts: append_mode.then(|| self.upload_part_offset()).filter(|count| *count > 0),
            part_titles: if customized { titles } else { Vec::new() },
            files,
            title: if append_mode { String::new() } else { self.preview_upload_text(&self.upload_title).text.trim().to_string() },
            desc: if append_mode { String::new() } else { self.preview_upload_text(&self.upload_desc).text },
            tags: if append_mode { String::new() } else { upload_tag_values(&self.preview_upload_text(&self.upload_tags).text)
                .collect::<Vec<_>>().join(",") },
            tid: self.upload_tid,
            copyright: self.upload_copyright,
            source: self.upload_source.trim().to_string(),
            cover: if append_mode { String::new() } else { self.effective_upload_cover().to_string() },
            account_id: self.upload_account.trim().to_string(),
            account: String::new(),
            submit: submit_pref_label(self.upload_submit_pref).into(),
            dynamic: if append_mode { String::new() } else { self.preview_upload_text(&self.upload_dynamic).text.trim().to_owned() },
            no_reprint: !append_mode && self.upload_no_reprint && self.upload_copyright == 1,
            only_self: !append_mode && self.upload_only_self,
            dolby: !append_mode && self.upload_dolby,
            hires: !append_mode && self.upload_hires,
            no_watermark: !append_mode && self.upload_no_watermark,
            post: if append_mode { UploadPost::default() } else { self.upload_post.clone() },
            up_selection_reply: !append_mode && self.upload_up_selection_reply,
            up_close_reply: !append_mode && self.upload_up_close_reply,
            up_close_danmu: !append_mode && self.upload_up_close_danmu,
            dtime: if append_mode { 0 } else { self.parse_upload_dtime_or_sentinel() },
            append_to: if append_mode { self.upload_append_to.trim().to_string() } else { String::new() },
            append_only: append_mode,
            line: self.upload_line.trim().to_string(),
            limit: self.upload_limit,
        };
        let mut plan = UploadPlan::from_spec(spec);
        for (part,missing) in plan.parts.iter_mut().zip(missing) {
            part.title_missing = missing;
            part.scene = self.upload_scene_for_file(&part.file);
        }
        plan
    }

    pub fn upload_spec(&self) -> UploadSpec {
        self.upload_plan().spec
    }

    /// Append-mode ownership gate: a target may only be appended when the
    /// current account+target lookup succeeded and the returned owner UID
    /// matches the selected account's UID.
    pub fn remote_video_verified(
        &self,
        account_uid: Option<u64>,
    ) -> Result<&bililiveloom_core::biliup::RemoteVideo, String> {
        let account_id = self.upload_account.trim();
        let target = self.upload_append_to.trim();
        if target.is_empty() {
            return Err("请先填写目标稿件 BV / av 号".into());
        }
        let Some((checked_account, checked_target, result)) = &self.remote_video else {
            return Err("追加前请先点击“核对目标稿件”".into());
        };
        if checked_account != account_id || checked_target != target {
            return Err("账户或目标稿件在选择核对后已变更，请重新核对".into());
        }
        let video = result.as_ref().map_err(Clone::clone)?;
        bililiveloom_core::biliup::verify_remote_ownership(video, account_uid)?;
        Ok(video)
    }

    pub fn validate_upload_variables(&self, plan: &UploadPlan) -> Result<(), String> {
        if plan.spec.append_only {
            return Ok(());
        }
        for part in &plan.parts {
            if !part.title_missing.is_empty() {
                return Err(format!("P{} 标题缺少变量值：{}", part.index, part.title_missing.join("、")));
            }
        }
        for (label, text) in [
            ("标题", &self.upload_title),
            ("简介", &self.upload_desc),
            ("标签", &self.upload_tags),
            ("空间动态", &self.upload_dynamic),
        ] {
            let preview = self.preview_upload_text(text);
            if !preview.missing.is_empty() {
                return Err(format!("{label}缺少变量值：{}", preview.missing.join("、")));
            }
        }
        Ok(())
    }

    pub fn validated_upload(&self, require_video_files: bool) -> Result<UploadSpec, String> {
        self.validate_part_titles()?;
        let plan = self.upload_plan();
        self.validate_upload_variables(&plan)?;
        let spec = plan.spec;
        validate_spec(&TaskSpec::Upload(spec.clone()))?;
        if let Some(issue) = upload_source_issues(&spec, require_video_files).into_iter().next() {
            return Err(issue);
        }
        Ok(spec)
    }

    pub fn upload_template(&self) -> UploadTemplate {
        UploadTemplate {
            name: self.upload_template_name.trim().to_string(),
            title: self.upload_title.trim().to_string(),
            part_title: self.upload_part_title.trim().to_string(),
            desc: self.upload_desc.clone(),
            tags: self.upload_tags.trim().to_string(),
            tid: self.upload_tid,
            copyright: self.upload_copyright,
            source: self.upload_source.trim().to_string(),
            submit: submit_pref_label(self.upload_submit_pref).to_string(),
            dynamic: self.upload_dynamic.trim().to_string(),
            no_reprint: self.upload_no_reprint && self.upload_copyright == 1,
            only_self: self.upload_only_self,
            dolby: self.upload_dolby,
            hires: self.upload_hires,
            no_watermark: self.upload_no_watermark,
            cover_ratio: self.cover_ratio.min(1) as u8,
            cover_fit: self.cover_fit.min(1) as u8,
            up_selection_reply: self.upload_up_selection_reply,
            up_close_reply: self.upload_up_close_reply,
            up_close_danmu: self.upload_up_close_danmu,
            line: self.upload_line.trim().to_string(),
            limit: self.upload_limit,
            ..UploadTemplate::default()
        }
    }

    /// Parsed local schedule (0 = immediate). Invalid text becomes a negative
    /// sentinel in `UploadSpec` so `validate_spec` blocks instead of silently
    /// publishing immediately.
    pub fn upload_schedule_preview(&self) -> Result<i64, String> {
        bililiveloom_core::biliup::parse_upload_dtime(&self.upload_dtime)
    }

    fn parse_upload_dtime_or_sentinel(&self) -> i64 {
        self.upload_schedule_preview().unwrap_or(-1)
    }

    pub fn apply_upload_template(&mut self, template: &UploadTemplate) {
        self.upload_template_time = chrono::Local::now();
        self.upload_title = template.title.clone();
        self.upload_part_title = template.part_title.clone();
        self.upload_desc = template.desc.clone();
        self.upload_tags = template.tags.clone();
        self.upload_tid = template.tid;
        self.upload_copyright = template.copyright;
        self.upload_source = template.source.clone();
        self.upload_submit = template.submit.clone();
        self.upload_submit_pref = if template.submit == "web" { 1 } else { 0 };
        self.upload_dynamic = template.dynamic.clone();
        self.upload_no_reprint = template.no_reprint && template.copyright == 1;
        self.upload_only_self = template.only_self;
        self.upload_dolby = template.dolby;
        self.upload_hires = template.hires;
        self.upload_no_watermark = template.no_watermark;
        self.cover_ratio = usize::from(template.cover_ratio.min(1));
        self.cover_fit = usize::from(template.cover_fit.min(1));
        self.upload_up_selection_reply = template.up_selection_reply;
        self.upload_up_close_reply = template.up_close_reply;
        self.upload_up_close_danmu = template.up_close_danmu;
        self.upload_line = template.line.clone();
        self.upload_limit = if (1..=16).contains(&template.limit) { template.limit } else { 3 };
        self.preflight = None;
    }

    pub fn begin_subscription_edit(&mut self, sub: &Subscription) {
        self.sub_edit_id = Some(sub.id.clone());
        self.sub_edit_quality = if sub.quality == "audio" {
            SUB_QUALITIES.len()
        } else {
            SUB_QUALITIES.iter().position(|(q, _)| *q == sub.quality.as_str()).unwrap_or(0)
        };
        self.sub_edit_dir = sub.download_dir.clone();
        self.sub_edit_account = if sub.account_id.is_empty() {
            sub.account.clone()
        } else if sub.account_id == ANONYMOUS_ACCOUNT_ID {
            String::new()
        } else {
            sub.account_id.clone()
        };
        self.sub_edit_error = None;
    }

    pub fn cancel_subscription_edit(&mut self) {
        self.sub_edit_id = None;
        self.sub_edit_error = None;
        self.sub_edit_account.clear();
    }

    pub fn sub_edit_quality_value(&self) -> &'static str {
        if self.sub_edit_quality == SUB_QUALITIES.len() {
            "audio"
        } else {
            SUB_QUALITIES.get(self.sub_edit_quality).map(|(q, _)| *q).unwrap_or("best")
        }
    }

    /// Whether the inline subscription editor differs from the saved
    /// subscription values (used for the unsaved badge and discard prompts).
    pub fn sub_edit_dirty_for(&self, sub: &Subscription) -> bool {
        let saved_index = if sub.quality == "audio" {
            SUB_QUALITIES.len()
        } else {
            SUB_QUALITIES.iter().position(|(q, _)| *q == sub.quality.as_str()).unwrap_or(0)
        };
        self.sub_edit_quality != saved_index
            || self.sub_edit_dir.trim() != sub.download_dir.trim()
            || self.sub_edit_account.trim()
                != if sub.account_id.is_empty() {
                    sub.account.trim()
                } else if sub.account_id == ANONYMOUS_ACCOUNT_ID {
                    ""
                } else {
                    sub.account_id.trim()
                }
    }

    pub fn download_spec(&self) -> DownloadSpec {
        let is_video = self.download_mode == 0;
        let is_subtitle = self.download_mode == 3;
        DownloadSpec {
            url: self.download_url.trim().to_string(),
            output_dir: self.download_dir.trim().to_string(),
            account_id: if self.download_account.trim().is_empty() {
                ANONYMOUS_ACCOUNT_ID.into()
            } else {
                self.download_account.trim().to_string()
            },
            account: String::new(),
            quality: if is_video {
                DOWNLOAD_QUALITIES.get(self.download_quality).copied().unwrap_or("best").to_string()
            } else if self.download_mode == 1 {
                "audio".into()
            } else {
                "best".into()
            },
            all_pages: is_video && self.download_all_pages && self.download_pages.trim().is_empty(),
            audio_only: self.download_mode == 1,
            cover_only: self.download_mode == 2,
            subtitle_only: self.download_mode == 3,
            subtitle_lang: if is_subtitle { self.download_subtitle_lang.trim().to_string() } else { String::new() },
            pages: if is_video || is_subtitle { self.download_pages.trim().to_string() } else { String::new() },
        }
    }

    pub fn download_batch(&self) -> Vec<(usize, Result<DownloadSpec, String>)> {
        bililiveloom_core::download_batch::download_batch_rows(&self.download_spec())
    }

    pub fn sub_quality(&self) -> &'static str {
        SUB_QUALITIES.get(self.sub_quality).map(|(q, _)| *q).unwrap_or("best")
    }

    pub fn sync_task(&self) -> Result<TaskSpec, String> {
        self.sync_preset.as_ref().filter(|p| p.id == self.sync_preset_id && !p.id.is_empty())
            .ok_or("请选择同步器")?.task(self.sync_sources.clone())
    }

    pub fn check_sync_target<'a>(
        selected: &SynchronizerPreset, presets: &'a [SynchronizerPreset],
    ) -> Result<&'a SynchronizerPreset, String> {
        let current = presets.iter().find(|p| !p.id.is_empty() && p.id == selected.id)
            .ok_or("同步器已失效，请重新选择同步器")?;
        if current.target != selected.target {
            return Err("同步器配置已变化，请确认新目标".into());
        }
        Ok(current)
    }

    pub fn recheck_synchronizer<'a>(&mut self, presets: &'a [SynchronizerPreset]) -> Result<&'a SynchronizerPreset, String> {
        let current = match &self.sync_preset {
            Some(p) if p.id == self.sync_preset_id => Self::check_sync_target(p, presets),
            _ if self.sync_preset_id.is_empty() => Err("请选择同步器".into()),
            _ if presets.iter().any(|p| p.id == self.sync_preset_id) =>
                Err("同步器配置已变化，请确认新目标".into()),
            _ => Err("同步器已失效，请重新选择同步器".into()),
        };
        match current {
            Ok(preset) => {
                if self.sync_preset.as_ref() != Some(preset) {
                    self.sync_preset = Some(preset.clone());
                }
                Ok(preset)
            }
            Err(error) => {
                self.sync_preset = None;
                self.clear_sync_preview();
                Err(error)
            }
        }
    }

    pub fn checked_sync_task(&mut self, presets: &[SynchronizerPreset]) -> Result<(SynchronizerPreset, TaskSpec), String> {
        let preset = self.recheck_synchronizer(presets)?;
        let spec = self.sync_task()?;
        validate_spec(&spec)?;
        Ok((preset.clone(), spec))
    }

    pub fn select_synchronizer(&mut self, preset: &SynchronizerPreset) {
        self.sync_preset_id = preset.id.clone();
        self.sync_preset = Some(preset.clone());
        self.clear_sync_preview();
    }

    pub fn clear_sync_preview(&mut self) {
        self.sync_preview = None;
        self.webdav_preview = None;
    }

    pub fn add_sync_sources(&mut self, paths: impl IntoIterator<Item = std::path::PathBuf>) {
        let mut paths = paths.into_iter().peekable();
        if paths.peek().is_none() {
            return;
        }
        let mut keys: std::collections::HashSet<_> = self.sync_sources.iter()
            .map(|path| crate::pages::media_batch::path_key(path)).collect();
        for path in paths {
            let path = path.to_string_lossy().into_owned();
            if keys.insert(crate::pages::media_batch::path_key(&path)) {
                self.sync_sources.push(path);
                self.clear_sync_preview();
            }
        }
    }
}

fn submit_pref_label(pref: usize) -> &'static str {
    if pref == 1 { "web" } else { "app" }
}

/// Human-readable problems that make an upload draft un-submittable before any
/// network work: missing/empty videos or an unreadable cover image.
pub fn upload_source_issues(spec: &UploadSpec, require_video_files: bool) -> Vec<String> {
    let mut issues = Vec::new();
    for file in spec.files.iter().filter(|_| require_video_files) {
        if file.trim().is_empty() {
            continue;
        }
        match std::fs::metadata(file) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {}
            Ok(meta) if meta.is_file() => issues.push(format!("文件为空（0 字节）：{}", path_file_name(file))),
            Ok(_) => issues.push(format!("不是文件：{}", path_file_name(file))),
            Err(_) => issues.push(format!("找不到文件：{}", path_file_name(file))),
        }
    }
    if !spec.cover.trim().is_empty() {
        match std::fs::metadata(spec.cover.trim()) {
            Ok(meta) if meta.is_file() && meta.len() > 0 => {}
            _ => issues.push(format!("封面图片不可读取：{}", path_file_name(&spec.cover))),
        }
    }
    issues
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LiveTab {
    Rooms,
    History,
    Attempts,
}

pub struct LiveForm {
    pub history_selected: std::collections::HashSet<String>,
    pub relocate_history_id: Option<String>,
    pub tab: LiveTab,
    pub add_room_input: String,
    pub auto_record: bool,
    pub selected_session: Option<String>,
    pub history_date: Option<chrono::NaiveDate>,
    /// Room card wall filters (房间号/账号、录制状态、直播状态).
    pub search: String,
    pub record_filter: usize,
    pub live_filter: usize,
    pub add_open: bool,
    pub add_request_seq: u64,
    pub add_pending_request: Option<u64>,
    pub add_results: Vec<bililiveloom_core::backend::RoomAddResult>,
    pub add_results_auto_record: bool,
    /// Room whose per-field overrides are being edited in the config sheet.
    pub room_config_id: Option<u32>,
    pub room_overrides: RoomOverrides,
    pub room_config_error: Option<String>,
    pub covers: crate::covers::RoomCovers,
    pub avatars: crate::covers::RoomCovers,
    /// Rooms page: `None` = all groups, `Some("")` = ungrouped, `Some(name)` =
    /// that group. View mode, pins, groups and manual order live in the
    /// persisted `room-prefs.json`.
    pub room_group_filter: Option<String>,
    pub new_group_open: bool,
    pub new_group_name: String,
    /// Batch operation mode on the rooms page.
    pub batch_mode: bool,
    pub batch_selection: std::collections::BTreeSet<u32>,
    pub batch_config_open: bool,
    pub room_editor: crate::pages::live::RoomEditor,
    pub room_detail: Option<u32>,
    pub show_rate: bool,
    pub show_size: bool,
    pub metrics: std::collections::HashMap<u32, (u64, Option<f64>)>,
    pub metrics_at: Option<std::time::Instant>,
}

impl LiveForm {
    pub fn new() -> Self {
        Self {
            history_selected: Default::default(),
            relocate_history_id: None,
            tab: LiveTab::Rooms,
            add_room_input: String::new(),
            auto_record: true,
            selected_session: None,
            history_date: None,
            search: String::new(),
            record_filter: 0,
            live_filter: 0,
            add_open: false,
            add_request_seq: 0,
            add_pending_request: None,
            add_results: Vec::new(),
            add_results_auto_record: true,
            room_config_id: None,
            room_overrides: RoomOverrides::default(),
            room_config_error: None,
            covers: Default::default(),
            avatars: crate::covers::RoomCovers::profiles(),
            room_group_filter: None,
            new_group_open: false,
            new_group_name: String::new(),
            batch_mode: false,
            batch_selection: std::collections::BTreeSet::new(),
            batch_config_open: false,
            room_editor: Default::default(),
            room_detail: None,
            show_rate: true,
            show_size: true,
            metrics: Default::default(),
            metrics_at: None,
        }
    }

    pub fn cover_bitmap(&self, room_id: u32) -> Option<&Bitmap> {
        self.covers.bitmap(room_id)
    }

    // Used by screenshot fixtures, which supply their own bitmaps.
    #[allow(dead_code)]
    pub fn set_cover(&mut self, room_id: u32, url: String, bitmap: Option<Bitmap>) {
        self.covers.complete(url.clone(), self.covers.request_version().0, bitmap);
        self.covers.needs_request(room_id, &url);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Appearance,
    Performance,
    Recorder,
    Tools,
    Webhook,
    Notifications,
    Backup,
}

pub struct SettingsForm {
    pub tab: SettingsTab,
    pub recorder_tab: usize,
    pub(crate) queue_total: crate::pages::settings::QueueTotalEditor,
    pub(crate) last_space_threshold_gib: u32,
    pub(crate) notify_tasks_open: bool,
    pub(crate) notify_channels_open: bool,
    pub draft: Settings,
    pub(crate) save: crate::pages::settings::save::AutoSave,
    pub backup_message: String,
    pub autostart_enabled: bool,
    pub autostart_notice: Option<String>,
    /// Ephemeral "add notification channel" composer (not persisted).
    pub notify_new_kind: NotificationChannelKind,
    pub notify_new_name: String,
    pub notify_new_url: String,
    pub notify_new_token: String,
    pub notify_new_target: String,
    pub notify_new_username: String,
}

impl SettingsForm {
    pub fn new(settings: &Settings) -> Self {
        Self {
            tab: SettingsTab::General,
            recorder_tab: 0,
            queue_total: Default::default(),
            last_space_threshold_gib: 5,
            notify_tasks_open: false,
            notify_channels_open: false,
            draft: settings.clone(),
            save: crate::pages::settings::save::AutoSave::new(settings),
            backup_message: String::new(),
            autostart_enabled: false,
            autostart_notice: None,
            notify_new_kind: NotificationChannelKind::Webhook,
            notify_new_name: String::new(),
            notify_new_url: String::new(),
            notify_new_token: String::new(),
            notify_new_target: String::new(),
            notify_new_username: String::new(),
        }
    }
    pub fn load(&mut self, settings: &Settings) {
        self.draft = settings.clone();
        self.queue_total = Default::default();
        self.last_space_threshold_gib = 5;
        self.save = crate::pages::settings::save::AutoSave::new(settings);
        self.backup_message.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TaskGroup {
    All,
    Active,
    Finished,
    Queued,
    Running,
    Succeeded,
    Failed,
}

impl TaskGroup {
    pub fn matches(self, status: TaskStatus) -> bool {
        match self {
            Self::All => true,
            Self::Active => !status.is_terminal(),
            Self::Finished => status.is_terminal(),
            Self::Queued => status == TaskStatus::Queued,
            Self::Running => status == TaskStatus::Running,
            Self::Succeeded => status == TaskStatus::Succeeded,
            Self::Failed => status == TaskStatus::Failed,
        }
    }
}

#[derive(Clone, Copy)]
pub enum TaskBatchOp { Cancel, Retry, Remove }

pub struct TasksForm {
    pub compact_details: bool,
    pub source_filter: usize,
    pub marked: std::collections::HashSet<String>,
    pub batch: Option<(TaskBatchOp, Vec<String>)>,
    pub group: TaskGroup,
    pub kind_filter: Option<TaskKind>,
    pub search: String,
    pub selected_id: Option<String>,
}

impl TasksForm {
    pub fn new() -> Self {
        Self {
            source_filter: 0,
            compact_details: false,
            marked: Default::default(),
            batch: None,
            group: TaskGroup::All,
            kind_filter: None,
            search: String::new(),
            selected_id: None,
        }
    }
}

#[derive(Default)]
pub struct RecoveryForm {
    pub entries: Option<Vec<TrashEntry>>,
    pub error: Option<String>,
}

pub fn path_file_name(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string())
}

#[cfg(test)]
mod upload_template_tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn upload_template_vars_render_first_file_and_local_dates_once() {
        let now = chrono::Local.with_ymd_and_hms(2024, 1, 24, 8, 5, 6).single().expect("unambiguous local time");
        let file = Path::new("C:/rec/录播 {{now}}.mp4");
        let local_vars = |file| UploadTemplateVariables {
            file,
            time: now,
            title: "",
            user: "",
            room_id: None,
            has_danmaku: None,
        };
        let out = render_upload_template_vars("【{{stem}}】{{filename}}-{{now}} | {{yyyy}}-{{MM}}-{{dd}} {{HH}}:{{mm}}:{{ss}} | {{user}} {{unknown}}", local_vars(Some((file, 1))));
        let expected = format!(
            "【录播 {{{{now}}}}】录播 {{{{now}}}}.mp4-{} | {}-{}-{} {}:{}:{} | {{{{user}}}} {{{{unknown}}}}",
            now.format("%Y.%m.%d"), now.format("%Y"), now.format("%m"), now.format("%d"), now.format("%H"), now.format("%M"), now.format("%S")
        );
        assert_eq!(out.text, expected, "unknown room/live tokens stay literal and replacement values are not re-expanded");
        assert_eq!(out.missing, vec!["{{user}}"]);
        // No selected files: file tokens stay visible, date tokens still work.
        let no_file = render_upload_template_vars("{{filename}}|{{stem}}|{{yyyy}}", local_vars(None));
        assert_eq!(no_file.text, format!("{{{{filename}}}}|{{{{stem}}}}|{}", now.format("%Y")));
        assert_eq!(no_file.missing, vec!["{{filename}}", "{{stem}}"]);
    }

    #[test]
    fn local_upload_uses_draft_time_and_requires_a_scene_for_live_variables() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_template_time = chrono::Local.with_ymd_and_hms(2024, 1, 24, 8, 5, 6).unwrap();
        form.upload_files = vec!["local.mp4".into()];
        form.upload_title = "{{now}} · {{stem}}".into();
        form.upload_desc = "{{HH}}:{{mm}}:{{ss}}".into();
        form.upload_tags = "直播，{{stem}}, ,录播".into();
        let plan = form.upload_plan();
        assert_eq!(form.validate_upload_variables(&plan), Ok(()));
        assert_eq!(plan.spec.title, "2024.01.24 · local");
        assert_eq!(plan.spec.desc, "08:05:06");
        assert_eq!(plan.spec.tags, "直播,local,录播");
        assert_eq!(form.upload_template().title, form.upload_title);
        assert_eq!(form.upload_template().tags, form.upload_tags);

        form.upload_tags = "{{user}}".into();
        assert!(form.validated_upload(false).unwrap_err().contains("{{user}}"));
        form.upload_desc = "{{roomId}}".into();
        assert!(form.validated_upload(false).unwrap_err().contains("{{roomId}}"));
        form.upload_title = "{{title}}".into();
        assert!(form.validated_upload(false).unwrap_err().contains("{{title}}"));
        form.upload_part_title = "{{hasDanmaStr}}".into();
        assert!(form.validated_upload(false).unwrap_err().contains("{{hasDanmaStr}}"));
        form.upload_append_mode = true;
        assert_eq!(form.validate_upload_variables(&form.upload_plan()), Ok(()));
    }

    #[test]
    fn workbench_defers_only_the_generated_video_file_check() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_files = vec!["not-yet-generated/finished.mp4".into()];
        form.upload_title = "{{stem}}".into();
        form.upload_tid = 171;
        form.upload_tags = "录播".into();
        let spec = form.validated_upload(false).unwrap();
        assert_eq!(spec, form.upload_spec());
        assert_eq!(spec.title, "finished");
        assert!(form.validated_upload(true).is_err());

        form.upload_cover = "not-yet-generated/cover.png".into();
        assert!(form.validated_upload(false).is_err());
    }

    #[test]
    fn upload_template_keeps_raw_text_and_previews_reordered_files() {
        let mut form = PublishForm::new(&Settings::default());
        let template = UploadTemplate {
            title: "{{index}} {{stem}} {{yyyy}}".into(),
            desc: "{{filename}} · {{user}}".into(),
            ..UploadTemplate::default()
        };
        form.upload_files = vec!["first.mp4".into(), "second.mp4".into()];
        form.apply_upload_template(&template);
        let before = form.upload_spec();
        assert!(before.title.starts_with("1 first "));

        form.upload_files.swap(0, 1);
        let after = form.upload_spec();
        assert_eq!(after.files[0], "second.mp4");
        assert_eq!(after.title, before.title.replace("first", "second"));
        assert_eq!(after.title, form.preview_upload_text(&form.upload_title).text);
        assert_eq!(after.desc, "second.mp4 · {{user}}");
        assert_eq!(form.upload_template().title, template.title);
        assert_eq!(form.upload_template().desc, template.desc);
    }

    #[test]
    fn recording_variables_follow_the_first_file_after_reordering() {
        let start = chrono::Utc.with_ymd_and_hms(2024, 6, 24, 8, 5, 6).unwrap();
        let mut form = PublishForm::new(&Settings::default());
        form.upload_recording = Some(UploadRecordingContext {
            title: "直播 {{filename}}".into(),
            user: "主播".into(),
            room_id: 42,
            started_at: start,
            cover: Some("session.cover.jpg".into()),
            use_cover: true,
            files_with_danmaku: HashMap::from([
                ("first.mp4".into(), true),
                ("second.mp4".into(), false),
            ]),
            file_scenes: HashMap::new(),
        });
        form.upload_files = vec!["first.mp4".into(), "second.mp4".into(), "local.mp4".into()];
        form.upload_title = "{{title}} - {{stem}}".into();
        form.upload_desc = "{{user}}|{{roomId}}|{{now}}|{{hasDanmaStr}}".into();

        let date = start.with_timezone(&chrono::Local).format("%Y.%m.%d");
        let first = form.upload_spec();
        assert_eq!(first.title, "直播 {{filename}} - first");
        assert_eq!(first.desc, format!("主播|42|{date}|有弹幕"));
        assert_eq!(first.cover, "session.cover.jpg");
        assert!(form.preview_upload_text(&form.upload_title).missing.is_empty());

        form.upload_files.swap(0, 1);
        let second = form.upload_spec();
        assert_eq!(second.title, "直播 {{filename}} - second");
        assert_eq!(second.desc, format!("主播|42|{date}|"));
        assert_eq!(second.cover, "session.cover.jpg");

        form.upload_cover = "manual.png".into();
        assert_eq!(form.upload_spec().cover, "manual.png");
        form.upload_append_mode = true;
        assert!(form.upload_spec().cover.is_empty());
        form.upload_append_mode = false;
        form.upload_cover.clear();
        form.upload_recording.as_mut().unwrap().use_cover = false;
        assert!(form.upload_spec().cover.is_empty());
        form.upload_recording.as_mut().unwrap().use_cover = true;

        form.upload_files.swap(0, 2);
        assert_eq!(form.upload_spec().title, "{{title}} - local");
        assert!(form.upload_spec().cover.is_empty());
        let preview = form.preview_upload_text(&form.upload_desc);
        assert_eq!(preview.missing, ["{{user}}", "{{roomId}}", "{{hasDanmaStr}}"]);
        assert_eq!(form.upload_spec().desc, preview.text);

        assert!(form.validate_upload_variables(&form.upload_plan()).is_err());
        form.upload_files.swap(0, 1);
        assert_eq!(form.validate_upload_variables(&form.upload_plan()), Ok(()));
        assert_eq!(form.upload_spec().title, "直播 {{filename}} - first");
        assert_eq!(form.upload_spec().desc, format!("主播|42|{date}|有弹幕"));
    }
}

#[cfg(test)]
mod tools_retool_tests {
    use super::*;

    #[test]
    fn retooling_restores_overwrite_and_repair_engine() {
        let mut form = ToolsForm::new(&Settings::default());
        assert_eq!(form.repair_engine, RepairEngine::Bililive);
        assert!(!form.overwrite);

        // "用相同素材再修复" on a mesio task with overwrite carries both over.
        form.apply_retool_defaults(true, Some(RepairEngine::Mesio));
        assert!(form.overwrite);
        assert_eq!(form.repair_engine, RepairEngine::Mesio);

        // Other tool tabs restore overwrite but leave the repair engine alone.
        form.apply_retool_defaults(false, None);
        assert!(!form.overwrite, "a task created without overwrite must not reopen with it");
        assert_eq!(form.repair_engine, RepairEngine::Mesio);

        // A repair task created without overwrite resets the switch again.
        form.apply_retool_defaults(false, Some(RepairEngine::Bililive));
        assert!(!form.overwrite);
        assert_eq!(form.repair_engine, RepairEngine::Bililive);
    }
}

#[cfg(test)]
mod live_form_tests {
    use super::*;

    #[test]
    fn add_room_switch_seeds_auto_record_and_overrides_ignore_legacy_fields() {
        // The add-room dialog seeds the authoritative boolean auto-record flag.
        // Later toggles go through `set_room_auto_record`, never RoomOverrides.
        let form = LiveForm::new();
        assert!(form.auto_record);
        assert!(form.tab == LiveTab::Rooms);
        assert!(form.room_config_id.is_none());
        let overrides = serde_json::to_value(RoomOverrides::default()).unwrap();
        assert_eq!(overrides, serde_json::json!({}));
        assert!(overrides.get("monitor_mode").is_none());
        // Old per-room records/name-rule keys are ignored and never written back.
        let legacy: RoomOverrides =
            serde_json::from_str(r#"{"records_dir":"D:/old","name_rule":"{title}"}"#).unwrap();
        assert_eq!(legacy, RoomOverrides::default());
        let serialized = serde_json::to_value(&legacy).unwrap();
        assert!(serialized.get("records_dir").is_none());
        assert!(serialized.get("name_rule").is_none());
        // The new per-room danmaku content overrides default to inherit.
        for key in [
            "danmaku_gift",
            "danmaku_superchat",
            "danmaku_guard",
            "danmaku_room_change",
            "danmaku_server_timestamp",
            "danmaku_raw",
        ] {
            assert!(serialized.get(key).is_none(), "{key} defaults to inherit");
        }
        let json = serde_json::to_value(RoomOverrides {
            danmaku_gift: Some(false),
            danmaku_raw: Some(true),
            save_cover: Some(true),
            ..RoomOverrides::default()
        })
        .unwrap();
        assert_eq!(json["danmaku_gift"], false);
        assert_eq!(json["danmaku_raw"], true);
        assert_eq!(json["save_cover"], true);
    }

    #[test]
    fn cover_bitmap_is_sticky_until_a_new_url_loads_successfully() {
        let mut form = LiveForm::new();
        assert!(form.cover_bitmap(1).is_none());
        form.set_cover(
            1,
            "https://example.invalid/a.jpg".into(),
            Some(Bitmap::from_rgba(1, 1, vec![255, 0, 0, 255]).unwrap()),
        );
        assert!(form.cover_bitmap(1).is_some());

        // A failed loader result (or a snapshot cover URL that went empty)
        // never blanks an already-loaded bitmap.
        form.set_cover(1, "https://example.invalid/b.jpg".into(), None);
        assert!(form.cover_bitmap(1).is_some(), "loader failure keeps the loaded cover");
        // The card now asks with an empty URL; the bitmap is still returned.
        assert!(form.cover_bitmap(1).is_some(), "empty snapshot URL keeps the loaded cover");

        // Only a new URL that loads successfully replaces the bitmap.
        form.set_cover(
            1,
            "https://example.invalid/c.jpg".into(),
            Some(Bitmap::from_rgba(1, 1, vec![0, 0, 255, 255]).unwrap()),
        );
        assert!(form.cover_bitmap(1).is_some());
        assert_eq!(
            form.cover_bitmap(1).map(|bitmap| bitmap.rgba()),
            Some([0, 0, 255, 255].as_slice()),
            "the successfully loaded URL replaced the cached one"
        );

        // A room with no bitmap yet still shows the placeholder on failure...
        form.set_cover(2, "https://example.invalid/d.jpg".into(), None);
        assert!(form.cover_bitmap(2).is_none());
        // ...and shows the first successfully loaded bitmap.
        form.set_cover(
            2,
            "https://example.invalid/e.jpg".into(),
            Some(Bitmap::from_rgba(1, 1, vec![0, 255, 0, 255]).unwrap()),
        );
        assert!(form.cover_bitmap(2).is_some());
    }
}

#[cfg(test)]
mod create_flow_tests {
    use super::*;

    fn form(video: &str, subtitle: &str, output: &str) -> CreateForm {
        let mut form = CreateForm::new(&Settings::default());
        form.video = video.into();
        form.subtitle = subtitle.into();
        form.output = output.into();
        form.output_edited = true;
        form
    }

    #[test]
    fn single_file_flows_are_selected_by_materials() {
        assert_eq!(
            form("", "", "").planned_flow().unwrap_err(),
            "请选择视频，或 XML 弹幕文件"
        );
        assert_eq!(
            form("C:/rec/a.mp4", "", "").planned_flow().unwrap(),
            CreateFlow::Transcode
        );
        assert_eq!(
            form("C:/rec/a.mp4", "C:/rec/a.xml", "").planned_flow().unwrap(),
            CreateFlow::Burn
        );
        assert_eq!(
            form("", "C:/rec/a.xml", "").planned_flow().unwrap(),
            CreateFlow::DanmakuConvert
        );
        assert_eq!(
            form("", "C:/rec/a.ass", "").planned_flow().unwrap_err(),
            "仅选择字幕不能单独处理：需要同时选择视频"
        );
    }

    #[test]
    fn validate_for_submit_builds_the_right_task() {
        // Video only → Transcode.
        let video_only = form("C:/rec/a.mp4", "", "C:/out/a-转码.mp4");
        let submission = video_only.validate_for_submit().unwrap();
        assert_eq!(submission.flow, CreateFlow::Transcode);
        assert!(matches!(submission.spec, TaskSpec::Transcode(_)));
        let TaskSpec::Transcode(spec) = submission.spec else { unreachable!() };
        assert_eq!(spec.input, "C:/rec/a.mp4");
        assert_eq!(spec.output, "C:/out/a-转码.mp4");
        assert_eq!(spec.encode, video_only.encode);

        // XML only → DanmakuConvert with the XML input and .ass output.
        let xml_only = form("", "C:/rec/a.xml", "C:/out/a.ass");
        let submission = xml_only.validate_for_submit().unwrap();
        assert_eq!(submission.flow, CreateFlow::DanmakuConvert);
        let TaskSpec::DanmakuConvert(spec) = submission.spec else { unreachable!() };
        assert_eq!(spec.input, "C:/rec/a.xml");
        assert_eq!(spec.output, "C:/out/a.ass");
        assert_eq!(spec.options, xml_only.danmaku);

        // XML-only output must be a .ass file.
        let wrong_ext = form("", "C:/rec/a.xml", "C:/out/a.mp4");
        assert!(wrong_ext.validate_for_submit().unwrap_err().contains(".ass"));

        // Video + subtitle → Burn.
        let burn = form("C:/rec/a.mp4", "C:/rec/a.xml", "C:/out/a-成片.mp4");
        let submission = burn.validate_for_submit().unwrap();
        assert_eq!(submission.flow, CreateFlow::Burn);
        assert!(matches!(submission.spec, TaskSpec::Burn(_)));
        let TaskSpec::Burn(spec) = submission.spec else { unreachable!() };
        assert_eq!(spec.subtitle, "C:/rec/a.xml");
    }

    #[test]
    fn clear_media_clears_materials_and_output_but_keeps_settings() {
        let mut form = form("C:/rec/a.mp4", "C:/rec/a.xml", "C:/out/a-成片.mp4");
        form.auto_upload = true;
        form.burn_hot_progress = true;
        form.trim_enabled = true;
        form.encode.encoder = Encoder::Hevc;
        form.danmaku.font_name = "保留字体".into();
        form.clear_media();
        assert!(form.video.is_empty());
        assert!(form.subtitle.is_empty());
        assert!(form.output.is_empty());
        assert!(!form.output_edited);
        assert!(!form.trim_enabled);
        assert!(!form.burn_hot_progress);
        assert!(!form.auto_upload);
        assert_eq!(form.encode.encoder, Encoder::Hevc);
        assert_eq!(form.danmaku.font_name, "保留字体");
    }
}

#[cfg(test)]
mod append_verification_tests {
    use super::*;

    #[test]
    fn append_requires_verified_ownership_for_current_account_and_target() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_append_mode = true;
        form.upload_account = "acct".into();
        form.upload_append_to = "BV1xx411c7mD".into();
        let video = bililiveloom_core::biliup::RemoteVideo {
            bvid: "BV1xx411c7mD".into(),
            title: "测试稿件".into(),
            owner_mid: 5440,
            owner_name: "主播".into(),
            part_count: 2,
            ..Default::default()
        };

        // No lookup yet: appending is refused.
        assert!(form.remote_video_verified(Some(5440)).is_err());

        form.remote_video = Some(("acct".into(), "BV1xx411c7mD".into(), Ok(video)));
        assert!(form.remote_video_verified(Some(5440)).is_ok());
        assert!(form.remote_video_verified(Some(9999)).is_err(), "owner mismatch rejected");
        assert!(form.remote_video_verified(None).is_err(), "missing account UID rejected");

        // Changing the account invalidates the previous lookup.
        form.upload_account = "other".into();
        assert!(form.remote_video_verified(Some(5440)).is_err());
        form.upload_account = "acct".into();

        // Changing the target invalidates the previous lookup.
        form.upload_append_to = "BV1yy411c7mD".into();
        assert!(form.remote_video_verified(Some(5440)).is_err());
        form.upload_append_to = "BV1xx411c7mD".into();
        assert!(form.remote_video_verified(Some(5440)).is_ok(), "restoring the target restores the match");

        // A failed lookup surfaces its error instead of silently passing.
        form.remote_video = Some((
            "acct".into(),
            "BV1xx411c7mD".into(),
            Err("目标稿件不存在".into()),
        ));
        assert!(form.remote_video_verified(Some(5440)).unwrap_err().contains("目标稿件不存在"));
    }
}

#[cfg(test)]
mod two_c_publish_tests {
    use super::*;
    use chrono::TimeZone;

    fn scene(title: &str, user: &str, room: u32, hour: u32, has_danmaku: bool) -> UploadFileScene {
        UploadFileScene {
            title: title.into(),
            user: user.into(),
            room_id: room,
            started_at: chrono::Utc.with_ymd_and_hms(2024, 6, 24, hour, 0, 0).unwrap(),
            has_danmaku: Some(has_danmaku),
            cover: None,
        }
    }

    #[test]
    fn bound_output_scene_follows_the_part_and_never_lends_its_cover_to_another_room() {
        let mut form = PublishForm::new(&Settings::default());
        let mut first = scene("电台", "甲", 111, 8, true);
        first.cover = Some("first.cover.jpg".into());
        UploadRecordingContext::bind(&mut form.upload_recording, "output.mp4", first);
        UploadRecordingContext::bind(&mut form.upload_recording, "second.mp4", scene("夜话", "乙", 222, 9, false));
        form.upload_files = vec!["output.mp4".into(), "second.mp4".into()];
        form.upload_dynamic = "{{user}} · {{title}} · {{stem}}".into();
        form.upload_part_title = "{{index}} {{user}}".into();
        let plan = form.upload_plan();
        assert_eq!(plan.spec.dynamic, "甲 · 电台 · output");
        assert_eq!(plan.spec.part_titles, ["1 甲", "2 乙"]);
        assert_eq!(plan.spec.cover, "first.cover.jpg");
        assert_eq!(form.upload_template().dynamic, form.upload_dynamic);
        assert!(form.validate_upload_variables(&plan).is_ok());
        form.upload_files.swap(0, 1);
        assert_eq!(form.upload_spec().dynamic, "乙 · 夜话 · second");
        assert_eq!(form.effective_upload_cover(), "");
        UploadRecordingContext::forget(&mut form.upload_recording, "second.mp4");
        form.upload_part_title.clear();
        assert!(form.validate_upload_variables(&form.upload_plan()).unwrap_err().contains("空间动态"));
        UploadRecordingContext::forget(&mut form.upload_recording, "output.mp4");
        assert!(form.upload_recording.is_none());
    }

    #[test]
    fn per_file_scenes_drive_part_preview_variables_and_danmaku() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_files = vec!["a.mp4".into(), "b.mp4".into(), "local.mp4".into()];
        form.upload_title = "{{index}} {{stem}} {{user}} {{hasDanmaStr}}".into();
        form.upload_part_title = form.upload_title.clone();
        let mut scenes = HashMap::new();
        scenes.insert("a.mp4".into(), scene("场次A", "主播甲", 11, 8, true));
        scenes.insert("b.mp4".into(), scene("场次B", "主播乙", 22, 9, false));
        form.upload_recording = Some(UploadRecordingContext {
            title: "场次A".into(),
            user: "主播甲".into(),
            room_id: 11,
            started_at: chrono::Utc.with_ymd_and_hms(2024, 6, 24, 8, 0, 0).unwrap(),
            cover: None,
            use_cover: false,
            files_with_danmaku: HashMap::from([("a.mp4".into(), true), ("b.mp4".into(), false)]),
            file_scenes: scenes,
        });
        let previews = form.upload_plan().parts;
        assert_eq!(previews.len(), 3);
        assert_eq!(previews[0].rendered_title, "1 a 主播甲 有弹幕");
        assert_eq!(previews[1].rendered_title, "2 b 主播乙");
        assert_eq!(previews[1].scene.as_ref().unwrap().user, "主播乙");
        assert_eq!(previews[1].scene.as_ref().unwrap().room_id, Some(22));
        assert!(previews[2].scene.is_none());
        assert_eq!(previews[2].title_missing, ["{{user}}", "{{hasDanmaStr}}"]);
        // Per-file variables also follow the first-file resolution when reordered.
        form.upload_files.swap(0, 1);
        let previews = form.upload_plan().parts;
        assert_eq!(previews[0].rendered_title, "1 b 主播乙");
        assert!(form.preview_upload_text(&form.upload_title).text.contains("主播乙"));
    }

    #[test]
    fn toggling_append_mode_preserves_the_new_submission_draft() {
        let mut form = PublishForm::new(&Settings::default());
        form.upload_files = vec!["part.mp4".into()];
        form.upload_title = "新稿标题".into();
        form.upload_desc = "新稿简介".into();
        form.upload_tags = "录播".into();
        form.upload_dynamic = "动态".into();
        form.upload_only_self = true;
        form.upload_no_watermark = true;
        form.upload_tid = 171;
        form.upload_append_to = "BV1GJ411x7h7".into();
        form.upload_append_mode = true;
        let append_spec = form.upload_spec();
        assert!(append_spec.append_only && append_spec.append_to == "BV1GJ411x7h7");
        // New-post-only metadata is dropped from the append spec (never submitted).
        assert_eq!(append_spec.cover, "");
        assert_eq!(append_spec.dynamic, "");
        assert!(!append_spec.no_watermark && !append_spec.only_self);
        assert_eq!(append_spec.dtime, 0);
        form.upload_append_mode = false;
        let new_spec = form.upload_spec();
        assert_eq!(new_spec.title, "新稿标题");
        assert_eq!(new_spec.desc, "新稿简介");
        assert_eq!(new_spec.dynamic, "动态");
        assert!(new_spec.only_self && new_spec.no_watermark);
        assert!(!new_spec.append_only);
    }

    #[test]
    fn upload_template_keeps_watermark_and_cover_design_preset() {
        let mut form = PublishForm::new(&Settings::default());
        let template = UploadTemplate {
            name: "模板".into(),
            title: "{{title}}".into(),
            tid: 171,
            copyright: 1,
            submit: "app".into(),
            no_watermark: true,
            cover_ratio: 1,
            cover_fit: 1,
            ..UploadTemplate::default()
        };
        template.validate().unwrap();
        form.apply_upload_template(&template);
        assert!(form.upload_no_watermark);
        assert_eq!((form.cover_ratio, form.cover_fit), (1, 1));
        let captured = form.upload_template();
        assert!(captured.no_watermark);
        assert_eq!((captured.cover_ratio, captured.cover_fit), (1, 1));
        let bad = UploadTemplate { cover_ratio: 2, ..template };
        assert!(bad.validate().unwrap_err().contains("封面比例"));
    }
}
