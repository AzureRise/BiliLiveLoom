//! Expand one step to detached task specifications. Simulation never opens a
//! project, probes a video, starts a process or contacts a remote service.
use super::{Action, Step};
use crate::clip_project::{Project, Segment, Video, micros};
use crate::models::{TaskKind, TaskSpec, validate_spec};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

struct Variables<'a> {
    step: &'a str,
    room: u32,
    index: usize,
    source: &'a str,
}

impl Variables<'_> {
    fn expand(&self, template: &str) -> String {
        let stem = Path::new(self.source)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        // Expand the source last, so a literal "{room}" in a filename cannot
        // turn into another template token.
        template
            .replace("{step}", self.step)
            .replace("{room}", &self.room.to_string())
            .replace("{index}", &self.index.to_string())
            .replace("{stem}", stem)
    }

    fn upload_text(&self, template: &str) -> Result<String, String> {
        let file = Path::new(self.source);
        let filename = file.file_name().unwrap_or_default().to_string_lossy();
        let stem = file.file_stem().unwrap_or_default().to_string_lossy();
        let mut rendered = String::new();
        let mut tail = template;
        while let Some(at) = tail.find('{') {
            rendered.push_str(&tail[..at]);
            tail = &tail[at..];
            if let Some(rest) = tail.strip_prefix("{{") {
                if let Some((name, rest)) = rest.split_once("}}") {
                    match name {
                        "filename" => rendered.push_str(&filename),
                        "stem" => rendered.push_str(&stem),
                        "roomId" => rendered.push_str(&self.room.to_string()),
                        "index" => rendered.push_str(&self.index.to_string()),
                        _ => return Err(format!("流程缺少投稿变量「{name}」的值，请改用文件名、分 P 序号或房间号")),
                    }
                    tail = rest;
                    continue;
                }
            }
            if let Some((name, rest)) = tail[1..].split_once('}') {
                match name {
                    "step" => rendered.push_str(self.step),
                    "room" => rendered.push_str(&self.room.to_string()),
                    "index" => rendered.push_str(&self.index.to_string()),
                    "stem" => rendered.push_str(&stem),
                    _ => { rendered.push('{'); tail = &tail[1..]; continue; }
                }
                tail = rest;
            } else {
                rendered.push_str(tail);
                return Ok(rendered);
            }
        }
        rendered.push_str(tail);
        Ok(rendered)
    }

    fn path(&self, template: &str, root: &Path) -> Result<String, String> {
        if template.trim().is_empty() {
            return Err("路径模板不能为空".into());
        }
        let expanded = self.expand(template.trim());
        let path = Path::new(&expanded);
        if path.components().any(|part| part == Component::ParentDir)
            || (!path.is_absolute()
                && (path.has_root() || matches!(path.components().next(), Some(Component::Prefix(_)))))
        {
            return Err("路径模板不能使用上级目录或不完整的驱动器路径".into());
        }
        Ok(root.join(path).to_string_lossy().into_owned())
    }
}

fn key(path: &str) -> String {
    // Simulation can contain paths that do not exist yet.
    let normalized: PathBuf = Path::new(path).components().collect();
    let text = normalized.to_string_lossy();
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.into_owned()
    }
}

fn step_token(id: &str) -> Result<String, String> {
    if id.is_empty() || id.len() > 96 {
        return Err("步骤标识无效".into());
    }
    if let Ok(uuid) = uuid::Uuid::parse_str(id) {
        if uuid.to_string() == id {
            return Ok(uuid.simple().to_string());
        }
    }
    // Lossless fallback for imported non-UUID IDs. No path separators, reserved
    // names, case aliases, or shortened common prefixes.
    let mut token = String::from("s");
    for byte in id.bytes() {
        use std::fmt::Write;
        let _ = write!(token, "{byte:02x}");
    }
    Ok(token)
}

pub fn render(
    step: &Step,
    inputs: &[String],
    room: u32,
    originals: &[String],
    root: &Path,
    simulation: bool,
    ffprobe: Option<&Path>,
) -> Result<Vec<Action>, String> {
    if !simulation && !step.action.local() {
        return Err("下载、投稿、WebDAV 和外部通知目前仅支持模拟".into());
    }
    let token = step_token(&step.id)?;
    let source = inputs.first().or_else(|| originals.first()).map_or("", String::as_str);
    let first = Variables {
        step: &token,
        room,
        index: 1,
        source,
    };
    let template = match &step.action {
        Action::Notify { channel, title, body } => {
            let title = first.expand(title);
            let body = first.expand(body);
            if title.trim().is_empty() {
                return Err("通知标题不能为空".into());
            }
            return Ok(vec![Action::Notify {
                channel: channel.clone(),
                title,
                body,
            }]);
        }
        Action::Task(spec) => spec.as_ref(),
    };
    let kind = template.kind();
    if kind != TaskKind::Download && (inputs.is_empty() || inputs.iter().any(|s| s.trim().is_empty())) {
        return Err(format!("{}缺少输入文件", kind.label()));
    }
    if kind == TaskKind::Burn && inputs.len() % 2 != 0 {
        return Err("每个视频都需要一份对应的弹幕或字幕".into());
    }
    if (!step.clip_project.trim().is_empty() || !step.clip_ranges.is_empty()) && kind != TaskKind::Clip {
        return Err("只有切片步骤可以绑定工程".into());
    }
    let jobs = match kind {
        TaskKind::Merge | TaskKind::Sync | TaskKind::Webdav | TaskKind::Upload | TaskKind::Download => 1,
        TaskKind::Burn => inputs.len() / 2,
        _ => inputs.len(),
    };
    let mut rendered = Vec::new();
    for index in 0..jobs {
        let at = if kind == TaskKind::Burn { index * 2 } else { index };
        let input = inputs.get(at).map_or(source, String::as_str);
        let vars = Variables {
            step: &token,
            room,
            index: index + 1,
            source: input,
        };
        let bind = |target: &mut String, output: &mut String, overwrite: &mut bool| -> Result<(), String> {
            *target = input.to_owned();
            *output = vars.path(output, root)?;
            *overwrite = false;
            Ok(())
        };
        let mut spec = template.clone();
        match &mut spec {
            TaskSpec::Transcode(s) => bind(&mut s.input, &mut s.output, &mut s.overwrite)?,
            TaskSpec::AudioExtract(s) => bind(&mut s.input, &mut s.output, &mut s.overwrite)?,
            TaskSpec::Repair(s) => bind(&mut s.input, &mut s.output, &mut s.overwrite)?,
            TaskSpec::HotProgress(s) => bind(&mut s.input, &mut s.output, &mut s.overwrite)?,
            TaskSpec::DanmakuConvert(s) => bind(&mut s.input, &mut s.output, &mut s.overwrite)?,
            TaskSpec::Burn(s) => {
                bind(&mut s.input, &mut s.output, &mut s.overwrite)?;
                s.subtitle.clone_from(&inputs[at + 1]);
            }
            TaskSpec::Clip(s) => {
                bind(&mut s.input, &mut s.output, &mut s.overwrite)?;
                let video_path = Path::new(input);
                let media = if simulation {
                    None
                } else {
                    let media = Video::probe(ffprobe.ok_or("切片需要 FFprobe 核对时长和轨道")?, video_path)?;
                    if media.video_tracks > 1 || media.audio_tracks > 1 || media.subtitle_tracks > 0 {
                        return Err("多轨素材需先在切片页确认保留的轨道".into());
                    }
                    Some(media)
                };
                if !step.clip_project.trim().is_empty() {
                    if let Some(media) = &media {
                        let folder = video_path.parent().unwrap_or_else(|| Path::new("."));
                        let path = vars.path(&step.clip_project, folder)?;
                        let project = Project::load(Path::new(&path))?;
                        if !matches!(project.version, 1 | 2) {
                            return Err("未知工程版本，请先在切片页另存".into());
                        }
                        let bound = project.nearby_video().ok_or("切片工程缺少可核对的源视频")?;
                        if bound.canonicalize().map_err(|e| e.to_string())?
                            != video_path.canonicalize().map_err(|e| e.to_string())?
                        {
                            return Err("切片工程与流程输入视频不匹配".into());
                        }
                        let clips = project.plan(media, Path::new(&s.output), s.encode.clone())?;
                        if project.changed() {
                            return Err("切片工程在读取时发生变化，请重新核对".into());
                        }
                        rendered.extend(clips.into_iter().map(TaskSpec::Clip));
                        continue;
                    }
                    s.start_seconds = 0.;
                    s.duration_seconds = Some(10.);
                } else if !step.clip_ranges.is_empty() {
                    let mut project = Project::default();
                    for range in &step.clip_ranges {
                        let mut segment = Segment::new(micros(range.start)?, Some(micros(range.end)?));
                        segment.name.clone_from(&range.name);
                        project.segments.push(segment);
                    }
                    let output = Path::new(&s.output);
                    let clips = match media {
                        Some(media) => project.plan(&media, output, s.encode.clone())?,
                        None => project.plan_ranges(video_path, None, output, s.encode.clone())?,
                    };
                    rendered.extend(clips.into_iter().map(TaskSpec::Clip));
                    continue;
                }
            }
            TaskSpec::Merge(s) => {
                s.inputs = inputs.to_vec();
                s.output = vars.path(&s.output, root)?;
                s.overwrite = false;
            }
            TaskSpec::Sync(s) => {
                s.source = input.to_owned();
                s.additional_sources = inputs[1..].to_vec();
                s.retry_skip_sources.clear();
                // Bound synchronizers own their destination, just as in manual sync.
                if step.synchronizer.is_none() {
                    s.destination = vars.path(&s.destination, root)?;
                }
                if s.conflict == crate::SyncConflict::Overwrite {
                    return Err("流程同步不允许覆盖已有文件，请选择跳过或重命名".into());
                }
            }
            TaskSpec::Webdav(s) => {
                s.source = input.to_owned();
                s.additional_sources = inputs[1..].to_vec();
                s.retry_skip_sources.clear();
                if step.synchronizer.is_none() { s.remote_dir = vars.expand(&s.remote_dir); }
            }
            TaskSpec::Upload(s) => {
                s.files = inputs.to_vec();
                if s.append_only || !s.append_to.trim().is_empty() {
                    // The editor keeps the new-post draft intact when switching
                    // modes. Materialize only append-specific fields here.
                    s.append_only = true;
                    s.title.clear();
                    s.desc.clear();
                    s.dynamic.clear();
                    s.tags.clear();
                    s.cover.clear();
                    s.source.clear();
                    s.dtime = 0;
                    s.no_reprint = false;
                    s.only_self = false;
                    s.dolby = false;
                    s.hires = false;
                    s.up_selection_reply = false;
                    s.up_close_reply = false;
                    s.up_close_danmu = false;
                    s.no_watermark = false;
                    s.post = Default::default();
                    s.part_titles.clear();
                    rendered.push(spec);
                    continue;
                }
                s.title = vars.upload_text(&s.title)?;
                s.desc = vars.upload_text(&s.desc)?;
                s.tags = vars.upload_text(&s.tags)?;
                s.dynamic = vars.upload_text(&s.dynamic)?;
                if !s.part_titles.is_empty() {
                    if s.part_titles.len() != 1 && s.part_titles.len() != inputs.len() {
                        return Err("请提供一条通用分 P 标题模板，或为每个视频分别填写标题".into());
                    }
                    s.part_titles = inputs
                        .iter()
                        .enumerate()
                        .map(|(i, file)| {
                            let part = Variables {
                                step: &token,
                                room,
                                index: i + 1,
                                source: file,
                            };
                            part.upload_text(&s.part_titles[if s.part_titles.len() == 1 { 0 } else { i }])
                        })
                        .collect::<Result<_,_>>()?;
                }
            }
            TaskSpec::Download(s) => {
                s.url = vars.expand(&s.url);
                s.output_dir = vars.path(&s.output_dir, root)?;
            }
        }
        rendered.push(spec);
    }
    let protected: HashSet<_> = inputs.iter().chain(originals).map(|name| key(name)).collect();
    let mut outputs = HashSet::new();
    for spec in &rendered {
        validate_spec(spec)?;
        if let Some(path) = spec.output_path() {
            let target = key(path);
            if protected.contains(&target) {
                return Err(format!("输出不能覆盖源文件：{path}"));
            }
            if !outputs.insert(target) {
                return Err(format!("输出重名，请在模板中加入 {{index}}：{path}"));
            }
        }
    }
    Ok(rendered.into_iter().map(|spec| Action::Task(Box::new(spec))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flows::Flow;
    fn step(kind: Option<TaskKind>) -> Step {
        let mut flow = Flow::new("测试");
        flow.add(kind);
        flow.steps.pop().unwrap()
    }
    fn sample(step: &Step, names: &[&str], simulation: bool) -> Result<Vec<Action>, String> {
        let names: Vec<_> = names.iter().map(|s| s.to_string()).collect();
        render(
            step,
            &names,
            123,
            &["原片.flv".into()],
            Path::new("输出"),
            simulation,
            None,
        )
    }
    fn spec(action: &Action) -> &TaskSpec {
        let Action::Task(s) = action else { panic!() };
        s
    }

    #[test]
    fn ordered_burn_pairs_and_single_aggregate_steps() {
        let burn = step(Some(TaskKind::Burn));
        assert!(sample(&burn, &["a.flv"], false).is_err());
        let actions = sample(&burn, &["a.flv", "a.xml", "b.flv", "b.ass"], false).unwrap();
        assert_eq!(actions.len(), 2);
        let TaskSpec::Burn(b) = spec(&actions[1]) else { panic!() };
        assert_eq!((&*b.input, &*b.subtitle), ("b.flv", "b.ass"));
        assert!(!b.overwrite);
        let merge = sample(&step(Some(TaskKind::Merge)), &["b.mp4", "a.mp4"], false).unwrap();
        let TaskSpec::Merge(m) = spec(&merge[0]) else { panic!() };
        assert_eq!(m.inputs, ["b.mp4", "a.mp4"]);
        let mut sync = step(Some(TaskKind::Sync));
        if let Action::Task(s) = &mut sync.action {
            let TaskSpec::Sync(s) = s.as_mut() else { panic!() };
            s.destination = "归档/{room}".into();
        }
        let actions = sample(&sync, &["b.mp4", "a.mp4"], false).unwrap();
        let TaskSpec::Sync(s) = spec(&actions[0]) else { panic!() };
        assert_eq!(s.source, "b.mp4");
        assert_eq!(s.additional_sources, ["a.mp4"]);
        assert!(s.destination.ends_with("123"));
    }

    #[test]
    fn upload_presets_expand_manual_variables_once_and_append_omits_metadata() {
        let mut step = step(Some(TaskKind::Upload));
        if let Action::Task(s) = &mut step.action {
            let TaskSpec::Upload(u) = s.as_mut() else { panic!() };
            u.title = "{{roomId}} · {{stem}}".into();
            u.part_titles = vec!["{{index}} · {{filename}}".into()];
            u.only_self = true;
        }
        let jobs = sample(&step, &["{index}.mp4", "a.mp4"], true).unwrap();
        let TaskSpec::Upload(u) = spec(&jobs[0]) else { panic!() };
        assert_eq!(u.title, "123 · {index}");
        assert_eq!(u.part_titles, ["1 · {index}.mp4","2 · a.mp4"]);
        if let Action::Task(s) = &mut step.action {
            let TaskSpec::Upload(u) = s.as_mut() else { panic!() };
            u.append_only = true;
            u.append_to = "av170001".into();
        }
        let jobs = sample(&step, &["a.mp4"], true).unwrap();
        let TaskSpec::Upload(u) = spec(&jobs[0]) else { panic!() };
        assert!(u.title.is_empty() && u.part_titles.is_empty() && !u.only_self);
    }

    #[test]
    fn upload_templates_preserve_order_and_external_actions_require_simulation() {
        let mut upload = step(Some(TaskKind::Upload));
        if let Action::Task(s) = &mut upload.action {
            let TaskSpec::Upload(u) = s.as_mut() else { panic!() };
            u.part_titles = vec!["{room}-{index}-{stem}".into()];
            u.tid = 171;
            u.copyright = 1;
            u.submit = "app".into();
        }
        assert!(sample(&upload, &["a.mp4"], false).is_err());
        let actions = sample(&upload, &["b.mp4", "a.mp4"], true).unwrap();
        let TaskSpec::Upload(u) = spec(&actions[0]) else {
            panic!()
        };
        assert_eq!(u.part_titles, ["123-1-b", "123-2-a"]);
        assert_eq!(u.files, ["b.mp4", "a.mp4"]);
        let mut notify = step(None);
        assert!(matches!(&sample(&notify, &[], false).unwrap()[0], Action::Notify { body, .. } if body == "原片"));
        if let Action::Notify { channel, .. } = &mut notify.action {
            *channel = "test".into();
        }
        assert!(sample(&notify, &[], false).is_err());
    }

    #[test]
    fn inline_intervals_are_ordered_per_video_and_checked_offline() {
        use crate::flows::ClipRange;
        let mut clip = step(Some(TaskKind::Clip));
        clip.clip_ranges = vec![
            ClipRange { name: "尾声".into(), start: 21.5, end: 30. },
            ClipRange { name: "开场".into(), start: 0., end: 9. },
        ];
        let jobs = sample(&clip, &["a.mp4", "b.mp4"], true).unwrap();
        assert_eq!(jobs.len(), 4);
        for (i, job) in jobs.iter().enumerate() {
            let TaskSpec::Clip(s) = spec(job) else { panic!() };
            assert_eq!(s.input, if i < 2 { "a.mp4" } else { "b.mp4" });
            assert_eq!(s.duration_seconds, Some(if i % 2 == 0 { 8.5 } else { 9. }));
            assert!(s.output.ends_with(if i % 2 == 0 { "-001-尾声.mp4" } else { "-002-开场.mp4" }));
        }
        assert!(sample(&clip, &["a.mp4"], false).unwrap_err().contains("FFprobe"));
        clip.clip_ranges[0].end = 10.;
        assert!(sample(&clip, &["a.mp4"], true).unwrap_err().contains("第 1 段"));
    }

    #[test]
    fn simulation_never_probes_projects_and_rejects_colliding_paths() {
        let mut clip = step(Some(TaskKind::Clip));
        clip.clip_project = "{stem}-proj.llc".into();
        let jobs = sample(&clip, &["missing.mp4"], true).unwrap();
        assert_eq!(jobs.len(), 1);
        assert!(sample(&clip, &["dir1/same.mp4", "dir2/same.mp4"], true).is_err());
        if let Action::Task(s) = &mut clip.action {
            let TaskSpec::Clip(c) = s.as_mut() else { panic!() };
            c.output = "{stem}-{index}.mp4".into();
            c.overwrite = true;
        }
        let jobs = sample(&clip, &["dir1/same.mp4", "dir2/same.mp4"], true).unwrap();
        assert!(matches!(spec(&jobs[1]), TaskSpec::Clip(s) if !s.overwrite && s.output.ends_with("same-2.mp4")));
        assert_ne!(step_token("abc-1234").unwrap(), step_token("abc-1235").unwrap());
        assert!(!step_token("../foo").unwrap().contains('/'));
    }
}
