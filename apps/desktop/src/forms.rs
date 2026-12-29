//! Durable UI drafts. Nothing here performs I/O; page code turns these drafts
//! into core task specs and validates them through the same backend as the CLI.

use bililiveloom_core::models::*;
use bililiveloom_core::recording::RoomOverrides;
use bililiveloom_core::sync::SyncPlan;
use bililiveloom_core::Backend;
use bililiveloom_core::MediaInfo;
use cpui::Bitmap;
use std::path::Path;

/// Render the subset of upstream upload-title variables that is knowable at
/// manual-upload time (first selected file + local clock). Unknown room/live
/// variables stay literal; replacement is single-pass and non-recursive.
pub fn render_upload_template_vars(template: &str, file: Option<&Path>, now: chrono::DateTime<chrono::Local>) -> String {
    // Without a selected file keep the token visible instead of applying an
    // empty filename that would produce titles such as 【】.
    let file_name = file.and_then(|p| p.file_name()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "{{filename}}".into());
    let stem = file.and_then(|p| p.file_stem()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "{{stem}}".into());
    let replacements: Vec<(&str, String)> = vec![
        ("{{filename}}", file_name),
        ("{{stem}}", stem),
        ("{{now}}", now.format("%Y.%m.%d").to_string()),
        ("{{yyyy}}", now.format("%Y").to_string()),
        ("{{MM}}", now.format("%m").to_string()),
        ("{{dd}}", now.format("%d").to_string()),
        ("{{HH}}", now.format("%H").to_string()),
        ("{{mm}}", now.format("%M").to_string()),
        ("{{ss}}", now.format("%S").to_string()),
    ];
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    'scan: while !rest.is_empty() {
        for (token, value) in &replacements {
            if rest.starts_with(token) {
                out.push_str(value);
                rest = &rest[token.len()..];
                continue 'scan;
            }
        }
        let ch = rest.chars().next().expect("non-empty template tail");
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CreateTab {
    Basic,
    Upload,
    Danmaku,
    Ffmpeg,
}

pub struct CreateForm {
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
    pub encode_preset_id: String,
    pub danmaku_preset_id: String,
    pub encode_preset_name: String,
    pub danmaku_preset_name: String,
    pub auto_upload: bool,
    pub upload_title: String,
    pub upload_tags: String,
    pub upload_tid: u32,
    pub upload_account: String,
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
        let mut danmaku_preset_id = String::new();
        let mut encode_preset_id = String::new();
        let _ = (&mut danmaku_preset_id, &mut encode_preset_id);
        Self {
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
            encode_preset_id: String::new(),
            danmaku_preset_id: String::new(),
            encode_preset_name: String::new(),
            danmaku_preset_name: String::new(),
            auto_upload: false,
            upload_title: String::new(),
            upload_tags: settings.default_upload.tags.clone(),
            upload_tid: settings.default_upload.tid,
            upload_account: settings.biliup_account.clone(),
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
        self.video.clear();
        self.subtitle.clear();
        self.output.clear();
        self.output_edited = false;
        self.trim_enabled = false;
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

    pub fn upload_draft(&self) -> UploadSpec {
        let stem = Path::new(self.video.trim())
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "录播成片".into());
        let title = if self.upload_title.trim().is_empty() {
            truncate_chars(&format!("{stem} · 弹幕版"), 80)
        } else {
            truncate_chars(self.upload_title.trim(), 80)
        };
        UploadSpec {
            files: vec![self.output.trim().to_string()],
            title,
            desc: format!("由 BiliLiveLoom 压制并投稿。\n源素材：{}", stem),
            tags: self.upload_tags.trim().to_string(),
            tid: self.upload_tid,
            copyright: 1,
            source: String::new(),
            cover: String::new(),
            account_id: self.upload_account.trim().to_string(),
            account: String::new(),
            submit: "app".into(),
            dynamic: String::new(),
            no_reprint: false,
            only_self: false,
            dtime: 0,
            append_to: String::new(),
            append_only: false,
            line: String::new(),
            limit: 3,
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

    /// Validate the task selected by the current materials and, for the
    /// video flows, the optional durable upload follow-up. XML-only conversion
    /// never uploads, so `auto_upload` is ignored there.
    pub fn validate_for_submit(&self) -> Result<CreateSubmission, String> {
        let flow = self.planned_flow()?;
        let upload = |auto: bool| -> Result<Option<UploadSpec>, String> {
            if auto {
                let draft = self.upload_draft();
                validate_spec(&TaskSpec::Upload(draft.clone()))?;
                Ok(Some(draft))
            } else {
                Ok(None)
            }
        };
        let (spec, upload) = match flow {
            CreateFlow::Burn => {
                let spec = self.burn_spec();
                validate_spec(&TaskSpec::Burn(spec.clone()))?;
                (TaskSpec::Burn(spec), upload(self.auto_upload)?)
            }
            CreateFlow::Transcode => {
                let spec = self.transcode_spec();
                validate_spec(&TaskSpec::Transcode(spec.clone()))?;
                (TaskSpec::Transcode(spec), upload(self.auto_upload)?)
            }
            CreateFlow::DanmakuConvert => {
                let spec = self.danmaku_convert_spec();
                validate_spec(&TaskSpec::DanmakuConvert(spec.clone()))?;
                (TaskSpec::DanmakuConvert(spec), None)
            }
        };
        Ok(CreateSubmission { flow, spec, upload })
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
    pub upload: Option<UploadSpec>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
    pub const ALL: [(ToolsTab, &'static str, &'static str); 7] = [
        (ToolsTab::Clip, "切片", "快切复制码流，或精确重编码一个片段"),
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
    pub tab: ToolsTab,
    pub last_tab: ToolsTab,
    pub input: String,
    pub output: String,
    pub output_edited: bool,
    pub overwrite: bool,
    pub repair_engine: RepairEngine,
    pub encode: EncodeOptions,
    pub audio_format: AudioFormat,
    pub audio_bitrate: u32,
    pub danmaku: DanmakuOptions,
    pub encode_preset_id: String,
    pub danmaku_preset_id: String,
    pub encode_preset_name: String,
    pub danmaku_preset_name: String,
    pub hot_width: u32,
    pub hot_height: u32,
    pub hot_interval: f64,
    pub hot_duration: f64,
    pub hot_color: String,
    pub hot_fill: String,
    pub clip_start: f64,
    pub clip_duration: f64,
    pub clip_use_duration: bool,
    pub clip_reencode: bool,
    pub clip_encode: EncodeOptions,
    pub merge_inputs: Vec<String>,
    pub merge_reencode: bool,
    pub merge_encode: EncodeOptions,
}

impl ToolsForm {
    pub fn new(settings: &Settings) -> Self {
        Self {
            tab: ToolsTab::Transcode,
            last_tab: ToolsTab::Transcode,
            input: String::new(),
            output: String::new(),
            output_edited: false,
            overwrite: false,
            repair_engine: RepairEngine::default(),
            encode: settings.default_encode.clone(),
            audio_format: AudioFormat::Mp3,
            audio_bitrate: 192,
            danmaku: settings.default_danmaku.clone(),
            encode_preset_id: String::new(),
            danmaku_preset_id: String::new(),
            encode_preset_name: String::new(),
            danmaku_preset_name: String::new(),
            hot_width: 1280,
            hot_height: 60,
            hot_interval: 30.0,
            hot_duration: 600.0,
            hot_color: "#F9F5F3".into(),
            hot_fill: "#333333".into(),
            clip_start: 0.0,
            clip_duration: 30.0,
            clip_use_duration: true,
            clip_reencode: true,
            clip_encode: EncodeOptions::default(),
            merge_inputs: Vec::new(),
            merge_reencode: false,
            merge_encode: EncodeOptions::default(),
        }
    }

    pub fn switch_tab(&mut self, backend: &Backend, tab: ToolsTab) {
        self.tab = tab;
        self.last_tab = tab;
        self.input.clear();
        self.output.clear();
        self.output_edited = false;
        self.overwrite = false;
        self.merge_inputs.clear();
        if tab == ToolsTab::Repair {
            self.output = String::new();
        }
        let _ = backend;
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
        let (suffix, ext): (&str, &str) = match self.tab {
            ToolsTab::Transcode => ("-转码", "mp4"),
            ToolsTab::Audio => ("-音频", self.audio_format.extension()),
            ToolsTab::Danmaku => ("", "ass"),
            ToolsTab::HotProgress => ("-高能进度", "png"),
            ToolsTab::Clip => ("-切片", "mp4"),
            ToolsTab::Merge => ("-合并", "mp4"),
            ToolsTab::Repair => ("-修复", "flv"),
        };
        self.output = backend.suggest_output(input, suffix, ext);
    }

    pub fn build(&self) -> Result<TaskSpec, String> {
        let input = self.input.trim().to_string();
        let output = self.output.trim().to_string();
        let spec = match self.tab {
            ToolsTab::Transcode => TaskSpec::Transcode(TranscodeSpec {
                input,
                output,
                encode: self.encode.clone(),
                trim_start: 0.0,
                trim_duration: None,
                overwrite: self.overwrite,
            }),
            ToolsTab::Audio => TaskSpec::AudioExtract(AudioExtractSpec {
                input,
                output,
                format: self.audio_format,
                bitrate_kbps: if self.audio_format == AudioFormat::Flac { None } else { Some(self.audio_bitrate) },
                overwrite: self.overwrite,
            }),
            ToolsTab::Danmaku => TaskSpec::DanmakuConvert(DanmakuConvertSpec {
                input,
                output,
                options: self.danmaku.clone(),
                overwrite: self.overwrite,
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
                overwrite: self.overwrite,
            }),
            ToolsTab::Clip => TaskSpec::Clip(ClipSpec {
                input,
                output,
                start_seconds: self.clip_start,
                duration_seconds: if self.clip_use_duration { Some(self.clip_duration) } else { None },
                encode: if self.clip_reencode { Some(self.clip_encode.clone()) } else { None },
                overwrite: self.overwrite,
            }),
            ToolsTab::Merge => TaskSpec::Merge(MergeSpec {
                inputs: self.merge_inputs.iter().map(|s| s.trim().to_string()).collect(),
                output,
                encode: if self.merge_reencode { Some(self.merge_encode.clone()) } else { None },
                overwrite: self.overwrite,
            }),
            ToolsTab::Repair => TaskSpec::Repair(RepairSpec {
                input,
                output,
                overwrite: self.overwrite,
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PublishTab {
    Upload,
    Download,
    Sync,
    Subscribe,
    Webdav,
}

impl PublishTab {
    pub const ALL: [(PublishTab, &'static str); 5] = [
        (PublishTab::Upload, "B 站上传"),
        (PublishTab::Download, "视频下载"),
        (PublishTab::Sync, "文件同步"),
        (PublishTab::Subscribe, "视频订阅"),
        (PublishTab::Webdav, "WebDAV 同步"),
    ];
    pub fn label(self) -> &'static str {
        Self::ALL.iter().find(|(t, _)| *t == self).map(|(_, l)| *l).unwrap_or("发布中心")
    }
}

pub struct PublishForm {
    pub tab: PublishTab,
    pub upload_files: Vec<String>,
    pub upload_title: String,
    pub upload_desc: String,
    pub upload_tags: String,
    pub upload_tid: u32,
    pub upload_copyright: u8,
    pub upload_source: String,
    pub upload_cover: String,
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
    pub upload_template_id: String,
    pub upload_template_name: String,
    /// Append current files as new parts to an existing video instead of
    /// creating a new submission.
    pub upload_append_mode: bool,
    pub upload_append_to: String,
    pub preflight: Option<String>,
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
    pub webdav_source: String,
    pub webdav_url: String,
    pub webdav_username: String,
    pub webdav_password: String,
    pub webdav_remote_dir: String,
    pub webdav_recursive: bool,
    pub webdav_skip_existing: bool,
    pub sync_source: String,
    pub sync_destination: String,
    pub sync_recursive: bool,
    pub sync_conflict: SyncConflict,
    pub sync_preview: Option<SyncPlan>,
    pub sync_preview_note: String,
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
            upload_files: Vec::new(),
            upload_title: String::new(),
            upload_desc: String::new(),
            upload_tags: settings.default_upload.tags.clone(),
            upload_tid: settings.default_upload.tid,
            upload_copyright: settings.default_upload.copyright,
            upload_source: settings.default_upload.source.clone(),
            upload_cover: String::new(),
            upload_account: settings.biliup_account.clone(),
            upload_submit: submit_pref_label(submit_pref).into(),
            upload_submit_pref: submit_pref,
            upload_dynamic: String::new(),
            upload_line: String::new(),
            upload_limit: 3,
            upload_dtime: String::new(),
            upload_no_reprint: false,
            upload_only_self: false,
            upload_template_id: String::new(),
            upload_template_name: String::new(),
            upload_append_mode: false,
            upload_append_to: String::new(),
            preflight: None,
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
            sub_quality: 0,
            sub_dir: settings.downloads_dir.clone(),
            sub_account: settings.biliup_account.clone(),
            sub_edit_id: None,
            sub_edit_quality: 0,
            sub_edit_dir: String::new(),
            sub_edit_account: String::new(),
            sub_edit_error: None,
            webdav_source: settings.records_dir.clone(),
            webdav_url: String::new(),
            webdav_username: String::new(),
            webdav_password: String::new(),
            webdav_remote_dir: "BiliLiveLoom".into(),
            webdav_recursive: true,
            webdav_skip_existing: true,
            sync_source: settings.records_dir.clone(),
            sync_destination: String::new(),
            sync_recursive: true,
            sync_conflict: SyncConflict::Skip,
            sync_preview: None,
            sync_preview_note: String::new(),
        }
    }

    pub fn upload_spec(&self) -> UploadSpec {
        let append_mode = self.upload_append_mode;
        UploadSpec {
            files: self.upload_files.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
            title: self.upload_title.trim().to_string(),
            desc: self.upload_desc.clone(),
            tags: self.upload_tags.trim().to_string(),
            tid: self.upload_tid,
            copyright: self.upload_copyright,
            source: self.upload_source.trim().to_string(),
            cover: if append_mode { String::new() } else { self.upload_cover.trim().to_string() },
            account_id: self.upload_account.trim().to_string(),
            account: String::new(),
            submit: submit_pref_label(self.upload_submit_pref).into(),
            dynamic: if append_mode { String::new() } else { self.upload_dynamic.trim().to_string() },
            no_reprint: !append_mode && self.upload_no_reprint && self.upload_copyright == 1,
            only_self: !append_mode && self.upload_only_self,
            dtime: if append_mode { 0 } else { self.parse_upload_dtime_or_sentinel() },
            append_to: if append_mode { self.upload_append_to.trim().to_string() } else { String::new() },
            append_only: append_mode,
            line: self.upload_line.trim().to_string(),
            limit: self.upload_limit,
        }
    }

    pub fn upload_template(&self) -> UploadTemplate {
        UploadTemplate {
            name: self.upload_template_name.trim().to_string(),
            title: self.upload_title.trim().to_string(),
            desc: self.upload_desc.clone(),
            tags: self.upload_tags.trim().to_string(),
            tid: self.upload_tid,
            copyright: self.upload_copyright,
            source: self.upload_source.trim().to_string(),
            submit: submit_pref_label(self.upload_submit_pref).to_string(),
            dynamic: self.upload_dynamic.trim().to_string(),
            no_reprint: self.upload_no_reprint && self.upload_copyright == 1,
            only_self: self.upload_only_self,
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

    pub fn apply_upload_template(&mut self, template: &UploadTemplate, files: &[String]) {
        let first = files.iter().map(|s| s.trim()).find(|s| !s.is_empty()).map(Path::new);
        let now = chrono::Local::now();
        self.upload_title = render_upload_template_vars(&template.title, first, now);
        self.upload_desc = render_upload_template_vars(&template.desc, first, now);
        self.upload_tags = render_upload_template_vars(&template.tags, first, now);
        self.upload_tid = template.tid;
        self.upload_copyright = template.copyright;
        self.upload_source = template.source.clone();
        self.upload_submit = template.submit.clone();
        self.upload_submit_pref = if template.submit == "web" { 1 } else { 0 };
        self.upload_dynamic = template.dynamic.clone();
        self.upload_no_reprint = template.no_reprint && template.copyright == 1;
        self.upload_only_self = template.only_self;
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

    pub fn sub_quality(&self) -> &'static str {
        SUB_QUALITIES.get(self.sub_quality).map(|(q, _)| *q).unwrap_or("best")
    }

    pub fn webdav_spec(&self) -> WebDavSpec {
        WebDavSpec {
            source: self.webdav_source.trim().to_string(),
            base_url: self.webdav_url.trim().trim_end_matches('/').to_string(),
            username: self.webdav_username.trim().to_string(),
            password: self.webdav_password.clone(),
            remote_dir: self.webdav_remote_dir.trim().trim_matches('/').to_string(),
            recursive: self.webdav_recursive,
            skip_existing: self.webdav_skip_existing,
        }
    }

    pub fn sync_spec(&self) -> SyncSpec {
        SyncSpec {
            source: self.sync_source.trim().to_string(),
            destination: self.sync_destination.trim().to_string(),
            recursive: self.sync_recursive,
            conflict: self.sync_conflict,
        }
    }
}

fn submit_pref_label(pref: usize) -> &'static str {
    if pref == 1 { "web" } else { "app" }
}

/// Human-readable problems that make an upload draft un-submittable before any
/// network work: missing/empty videos or an unreadable cover image.
pub fn upload_source_issues(spec: &UploadSpec) -> Vec<String> {
    let mut issues = Vec::new();
    for file in &spec.files {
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
    pub tab: LiveTab,
    pub add_room_input: String,
    pub auto_record: bool,
    pub selected_session: Option<String>,
    /// Room card wall filters (房间号/账号、录制状态、直播状态).
    pub search: String,
    pub record_filter: usize,
    pub live_filter: usize,
    pub add_open: bool,
    pub add_request_seq: u64,
    pub add_pending_request: Option<u64>,
    /// Room whose per-field overrides are being edited in the config sheet.
    pub room_config_id: Option<u32>,
    pub room_overrides: RoomOverrides,
    pub room_config_error: Option<String>,
    /// Live cover thumbnails keyed by room id: `(last requested/successful
    /// cover_url, bitmap)`. A loaded bitmap is sticky: an empty or changed
    /// snapshot URL, or a later loader failure, never blanks it; only a
    /// successful load of a new URL replaces it. A missing/None bitmap means
    /// no cover has loaded yet; cards show a flat placeholder and never block.
    pub covers: std::collections::HashMap<u32, (String, Option<Bitmap>)>,
    /// Last cover URL requested for a room, so a failed/empty cover is not
    /// re-downloaded every frame until the room's cover URL changes.
    pub cover_requested: std::collections::HashMap<u32, String>,
}

impl LiveForm {
    pub fn new() -> Self {
        Self {
            tab: LiveTab::Rooms,
            add_room_input: String::new(),
            auto_record: true,
            selected_session: None,
            search: String::new(),
            record_filter: 0,
            live_filter: 0,
            add_open: false,
            add_request_seq: 0,
            add_pending_request: None,
            room_config_id: None,
            room_overrides: RoomOverrides::default(),
            room_config_error: None,
            covers: std::collections::HashMap::new(),
            cover_requested: std::collections::HashMap::new(),
        }
    }

    pub fn cover_bitmap(&self, room_id: u32) -> Option<&Bitmap> {
        self.covers.get(&room_id).and_then(|(_, bitmap)| bitmap.as_ref())
    }

    pub fn set_cover(&mut self, room_id: u32, url: String, bitmap: Option<Bitmap>) {
        match bitmap {
            Some(bitmap) => {
                self.covers.insert(room_id, (url, Some(bitmap)));
            }
            // A failed/empty load must not blank an already-loaded cover.
            None if self.covers.get(&room_id).is_some_and(|(_, bitmap)| bitmap.is_some()) => {}
            None => {
                self.covers.insert(room_id, (url, None));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AutomationTab {
    Rules,
    Events,
    Runs,
    Inbox,
}

impl AutomationTab {
    pub const ALL: [(AutomationTab, &'static str); 4] = [
        (AutomationTab::Rules, "自动化规则"),
        (AutomationTab::Events, "WebHook 事件"),
        (AutomationTab::Runs, "运行记录"),
        (AutomationTab::Inbox, "通知收件箱"),
    ];
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RuleActionKind {
    Transcode,
    Burn,
    Sync,
    Upload,
    Notify,
}

impl RuleActionKind {
    pub const ALL: [(RuleActionKind, &'static str); 5] = [
        (RuleActionKind::Transcode, "转码为 MP4"),
        (RuleActionKind::Burn, "压制弹幕 / 字幕"),
        (RuleActionKind::Sync, "同步录制目录"),
        (RuleActionKind::Upload, "自动投稿到 B 站"),
        (RuleActionKind::Notify, "写入通知 / 外部 WebHook"),
    ];
    pub fn from_action(action: &RuleAction) -> Self {
        match action {
            RuleAction::Transcode { .. } => RuleActionKind::Transcode,
            RuleAction::Burn { .. } => RuleActionKind::Burn,
            RuleAction::Sync { .. } => RuleActionKind::Sync,
            RuleAction::Upload { .. } => RuleActionKind::Upload,
            RuleAction::Notify { .. } => RuleActionKind::Notify,
        }
    }
}

#[derive(Clone)]
pub struct RuleDraft {
    pub name: String,
    pub enabled: bool,
    pub event_type: String,
    pub room_id: String,
    pub title_contains: String,
    pub action_kind: RuleActionKind,
    pub encode: EncodeOptions,
    pub burn_encode: EncodeOptions,
    pub burn_danmaku: DanmakuOptions,
    pub sync_destination: String,
    pub sync_recursive: bool,
    pub sync_conflict: SyncConflict,
    pub upload_title_template: String,
    pub upload_tid: u32,
    pub upload_tags: String,
    pub upload_copyright: u8,
    pub upload_source: String,
    pub upload_account: String,
    pub notify_title_template: String,
    pub notify_body_template: String,
}

impl RuleDraft {
    pub fn new(settings: &Settings) -> Self {
        Self {
            name: String::new(),
            enabled: true,
            event_type: "FileClosed".into(),
            room_id: String::new(),
            title_contains: String::new(),
            action_kind: RuleActionKind::Transcode,
            encode: settings.default_encode.clone(),
            burn_encode: {
                let mut e = settings.default_encode.clone();
                if e.encoder.is_copy() {
                    e = EncodeOptions::default();
                }
                e
            },
            burn_danmaku: settings.default_danmaku.clone(),
            sync_destination: String::new(),
            sync_recursive: true,
            sync_conflict: SyncConflict::Skip,
            upload_title_template: "{title}".into(),
            upload_tid: settings.default_upload.tid,
            upload_tags: settings.default_upload.tags.clone(),
            upload_copyright: 1,
            upload_source: String::new(),
            upload_account: settings.biliup_account.clone(),
            notify_title_template: "录播文件已完成".into(),
            notify_body_template: "{room_name} · {title} · {file_name}".into(),
        }
    }

    pub fn from_rule(rule: &AutomationRule) -> Self {
        let mut draft = Self::new(&Settings::default());
        draft.name = rule.name.clone();
        draft.enabled = rule.enabled;
        draft.event_type = rule.event_type.clone();
        draft.room_id = rule.room_id.map(|r| r.to_string()).unwrap_or_default();
        draft.title_contains = rule.title_contains.clone();
        draft.action_kind = RuleActionKind::from_action(&rule.action);
        match &rule.action {
            RuleAction::Transcode { encode } => draft.encode = encode.clone(),
            RuleAction::Burn { danmaku, encode } => {
                draft.burn_danmaku = danmaku.clone();
                draft.burn_encode = encode.clone();
            }
            RuleAction::Sync { destination, recursive, conflict } => {
                draft.sync_destination = destination.clone();
                draft.sync_recursive = *recursive;
                draft.sync_conflict = *conflict;
            }
            RuleAction::Upload { title_template, tid, tags, copyright, source, account, account_id } => {
                draft.upload_title_template = title_template.clone();
                draft.upload_tid = *tid;
                draft.upload_tags = tags.clone();
                draft.upload_copyright = *copyright;
                draft.upload_source = source.clone();
                draft.upload_account = if account_id.is_empty() { account.clone() } else { account_id.clone() };
            }
            RuleAction::Notify { title_template, body_template } => {
                draft.notify_title_template = title_template.clone();
                draft.notify_body_template = body_template.clone();
            }
        }
        draft
    }

    pub fn to_rule(&self, id: String) -> Result<AutomationRule, String> {
        if self.name.trim().is_empty() {
            return Err("请填写规则名称".into());
        }
        let room_id = if self.room_id.trim().is_empty() {
            None
        } else {
            let value: u32 = self.room_id.trim().parse().map_err(|_| "限定直播间需为数字，留空表示全部直播间".to_string())?;
            if value == 0 {
                return Err("限定直播间号必须大于 0".into());
            }
            Some(value)
        };
        let action = match self.action_kind {
            RuleActionKind::Transcode => RuleAction::Transcode { encode: self.encode.clone() },
            RuleActionKind::Burn => RuleAction::Burn { danmaku: self.burn_danmaku.clone(), encode: self.burn_encode.clone() },
            RuleActionKind::Sync => RuleAction::Sync {
                destination: self.sync_destination.trim().to_string(),
                recursive: self.sync_recursive,
                conflict: self.sync_conflict,
            },
            RuleActionKind::Upload => RuleAction::Upload {
                title_template: self.upload_title_template.trim().to_string(),
                tid: self.upload_tid,
                tags: self.upload_tags.trim().to_string(),
                copyright: self.upload_copyright,
                source: self.upload_source.trim().to_string(),
                account_id: self.upload_account.trim().to_string(),
                account: String::new(),
            },
            RuleActionKind::Notify => RuleAction::Notify {
                title_template: self.notify_title_template.trim().to_string(),
                body_template: self.notify_body_template.trim().to_string(),
            },
        };
        Ok(AutomationRule {
            id,
            name: self.name.trim().to_string(),
            enabled: self.enabled,
            event_type: self.event_type.clone(),
            room_id,
            title_contains: self.title_contains.trim().to_string(),
            action,
            created_at: now(),
        })
    }
}

pub struct AutomationForm {
    pub tab: AutomationTab,
    pub draft: RuleDraft,
    pub editing_id: Option<String>,
}

impl AutomationForm {
    pub fn new(settings: &Settings) -> Self {
        Self {
            tab: AutomationTab::Rules,
            draft: RuleDraft::new(settings),
            editing_id: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Performance,
    Recorder,
    Tools,
    Notifications,
    Backup,
}

pub struct SettingsForm {
    pub tab: SettingsTab,
    pub recorder_tab: usize,
    pub draft: Settings,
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
            draft: settings.clone(),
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
        self.backup_message.clear();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TaskGroup {
    All,
    Active,
    Finished,
    Failed,
}

pub struct TasksForm {
    pub group: TaskGroup,
    pub kind_filter: Option<TaskKind>,
    pub search: String,
    pub selected_id: Option<String>,
}

impl TasksForm {
    pub fn new() -> Self {
        Self {
            group: TaskGroup::All,
            kind_filter: None,
            search: String::new(),
            selected_id: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LibKindFilter {
    All,
    Video,
    Audio,
    Danmaku,
    Subtitle,
    Image,
}

impl LibKindFilter {
    pub const ALL: [(LibKindFilter, &'static str); 6] = [
        (LibKindFilter::All, "全部"),
        (LibKindFilter::Video, "视频"),
        (LibKindFilter::Audio, "音频"),
        (LibKindFilter::Danmaku, "弹幕"),
        (LibKindFilter::Subtitle, "字幕"),
        (LibKindFilter::Image, "图片"),
    ];
    pub fn accepts(self, kind: &str) -> bool {
        match self {
            LibKindFilter::All => true,
            LibKindFilter::Video => kind == "video",
            LibKindFilter::Audio => kind == "audio",
            LibKindFilter::Danmaku => kind == "danmaku",
            LibKindFilter::Subtitle => kind == "subtitle",
            LibKindFilter::Image => kind == "image",
        }
    }
}

#[derive(Clone)]
pub struct TrashUndo {
    pub original: String,
    pub trashed: String,
}

pub struct LibraryForm {
    pub root: String,
    pub recursive: bool,
    pub query: String,
    pub filter: LibKindFilter,
    pub files: Vec<MediaInfo>,
    pub notes: String,
    pub loaded: bool,
    pub selected_path: Option<String>,
    /// Which selection the rename draft was initialized from.
    pub rename_for: Option<String>,
    pub rename_to: String,
    pub rename_error: Option<String>,
    pub rescan_pending: bool,
    pub trash_pending: bool,
    /// Most recent successful trash move in this session, offered as a
    /// one-click restore banner until dismissed or restored.
    pub last_trash: Option<TrashUndo>,
    pub trash_list_open: bool,
    pub trash_entries: Vec<TrashEntry>,
    pub trash_error: Option<String>,
}

impl LibraryForm {
    pub fn new(settings: &Settings) -> Self {
        Self {
            root: settings.output_dir.clone(),
            recursive: true,
            query: String::new(),
            filter: LibKindFilter::All,
            files: Vec::new(),
            notes: String::new(),
            loaded: false,
            selected_path: None,
            rename_for: None,
            rename_to: String::new(),
            rename_error: None,
            rescan_pending: false,
            trash_pending: false,
            last_trash: None,
            trash_list_open: false,
            trash_entries: Vec::new(),
            trash_error: None,
        }
    }
}

/// Shared helper for building a folder path picker key.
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
        let out = render_upload_template_vars("【{{stem}}】{{filename}}-{{now}} | {{yyyy}}-{{MM}}-{{dd}} {{HH}}:{{mm}}:{{ss}} | {{user}} {{unknown}}", Some(file), now);
        let expected = format!(
            "【录播 {{{{now}}}}】录播 {{{{now}}}}.mp4-{} | {}-{}-{} {}:{}:{} | {{{{user}}}} {{{{unknown}}}}",
            now.format("%Y.%m.%d"), now.format("%Y"), now.format("%m"), now.format("%d"), now.format("%H"), now.format("%M"), now.format("%S")
        );
        assert_eq!(out, expected, "unknown room/live tokens stay literal and replacement values are not re-expanded");
        // No selected files: file tokens stay visible, date tokens still work.
        let no_file = render_upload_template_vars("{{filename}}|{{stem}}|{{yyyy}}", None, now);
        assert_eq!(no_file, format!("{{{{filename}}}}|{{{{stem}}}}|{}", now.format("%Y")));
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
            form.covers.get(&1).map(|(url, _)| url.as_str()),
            Some("https://example.invalid/c.jpg"),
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
    fn validate_for_submit_builds_the_right_task_and_follow_up() {
        // Video only → Transcode, auto upload applies to the suggested output.
        let mut video_only = form("C:/rec/a.mp4", "", "C:/out/a-转码.mp4");
        video_only.auto_upload = true;
        let submission = video_only.validate_for_submit().unwrap();
        assert_eq!(submission.flow, CreateFlow::Transcode);
        assert!(matches!(submission.spec, TaskSpec::Transcode(_)));
        assert!(submission.upload.is_some());
        let TaskSpec::Transcode(spec) = submission.spec else { unreachable!() };
        assert_eq!(spec.input, "C:/rec/a.mp4");
        assert_eq!(spec.output, "C:/out/a-转码.mp4");
        assert_eq!(spec.encode, video_only.encode);

        // XML only → DanmakuConvert with the XML input and .ass output; the
        // auto-upload preference is ignored (not applicable).
        let mut xml_only = form("", "C:/rec/a.xml", "C:/out/a.ass");
        xml_only.auto_upload = true;
        let submission = xml_only.validate_for_submit().unwrap();
        assert_eq!(submission.flow, CreateFlow::DanmakuConvert);
        assert!(submission.upload.is_none());
        let TaskSpec::DanmakuConvert(spec) = submission.spec else { unreachable!() };
        assert_eq!(spec.input, "C:/rec/a.xml");
        assert_eq!(spec.output, "C:/out/a.ass");
        assert_eq!(spec.options, xml_only.danmaku);

        // XML-only output must be a .ass file.
        let mut wrong_ext = form("", "C:/rec/a.xml", "C:/out/a.mp4");
        wrong_ext.auto_upload = true;
        assert!(wrong_ext.validate_for_submit().unwrap_err().contains(".ass"));

        // Video + subtitle → Burn; auto upload still applies.
        let mut burn = form("C:/rec/a.mp4", "C:/rec/a.xml", "C:/out/a-成片.mp4");
        burn.auto_upload = true;
        let submission = burn.validate_for_submit().unwrap();
        assert_eq!(submission.flow, CreateFlow::Burn);
        assert!(matches!(submission.spec, TaskSpec::Burn(_)));
        assert!(submission.upload.is_some());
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
        assert!(form.auto_upload);
        assert_eq!(form.encode.encoder, Encoder::Hevc);
        assert_eq!(form.danmaku.font_name, "保留字体");
    }
}
