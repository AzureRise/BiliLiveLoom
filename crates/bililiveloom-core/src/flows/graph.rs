use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Success(Vec<String>),
    Failed(String),
    Skipped(String),
}
impl Outcome {
    pub fn description(&self) -> String {
        match self {
            Self::Success(v) if v.is_empty() => "完成".into(),
            Self::Success(v) => format!("完成 · {} 项", v.len()),
            Self::Failed(why) => format!("失败 · {why}"),
            Self::Skipped(why) => format!("跳过 · {why}"),
        }
    }
}

pub type Results = BTreeMap<String, Outcome>;

impl Step {
    pub fn is_sync(&self) -> bool {
        matches!(self.action.kind(), Some(TaskKind::Sync | TaskKind::Webdav))
    }
    pub fn check_synchronizer(&self, presets: &[SynchronizerPreset]) -> Result<(), String> {
        if self.is_sync() {
            self.synchronizer
                .as_ref()
                .ok_or("请选择同步器")?
                .resolve(presets, &self.action)?;
            if let Action::Task(task) = &self.action
                && matches!(task.as_ref(), TaskSpec::Sync(s) if s.conflict==crate::SyncConflict::Overwrite)
            {
                return Err("自动化不可覆盖已有文件，请复制同步器并改为跳过或重命名".into());
            }
        }
        Ok(())
    }

    pub fn dependencies(&self) -> BTreeSet<&str> {
        self.after
            .iter()
            .map(String::as_str)
            .chain(self.inputs.iter().filter_map(|input| {
                if let Input::Output(id) = input {
                    Some(id.as_str())
                } else {
                    None
                }
            }))
            .collect()
    }
    pub fn many(&self) -> bool {
        matches!(
            self.action.kind(),
            Some(TaskKind::Merge | TaskKind::Sync | TaskKind::Webdav | TaskKind::Upload)
        )
    }
    pub fn accepts(&self, idx: usize, media: &str) -> bool {
        use TaskKind::*;
        match self.action.kind() {
            Some(Sync | Webdav) => media != "回执",
            Some(Burn) if idx == 1 => matches!(media, "字幕" | "弹幕"),
            Some(DanmakuConvert) => media == "弹幕",
            Some(HotProgress) => matches!(media, "弹幕" | "字幕"),
            _ => media == "视频",
        }
    }
    pub fn media(&self) -> &'static str {
        match &self.action {
            Action::Task(spec) => match &**spec {
                TaskSpec::DanmakuConvert(_) => "字幕",
                TaskSpec::AudioExtract(_) => "音频",
                TaskSpec::HotProgress(_) => "图片",
                TaskSpec::Download(s) if s.cover_only => "图片",
                TaskSpec::Download(s) if s.subtitle_only => "字幕",
                TaskSpec::Download(s) if s.audio_only => "音频",
                TaskSpec::Upload(_) | TaskSpec::Sync(_) | TaskSpec::Webdav(_) => "回执",
                _ => "视频",
            },
            _ => "回执",
        }
    }
}

fn file_media(path: &str) -> &'static str {
    match extension_lower(path).as_str() {
        "xml" => "弹幕",
        "ass" | "ssa" | "srt" => "字幕",
        "jpg" | "jpeg" | "png" | "webp" => "图片",
        "mp3" | "flac" | "m4a" | "wav" | "opus" | "aac" => "音频",
        ext if crate::media::VIDEO_EXTENSIONS.contains(&ext) => "视频",
        _ => "其他",
    }
}

impl Flow {
    pub fn order(&self) -> Result<Vec<usize>, String> {
        if self.name.trim().is_empty() {
            return Err("请填写流程名称".into());
        }
        if self.targets.is_empty()
            || self
                .targets
                .iter()
                .any(|t| t.room_id == 0 || !SOURCES.iter().any(|s| s.0 == t.source))
        {
            return Err("请添加有效的来源和房间号".into());
        }
        if self.steps.is_empty() {
            return Err("至少添加一个步骤".into());
        }
        if self.steps.len() > 128 {
            return Err("单条流程最多 128 个步骤".into());
        }
        if self
            .window
            .is_some_and(|w| w.start >= 1440 || w.end >= 1440 || w.start == w.end)
        {
            return Err("处理时段无效".into());
        }
        let mut ids = BTreeSet::new();
        for step in &self.steps {
            if step.id.is_empty() || !ids.insert(&step.id) {
                return Err("步骤标识重复".into());
            }
            if step.name.trim().is_empty() {
                return Err("请填写步骤名称".into());
            }
            let error = |s: &str| format!("{} · {s}", step.name);
            if step.dependencies().iter().any(|id| self.step(id).is_none()) {
                return Err(error("引用的步骤已删除，请重新选择"));
            }
            let n = step.inputs.len();
            let kind = step.action.kind();
            use TaskKind::*;
            let count_ok = match kind {
                Some(Burn) => n == 2,
                Some(Download) | None => n == 0,
                _ if step.many() => n > 0,
                _ => n == 1,
            };
            if !count_ok {
                return Err(error("请检查输入数量"));
            }
            if !step.clip_project.trim().is_empty() && kind != Some(Clip) {
                return Err(error("只有切片可以绑定工程"));
            }
            for (idx, input) in step.inputs.iter().enumerate() {
                let media = match input {
                    Input::Video => "视频",
                    Input::Xml => "弹幕",
                    Input::Cover if step.is_sync() => "直播封面",
                    Input::Cover => return Err(error("直播封面只可用作同步素材")),
                    Input::File(path) if path.trim().is_empty() => {
                        return Err(error("请填写固定路径"));
                    }
                    Input::File(path) => file_media(path),
                    Input::Output(id) => self.step(id).unwrap().media(),
                };
                if !step.accepts(idx, media) {
                    return Err(error(&format!("输入 {} 不接受{media}", idx + 1)));
                }
            }
        }
        let mut order = vec![];
        let mut ready = BTreeSet::new();
        while order.len() < self.steps.len() {
            let next = self.steps.iter().enumerate().find(|(_, s)| {
                !ready.contains(s.id.as_str()) && s.dependencies().is_subset(&ready)
            });
            let Some((i, s)) = next else {
                let culprit = self
                    .steps
                    .iter()
                    .find(|s| !ready.contains(s.id.as_str()))
                    .unwrap();
                return Err(format!(
                    "{} · 存在循环依赖，请检查输入和等待步骤",
                    culprit.name
                ));
            };
            order.push(i);
            ready.insert(s.id.as_str());
        }
        Ok(order)
    }

    // File resolution, probing and task execution happen only on the worker.
    pub fn simulate(
        &self,
        room: u32,
        segments: &[Segment],
        root: &Path,
    ) -> Result<Vec<String>, String> {
        let mut results = Results::new();
        let mut rows = Vec::new();
        let mut outputs = BTreeSet::new();
        for index in self.order()? {
            let step = &self.steps[index];
            let result = step
                .prepare(&results, segments, room, root, true, None)
                .map_err(|e| format!("{} · {e}", step.name))?;
            match result {
                Planned::Skip(why) => {
                    rows.push(format!("{} · 跳过 · {why}", step.name));
                    results.insert(step.id.clone(), Outcome::Skipped(why));
                }
                Planned::Start(actions) => {
                    let mut files = Vec::new();
                    for action in &actions {
                        let Action::Task(task) = action else { continue };
                        if let Some(path) = task
                            .output_path()
                            .filter(|_| !matches!(**task, TaskSpec::Download(_)))
                        {
                            if !outputs.insert(path.to_lowercase()) {
                                return Err(format!("{} · 与其他步骤输出重名 {path}", step.name));
                            }
                            files.push(path.to_owned());
                        } else if let TaskSpec::Download(d) = &**task {
                            files.push(
                                Path::new(&d.output_dir)
                                    .join(format!(
                                        "样例.{}",
                                        if d.audio_only {
                                            "m4a"
                                        } else if d.cover_only {
                                            "jpg"
                                        } else if d.subtitle_only {
                                            "srt"
                                        } else {
                                            "mp4"
                                        }
                                    ))
                                    .display()
                                    .to_string(),
                            );
                        }
                    }
                    let preview = files
                        .first()
                        .map_or(String::new(), |file| format!(" · {file}"));
                    let sync = match actions.first() {
                        Some(Action::Task(t)) => match &**t {
                            TaskSpec::Sync(s) => Some((&s.source, &s.additional_sources)),
                            TaskSpec::Webdav(s) => Some((&s.source, &s.additional_sources)),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some((first, others)) = sync {
                        let names = std::iter::once(first)
                            .chain(others)
                            .map(|s| {
                                Path::new(s)
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                            })
                            .collect::<Vec<_>>()
                            .join("、");
                        rows.push(format!(
                            "{} · {} 个文件 · {names}",
                            step.name,
                            others.len() + 1
                        ));
                    } else {
                        rows.push(format!("{} · {} 项{preview}", step.name, actions.len()));
                    }
                    results.insert(step.id.clone(), Outcome::Success(files));
                }
            }
        }
        Ok(rows)
    }
}

pub enum Planned {
    Skip(String),
    Start(Vec<Action>),
}

impl Step {
    pub(crate) fn skip_reason(
        &self,
        results: &Results,
        segments: &[Segment],
    ) -> Result<Option<String>, String> {
        let deps = self.dependencies();
        if deps.iter().any(|&id| !results.contains_key(id)) {
            return Err("上游尚未完成".into());
        }
        let good = deps
            .iter()
            .filter(|&&id| matches!(results[id], Outcome::Success(_)))
            .count();
        let all = good == deps.len();
        let has_xml = !segments.is_empty() && segments.iter().all(|s| s.xml.is_some());
        let run = match self.gate {
            Gate::Success => all,
            Gate::WithXml => all && has_xml,
            Gate::WithoutXml => all && !has_xml,
            Gate::Any => good > 0 || deps.is_empty(),
            Gate::Failure => deps
                .iter()
                .any(|&id| matches!(results[id], Outcome::Failed(_))),
            Gate::Finished => true,
        };
        Ok((!run).then(|| {
            if all {
                "未满足执行条件"
            } else {
                "上游未成功或分支未命中"
            }
            .to_owned()
        }))
    }

    pub fn prepare(
        &self,
        results: &Results,
        segments: &[Segment],
        room: u32,
        root: &Path,
        simulation: bool,
        ffprobe: Option<&Path>,
    ) -> Result<Planned, String> {
        if let Some(reason) = self.skip_reason(results, segments)? {
            return Ok(Planned::Skip(reason));
        }
        let videos: Vec<_> = segments.iter().map(|s| s.video.clone()).collect();
        let mut groups = Vec::new();
        for input in &self.inputs {
            let paths = match input {
                Input::Video => videos.clone(),
                Input::Cover => {
                    let mut covers = Vec::new();
                    for segment in segments {
                        if let Some(path) = &segment.cover {
                            if !covers.contains(path) {
                                covers.push(path.clone());
                            }
                        }
                    }
                    if covers.is_empty() {
                        if self.cover_required {
                            return Err("未找到本场直播封面".into());
                        }
                        continue;
                    }
                    covers
                }
                Input::Xml => segments
                    .iter()
                    .map(|s| s.xml.clone().ok_or("缺少已封口的同名 XML"))
                    .collect::<Result<Vec<_>, _>>()?,
                Input::File(path) => vec![path.clone()],
                Input::Output(id) => match &results[id] {
                    Outcome::Success(paths) => paths.clone(),
                    _ if self.gate == Gate::Any => continue,
                    _ => return Err("所选上游没有可用产物".into()),
                },
            };
            if paths.is_empty() {
                return Err("没有可用输入".into());
            }
            groups.push(paths);
        }
        let mut inputs = if self.action.kind() == Some(TaskKind::Burn) {
            if groups.len() != 2 || groups[0].len() != groups[1].len() {
                return Err("视频与字幕数量不一致，无法一一配对".into());
            }
            let sub = groups.pop().unwrap();
            groups
                .pop()
                .unwrap()
                .into_iter()
                .zip(sub)
                .flat_map(|(a, b)| [a, b])
                .collect::<Vec<_>>()
        } else {
            groups.into_iter().flatten().collect()
        };
        if self.is_sync() {
            let mut seen = BTreeSet::new();
            inputs.retain(|file| {
                seen.insert(if cfg!(windows) {
                    file.to_lowercase()
                } else {
                    file.clone()
                })
            });
            if inputs.is_empty() {
                return Ok(Planned::Skip("没有可同步的直播封面".into()));
            }
        }
        let actions =
            super::render::render(self, &inputs, room, &videos, root, simulation, ffprobe)?;
        if actions.is_empty() {
            return Err("没有可执行的任务".into());
        }
        Ok(Planned::Start(actions))
    }
}
