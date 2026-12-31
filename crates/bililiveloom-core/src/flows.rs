//! Published flows reference producers by immutable ID. Reordering the list
//! never rewires a step. The editor and the scheduler use the same planner.
use crate::models::*;
use serde::{Deserialize, Serialize};
pub mod assets;
pub use assets::Segment;
mod graph;
pub mod render;
#[cfg(test)]
mod tests;
pub use graph::{Outcome, Planned, Results};

pub const SOURCES: [(&str, &str); 6] = [
    ("ffmpeg_internal", "本应用"),
    ("bililive_recorder", "录播姬"),
    ("blrec", "blrec"),
    ("ddtv", "DDTV"),
    ("oneliverec", "oneLiveRec"),
    ("custom", "自定义 Webhook"),
];

pub fn source_label(source: &str) -> &'static str {
    SOURCES
        .iter()
        .find(|(key, _)| *key == source)
        .map_or("其他", |(_, label)| label)
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Task(Box<TaskSpec>),
    Notify {
        channel: String,
        title: String,
        body: String,
    },
}

impl Action {
    pub fn new(kind: Option<TaskKind>) -> Self {
        use TaskKind::*;
        let out = |ext: &str| format!("{{stem}}-{{step}}.{ext}");
        let spec = match kind {
            None => {
                return Self::Notify {
                    channel: String::new(),
                    title: "房间 {room} 处理完成".into(),
                    body: "{stem}".into(),
                };
            }
            Some(Transcode) => TaskSpec::Transcode(TranscodeSpec {
                input: String::new(),
                output: out("mp4"),
                encode: EncodeOptions::default(),
                trim_start: 0.,
                trim_duration: None,
                overwrite: false,
            }),
            Some(Burn) => TaskSpec::Burn(BurnSpec {
                input: String::new(),
                subtitle: String::new(),
                output: out("mp4"),
                encode: EncodeOptions::default(),
                danmaku: DanmakuOptions::default(),
                subtitle_offset_seconds: 0.,
                trim_start: 0.,
                trim_duration: None,
                fonts_dir: String::new(),
                overwrite: false,
                hot_progress_overlay: None,
            }),
            Some(DanmakuConvert) => TaskSpec::DanmakuConvert(DanmakuConvertSpec {
                input: String::new(),
                output: out("ass"),
                options: DanmakuOptions::default(),
                overwrite: false,
            }),
            Some(AudioExtract) => TaskSpec::AudioExtract(AudioExtractSpec {
                input: String::new(),
                output: out("mp3"),
                format: AudioFormat::Mp3,
                bitrate_kbps: None,
                overwrite: false,
            }),
            Some(Repair) => TaskSpec::Repair(RepairSpec {
                output: out("flv"),
                ..Default::default()
            }),
            Some(Merge) => TaskSpec::Merge(MergeSpec {
                inputs: Vec::new(),
                output: out("mp4"),
                encode: None,
                overwrite: false,
            }),
            Some(Clip) => TaskSpec::Clip(ClipSpec {
                input: String::new(),
                output: out("mp4"),
                start_seconds: 0.,
                duration_seconds: Some(30.),
                encode: None,
                overwrite: false,
            }),
            Some(HotProgress) => TaskSpec::HotProgress(HotProgressSpec {
                input: String::new(),
                output: out("png"),
                width: 1280,
                height: 60,
                interval_seconds: 10.,
                duration_seconds: 3600.,
                color: "#4080FF".into(),
                fill_color: "#DCEAFF".into(),
                overwrite: false,
            }),
            Some(Download) => TaskSpec::Download(DownloadSpec {
                url: String::new(),
                output_dir: String::new(),
                account: String::new(),
                account_id: ANONYMOUS_ACCOUNT_ID.into(),
                quality: "best".into(),
                all_pages: false,
                audio_only: false,
                cover_only: false,
                subtitle_only: false,
                subtitle_lang: String::new(),
                pages: String::new(),
            }),
            Some(Upload) => TaskSpec::Upload(
                serde_json::from_value(serde_json::json!({"files":[],"title":"{stem}"}))
                    .expect("upload defaults"),
            ),
            Some(Sync) => TaskSpec::Sync(SyncSpec {
                source: String::new(),
                additional_sources: vec![],
                retry_skip_sources: vec![],
                directory_target: true,
                destination: String::new(),
                recursive: true,
                conflict: SyncConflict::Skip,
            }),
            Some(Webdav) => TaskSpec::Webdav(WebDavSpec {
                use_environment_password: false,
                ..Default::default()
            }),
        };
        Self::Task(Box::new(spec))
    }

    pub fn kind(&self) -> Option<TaskKind> {
        match self {
            Self::Task(spec) => Some(spec.kind()),
            Self::Notify { .. } => None,
        }
    }
    pub fn label(&self) -> &'static str {
        self.kind().map_or("通知", TaskKind::label)
    }
    pub fn local(&self) -> bool {
        match self {
            Self::Task(spec) => !matches!(
                **spec,
                TaskSpec::Webdav(_) | TaskSpec::Upload(_) | TaskSpec::Download(_)
            ),
            Self::Notify { channel, .. } => channel.is_empty(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub source: String,
    pub room_id: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    Video,
    Xml,
    Cover,
    File(String),
    Output(String),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Gate {
    Success,
    WithXml,
    WithoutXml,
    Any,
    Failure,
    Finished,
}
impl Gate {
    pub const ALL: [(Self, &'static str); 6] = [
        (Self::Success, "全部成功"),
        (Self::WithXml, "有弹幕时"),
        (Self::WithoutXml, "无弹幕时"),
        (Self::Any, "任一分支可用"),
        (Self::Failure, "有步骤失败"),
        (Self::Finished, "全部结束"),
    ];
}

/// The source at the time of application. Execution only reads the task
/// parameters, never the live library. Comparing them with this snapshot
/// also restores the modified marker after loading an edited draft.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppliedPreset<T> {
    pub id: String,
    pub name: String,
    pub snapshot: T,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StepPresets {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encode: Option<AppliedPreset<EncodeOptions>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub danmaku: Option<AppliedPreset<DanmakuOptions>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upload: Option<AppliedPreset<UploadTemplate>>,
}

/// The task contains the frozen non-secret settings, never a second editable destination.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SynchronizerBinding {
    pub id: String,
    pub name: String,
}

impl SynchronizerBinding {
    pub fn apply(preset: &SynchronizerPreset, action: &mut Action) -> Result<Self, String> {
        if preset.id.is_empty() { return Err("请先保存同步器".into()); }
        *action = Action::Task(Box::new(preset.task(vec![String::new()])?));
        Ok(Self { id: preset.id.clone(), name: preset.name.clone() })
    }
    pub fn resolve<'a>(&self, presets: &'a [SynchronizerPreset], action: &Action) -> Result<&'a SynchronizerPreset, String> {
        let preset = presets.iter().find(|p| p.id == self.id)
            .ok_or_else(|| format!("同步器「{}」不可用，请重新选择", self.name))?;
        let current = preset.task(vec![String::new()])?;
        if !matches!(action, Action::Task(t) if **t == current) {
            return Err(format!("同步器「{}」配置已变化，请确认目标并重新绑定", preset.name));
        }
        Ok(preset)
    }
}

/// Stored independently of the source project. The list order is the
/// output order for each bound video.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClipRange {
    pub name: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clip_ranges: Vec<ClipRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synchronizer: Option<SynchronizerBinding>,
    #[serde(default)]
    pub cover_required: bool,
    #[serde(default)]
    pub presets: StepPresets,
    pub clip_project: String,
    pub id: String,
    pub name: String,
    pub action: Action,
    pub inputs: Vec<Input>,
    pub after: Vec<String>,
    pub gate: Gate,
    pub retries: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Flow {
    pub id: String,
    pub name: String,
    pub targets: Vec<Target>,
    pub whole: bool,
    pub title_filter: String,
    pub minimum_mib: u32,
    pub steps: Vec<Step>,
    pub limit: usize,
    pub window: Option<DailyWindow>,
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Flow {
    pub fn new(name: &str) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            targets: vec![],
            whole: false,
            title_filter: String::new(),
            minimum_mib: 0,
            steps: vec![],
            limit: 0,
            window: None,
        }
    }
    pub fn matches(&self, source: &str, room: u32, title: &str, bytes: u64) -> bool {
        self.targets
            .iter()
            .any(|t| t.source == source && t.room_id == room)
            && title.contains(self.title_filter.trim())
            && bytes >= (u64::from(self.minimum_mib) << 20)
    }
    pub fn step(&self, id: &str) -> Option<&Step> {
        self.steps.iter().find(|s| s.id == id)
    }
    pub fn add(&mut self, kind: Option<TaskKind>) -> String {
        use TaskKind::*;
        let action = Action::new(kind);
        let mut after = Vec::new();
        let video = || {
            self.steps
                .iter()
                .rev()
                .find(|s| {
                    matches!(
                        s.action.kind(),
                        Some(Transcode | Clip | Burn | Repair | Merge)
                    )
                })
                .map_or(Input::Video, |s| Input::Output(s.id.clone()))
        };
        let inputs = match kind {
            None | Some(Download) => {
                if let Some(last) = self.steps.last() {
                    after.push(last.id.clone())
                }
                vec![]
            }
            Some(HotProgress | DanmakuConvert) => vec![Input::Xml],
            Some(Burn) => vec![
                video(),
                self.steps
                    .iter()
                    .rev()
                    .find(|s| s.action.kind() == Some(DanmakuConvert))
                    .map_or(Input::Xml, |s| Input::Output(s.id.clone())),
            ],
            Some(Sync | Webdav) => vec![
                self.steps
                    .last()
                    .filter(|s| s.action.kind().is_some())
                    .map_or(Input::Video, |s| Input::Output(s.id.clone())),
            ],
            _ => vec![video()],
        };
        let id = new_id();
        self.steps.push(Step {
            synchronizer: None,
            cover_required: false,
            presets: StepPresets::default(),
            id: id.clone(),
            name: action.label().into(),
            action,
            inputs,
            after,
            gate: Gate::Success,
            retries: 0,
            clip_project: String::new(),
            clip_ranges: vec![],
        });
        id
    }
    pub fn local(&self) -> bool {
        self.steps.iter().all(|s| s.action.local())
    }
    pub fn needs_xml(&self) -> bool {
        self.steps.iter().any(|s| {
            s.inputs.contains(&Input::Xml) || matches!(s.gate, Gate::WithXml | Gate::WithoutXml)
        })
    }

    pub fn check_synchronizers(&self, presets: &[SynchronizerPreset]) -> Result<(), String> {
        for step in &self.steps {
            step.check_synchronizer(presets).map_err(|e| format!("{} · {e}", step.name))?;
        }
        Ok(())
    }
}
