//! Tool parameters edit the selected step's copy only. Inputs and dependencies
//! live in the parent editor and are resolved when the workflow runs.
use crate::{app::DesktopApp, pages::tools::params, widgets};
use bililiveloom_core::{
    flows::{Action, ClipRange, Step, StepPresets},
    models::*,
};
use cpui::{FileDialog, IconName, Ui};
use std::path::Path;

mod publish;

pub(super) fn show(ui: &mut Ui<'_>, app: &mut DesktopApp, id: &str, step: &mut Step, xml: bool) {
    ui.key(("flow.fields", id), |ui| {
        ui.column().w_fill().gap(12).children(|ui| {
            widgets::section_header(ui, "工具参数", "");
            if matches!(step.action.kind(), Some(TaskKind::Sync | TaskKind::Webdav)) {
                publish::sync(ui, app, id, &mut step.synchronizer, &mut step.action);
                return;
            }
            match &mut step.action {
                Action::Notify {
                    channel,
                    title,
                    body,
                } => notify(ui, app, channel, title, body),
                Action::Task(task) => task_fields(
                    ui,
                    app,
                    id,
                    task,
                    &mut step.presets,
                    xml,
                    step.clip_project
                        .trim()
                        .is_empty()
                        .then_some(&mut step.clip_ranges),
                ),
            }
            if step.action.kind() == Some(TaskKind::Upload) {
                let files = vec!["样例01.mp4".to_owned(), "样例02.mp4".to_owned()];
                widgets::section_header(ui, "投稿预览 · 样例房间 123", "");
                match bililiveloom_core::flows::render::render(step, &files, 123, &[], Path::new(""), true, None) {
                    Ok(actions) => {
                        if let Some(Action::Task(task)) = actions.first()
                            && let TaskSpec::Upload(spec) = task.as_ref() {
                            crate::pages::publish::upload::sample_preview(ui, spec);
                        }
                    }
                    Err(error) => widgets::inline_error(ui, &error),
                }
            }
        });
    });
}

fn text(ui: &mut Ui<'_>, label: &str, value: &mut String, placeholder: &str) -> bool {
    let mut changed = false;
    ui.field(label).children(|ui| {
        changed = ui
            .text_input(value)
            .w_fill()
            .placeholder(placeholder)
            .changed();
    });
    changed
}

fn path(ui: &mut Ui<'_>, id: &str, label: &str, value: &mut String, dialog: FileDialog) {
    let key = ("flow.path", id, label);
    if let Some(file) = ui.file_dialog_result(key).and_then(|files| files.first()) {
        *value = file.to_string_lossy().into_owned();
    }
    ui.field(label).children(|ui| {
        ui.row().w_fill().items_center().gap(6).children(|ui| {
            ui.text_input(value).w_fill();
            if ui
                .button("选择")
                .aria_label(format!("选择{label}"))
                .icon(IconName::FolderOpen)
                .outline()
                .clicked()
            {
                ui.show_file_dialog(key, dialog.title(label));
            }
        });
    });
}

fn notify(
    ui: &mut Ui<'_>,
    app: &DesktopApp,
    channel: &mut String,
    title: &mut String,
    body: &mut String,
) {
    let channels = &app.snapshot.settings.notification_channels;
    let mut options = vec![(String::new(), "本地收件箱".to_owned())];
    options.extend(channels.iter().map(|c| {
        (
            c.id.clone(),
            format!("{}{}", c.name, if c.enabled { "" } else { "（已停用）" }),
        )
    }));
    if !options.iter().any(|(id, _)| id == channel) {
        options.push((channel.clone(), "原渠道已删除".into()));
    }
    ui.field("通知渠道").children(|ui| {
        ui.select(channel, &options).w_fill();
    });
    if !channel.is_empty() && !channels.iter().any(|c| c.id == *channel && c.enabled) {
        widgets::inline_error(ui, "所选渠道不可用，请重新选择或在软件设置中启用。");
    }
    text(ui, "标题", title, "例如 {room} · 录制完成");
    ui.field("正文").children(|ui| {
        ui.textarea(body).multiline(4).w_fill();
    });
    variables(ui);
}

fn variables(ui: &mut Ui<'_>) {
    widgets::template_variables(ui, [
        ("{room}", "触发流程的直播间号"),
        ("{stem}", "输入文件名，不含扩展名"),
        ("{step}", "当前流程步骤的唯一标识"),
        ("{index}", "当前输入的序号，从 1 开始"),
    ]);
}

fn replace_extension(name: &mut String, ext: &str) {
    if !name.trim().is_empty() {
        *name = Path::new(name)
            .with_extension(ext)
            .to_string_lossy()
            .into_owned();
    }
}

fn output(ui: &mut Ui<'_>, name: &mut String, overwrite: &mut bool, video: bool) {
    ui.separator();
    widgets::section_header(ui, "输出", "");
    if video {
        let mut extension = Path::new(name)
            .extension()
            .and_then(|v| v.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let options = [
            ("mp4".to_string(), "MP4"),
            ("mkv".into(), "MKV"),
            ("mov".into(), "MOV"),
            ("flv".into(), "FLV"),
            ("ts".into(), "TS"),
        ];
        ui.field("封装格式").children(|ui| {
            if ui.select(&mut extension, &options).w_fill().changed() {
                replace_extension(name, &extension);
            }
        });
    }
    text(ui, "输出文件模板", name, "目录可选，须包含文件名及扩展名");
    variables(ui);
    ui.switch(overwrite, "覆盖同名输出").disabled(true);
    widgets::hint(ui, "自动化会保留已有文件，请用序号或步骤标识避免重名。");
}

fn preset(
    ui: &mut Ui<'_>,
    label: &str,
    options: impl Iterator<Item = (usize, String)>,
) -> Option<usize> {
    let mut choices = vec![(usize::MAX, label.to_owned())];
    choices.extend(options);
    let mut selected = usize::MAX;
    if choices.len() > 1
        && ui
            .select(&mut selected, &choices)
            .aria_label(label)
            .w_fill()
            .changed()
        && selected != usize::MAX
    {
        Some(selected)
    } else {
        None
    }
}

fn optional_encode(
    ui: &mut Ui<'_>,
    lib: &params::Library<'_>,
    presets: &mut StepPresets,
    value: &mut Option<EncodeOptions>,
    clip: bool,
) {
    let mut enabled = value.is_some();
    if params::reencode(ui, &mut enabled, clip) {
        if enabled {
            *value = Some(ui.local("last.encode", || {
                presets
                    .encode
                    .as_ref()
                    .map(|p| p.snapshot.clone())
                    .unwrap_or_default()
            }));
        } else if let Some(options) = value.take() {
            ui.local_mut("last.encode", EncodeOptions::default, |last| {
                *last = options
            });
        }
    }
    if let Some(options) = value {
        lib.encode(ui, &mut presets.encode, options, false);
    }
}

fn audio_format(spec: &mut AudioExtractSpec, format: AudioFormat) {
    spec.format = format;
    spec.bitrate_kbps = params::audio_bitrate(format, spec.bitrate_kbps);
    replace_extension(&mut spec.output, format.extension());
}

fn clip_interval(ui: &mut Ui<'_>, id: &str, spec: &mut ClipSpec, ranges: &mut Vec<ClipRange>) {
    use bililiveloom_core::clip_project::{MAX_SEGMENTS, Project, seconds};
    let key = ("flow.clip.import", id);
    let mut multi = !ranges.is_empty();
    if ui.switch(&mut multi, "多段工程").changed() {
        if multi {
            *ranges = ui.local("last.ranges", || {
                vec![ClipRange {
                    name: String::new(),
                    start: spec.start_seconds,
                    end: spec.start_seconds + spec.duration_seconds.unwrap_or(30.),
                }]
            });
        } else {
            ui.local_mut("last.ranges", Vec::<ClipRange>::new, |v| {
                *v = std::mem::take(ranges)
            });
        }
    }
    if ui
        .button("从 LosslessCut 工程选取区间")
        .outline()
        .small()
        .clicked()
    {
        ui.show_file_dialog(
            key,
            FileDialog::open_file()
                .title("读取区间")
                .filter("LosslessCut 工程", &["llc"]),
        );
    }
    type Intervals = Result<Vec<ClipRange>, String>;
    if let Some(path) = ui.file_dialog_result(key).and_then(|files| files.first()) {
        let result = Project::load(path).and_then(|p| {
            let intervals = p
                .segments
                .into_iter()
                .filter(|s| s.enabled)
                .filter_map(|s| {
                    let end = s.end_us.filter(|&end| end > s.start_us)?;
                    Some(ClipRange {
                        name: s.name,
                        start: seconds(s.start_us),
                        end: seconds(end),
                    })
                })
                .collect::<Vec<_>>();
            if intervals.is_empty() {
                Err("工程中没有已启用且包含终点的区间。".into())
            } else {
                Ok(intervals)
            }
        });
        ui.local_mut(key, || None::<Intervals>, |state| *state = Some(result));
    }
    match ui.local(key, || None::<Intervals>) {
        Some(Ok(intervals)) => {
            if multi {
                if ui
                    .button(format!("用工程中的 {} 段替换当前区间", intervals.len()))
                    .outline()
                    .small()
                    .clicked()
                {
                    *ranges = intervals;
                }
            } else if let Some(i) = preset(
                ui,
                "选取一个切片区间",
                intervals
                    .iter()
                    .enumerate()
                    .map(|(i, r)| (i, format!("{} · {:.3}–{:.3} 秒", r.name, r.start, r.end))),
            ) {
                spec.start_seconds = intervals[i].start;
                spec.duration_seconds = Some(intervals[i].end - intervals[i].start);
            }
            widgets::hint(ui, "仅复制区间，请核对流程输入与工程对应的视频。");
        }
        Some(Err(e)) => widgets::inline_error(ui, &e),
        None => {}
    }
    if !multi {
        params::trim(ui, &mut spec.start_seconds, &mut spec.duration_seconds);
    } else {
        let mut remove = None;
        let mut swap = None;
        let count = ranges.len();
        for (i, r) in ranges.iter_mut().enumerate() {
            ui.key(("clip.range", i), |ui| {
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.text(format!("{:02}", i + 1)).muted();
                    ui.text_input(&mut r.name)
                        .placeholder("片段名称（可选）")
                        .w_fill();
                    for (label, icon, enabled) in [
                        ("上移", IconName::ArrowUp, i > 0),
                        ("下移", IconName::ArrowDown, i + 1 < count),
                        ("删除", IconName::Trash, count > 1),
                    ] {
                        if ui
                            .button(label)
                            .icon(icon)
                            .icon_only()
                            .small()
                            .ghost()
                            .tooltip(label)
                            .aria_label(format!("{label}片段 {}", i + 1))
                            .disabled(!enabled)
                            .clicked()
                        {
                            match label {
                                "上移" => swap = Some((i, i - 1)),
                                "下移" => swap = Some((i, i + 1)),
                                _ => remove = Some(i),
                            }
                        }
                    }
                });
                ui.grid(200.).w_fill().gap(8).children(|ui| {
                    ui.field("起点（秒）").children(|ui| {
                        ui.number_input(&mut r.start, 0.0..=604800.)
                            .decimals(6)
                            .w_fill();
                    });
                    ui.field("终点（秒）").children(|ui| {
                        ui.number_input(&mut r.end, 0.0..=604800.)
                            .decimals(6)
                            .w_fill();
                    });
                });
                if r.end <= r.start {
                    widgets::inline_error(ui, "终点必须晚于起点。");
                }
            });
        }
        if let Some(i) = remove {
            ranges.remove(i);
        }
        if let Some((a, b)) = swap {
            ranges.swap(a, b);
        }
        if ui
            .button("添加片段")
            .outline()
            .small()
            .disabled(count >= MAX_SEGMENTS)
            .clicked()
        {
            let start = ranges.last().map_or(0., |r| r.end);
            ranges.push(ClipRange {
                name: String::new(),
                start,
                end: start + 30.,
            });
        }
        widgets::hint(ui, "按视频、片段顺序输出 MP4，文件名自动追加序号和片段名。");
    }
    widgets::hint(
        ui,
        "运行时核对轨道。多轨视频请先在手动切片页确认保留的轨道。",
    );
}

fn task_fields(
    ui: &mut Ui<'_>,
    app: &mut DesktopApp,
    id: &str,
    task: &mut TaskSpec,
    presets: &mut StepPresets,
    xml: bool,
    ranges: Option<&mut Vec<ClipRange>>,
) {
    let lib = params::Library {
        store: &app.snapshot.presets,
        backend: &app.backend,
        manage: false,
    };
    match task {
        TaskSpec::Repair(s) => {
            params::repair(ui, &mut s.engine);
            output(ui, &mut s.output, &mut s.overwrite, false);
        }
        TaskSpec::Transcode(s) => {
            params::trim(ui, &mut s.trim_start, &mut s.trim_duration);
            lib.encode(ui, &mut presets.encode, &mut s.encode, true);
            output(ui, &mut s.output, &mut s.overwrite, true);
        }
        TaskSpec::Clip(s) => {
            if let Some(ranges) = ranges {
                clip_interval(ui, id, s, ranges);
            } else {
                widgets::hint(
                    ui,
                    "按工程内已启用的区间切片，暂不使用手填区间。模拟只展示样例，运行时会核对源视频及轨道。",
                );
            }
            optional_encode(ui, &lib, presets, &mut s.encode, true);
            output(ui, &mut s.output, &mut s.overwrite, true);
        }
        TaskSpec::Merge(s) => {
            optional_encode(ui, &lib, presets, &mut s.encode, false);
            output(ui, &mut s.output, &mut s.overwrite, true);
        }
        TaskSpec::AudioExtract(s) => {
            let mut format = s.format;
            if params::audio(ui, &mut format, &mut s.bitrate_kbps) {
                audio_format(s, format);
            }
            output(ui, &mut s.output, &mut s.overwrite, false);
        }
        TaskSpec::DanmakuConvert(s) => {
            lib.danmaku(ui, &mut presets.danmaku, &mut s.options);
            output(ui, &mut s.output, &mut s.overwrite, false);
        }
        TaskSpec::Burn(s) => {
            params::trim(ui, &mut s.trim_start, &mut s.trim_duration);
            params::subtitle(
                ui,
                &mut s.subtitle_offset_seconds,
                &mut s.fonts_dir,
                &format!("flow.fonts.{id}"),
            );
            if xml {
                widgets::section_header(ui, "XML 转换", "");
                lib.danmaku(ui, &mut presets.danmaku, &mut s.danmaku);
            }
            if xml || s.hot_progress_overlay.is_some() {
                let mut enabled = s.hot_progress_overlay.is_some();
                if ui.switch(&mut enabled, "叠加高能进度条").changed() {
                    s.hot_progress_overlay = enabled.then(HotProgressOverlayOptions::default);
                }
                if let Some(o) = &mut s.hot_progress_overlay {
                    params::hot(
                        ui,
                        &mut o.height,
                        &mut o.interval_seconds,
                        &mut o.color,
                        &mut o.fill_color,
                        true,
                    );
                    if !xml {
                        widgets::hint(ui, "使用字幕输入时还需对应的 XML 弹幕。");
                    }
                    if let Err(e) = o.validate() {
                        widgets::inline_error(ui, &e);
                    }
                }
            }
            widgets::section_header(ui, "成片编码", "");
            lib.encode(ui, &mut presets.encode, &mut s.encode, false);
            output(ui, &mut s.output, &mut s.overwrite, true);
        }
        TaskSpec::HotProgress(s) => {
            params::dimensions(ui, &mut s.width, &mut s.duration_seconds);
            params::hot(
                ui,
                &mut s.height,
                &mut s.interval_seconds,
                &mut s.color,
                &mut s.fill_color,
                false,
            );
            output(ui, &mut s.output, &mut s.overwrite, false);
        }
        TaskSpec::Download(s) => publish::download(ui, app, id, s),
        TaskSpec::Upload(s) => publish::upload(ui, app, id, s, presets),
        TaskSpec::Sync(_) | TaskSpec::Webdav(_) => {
            unreachable!("handled by the synchronizer picker")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_audio_format_preserves_template_and_only_valid_bitrates() {
        let mut s = AudioExtractSpec {
            input: "recording.flv".into(),
            output: "archive/{room}/{stem}-{step}.mp3".into(),
            format: AudioFormat::Mp3,
            bitrate_kbps: Some(320),
            overwrite: false,
        };
        audio_format(&mut s, AudioFormat::Opus);
        assert_eq!(s.bitrate_kbps, Some(256));
        assert_eq!(s.output, "archive/{room}/{stem}-{step}.opus");
        audio_format(&mut s, AudioFormat::Flac);
        assert_eq!(s.bitrate_kbps, None);
        assert_eq!(s.output, "archive/{room}/{stem}-{step}.flac");
        validate_spec(&TaskSpec::AudioExtract(s)).unwrap();
    }
}
