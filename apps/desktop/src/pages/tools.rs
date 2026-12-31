use crate::app::{DesktopApp, Page};
use crate::async_rt::ToastTone;
use crate::forms::ToolsTab;
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub(crate) mod clip;
pub(crate) mod params;

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let tab = app.tools.tab;
    if tab == ToolsTab::Clip {
        clip::sync_input(app);
    }

    let tool_info = app.snapshot.tools.clone();
    let mut open_task: Option<String> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, app.tools.tab.label(), app.tools.tab.hint(), |_ui| {});
        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.column().w_fill().gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, app.tools.tab.label(), "选择素材与输出位置，参数会直接交给引擎执行");
                    let is_merge = app.tools.tab == ToolsTab::Merge;
                    let files: Vec<(String, String)> = if is_merge {
                        app.tools.merge_inputs.iter().map(|p| (crate::forms::path_file_name(p), p.clone())).collect()
                    } else if !app.tools.batch_inputs.is_empty() {
                        app.tools.batch_inputs.iter().map(|path| (crate::forms::path_file_name(path), path.clone())).collect()
                    } else {
                        let name = crate::forms::path_file_name(&app.tools.input);
                        if name.is_empty() { Vec::new() } else { vec![(name, app.tools.input.clone())] }
                    };
                    let (dz_title, dz_desc, filter_name, extensions) = drop_zone_for_tab(app.tools.tab);
                    let dialog = if is_merge || tab.accepts_batch() {
                        FileDialog::open_files().filter(filter_name, extensions)
                    } else {
                        FileDialog::open_file().filter(filter_name, extensions)
                    };
                    let file_action = widgets::file_drop_zone(
                        ui,
                        dz_title,
                        dz_desc,
                        &files,
                        is_merge,
                        &tab.request_key(if is_merge { "merge" } else if tab.accepts_batch() { "sources" } else { "input" }),
                        dialog,
                    );
                    match file_action {
                        Some(widgets::FileRowAction::Remove(index)) => {
                            if is_merge {
                                app.tools.merge_inputs.remove(index);
                            } else if !app.tools.batch_inputs.is_empty() {
                                app.tools.batch_inputs.remove(index);
                                app.tools.input = app.tools.batch_inputs[0].clone();
                                if app.tools.batch_inputs.len() == 1 {
                                    app.tools.batch_inputs.clear();
                                }
                            } else {
                                app.tools.input.clear();
                            }
                            app.tools.output.clear();
                            app.tools.output_edited = false;
                        }
                        Some(widgets::FileRowAction::Move(from, to)) => {
                            app.tools.merge_inputs.swap(from, to);
                            app.tools.output_edited = false;
                        }
                        None => {}
                    }
                    if !app.tools.batch_inputs.is_empty()
                        && ui.button("清空文件").ghost().small().clicked()
                    {
                        app.tools.batch_inputs.clear();
                        app.tools.input.clear();
                        app.tools.output.clear();
                    }
                    {
                        // Keep the default output in sync with changed inputs or audio format.
                        if app.tools.tab == ToolsTab::Audio {
                            let ext = app.tools.audio_format.extension();
                            if !app.tools.output.is_empty() && extension_lower(&app.tools.output) != ext && !app.tools.output_edited {
                                app.tools.output.clear();
                            }
                        }
                        app.tools.sync_output(&app.backend);
                    }

                    let (save_name, save_ext): (&str, &[&str]) = match app.tools.tab {
                        ToolsTab::Transcode | ToolsTab::Clip | ToolsTab::Merge => ("MP4 视频", &["mp4"]),
                        ToolsTab::Audio => match app.tools.audio_format {
                            AudioFormat::Mp3 => ("MP3 音频", &["mp3"]),
                            AudioFormat::Aac => ("AAC 音频", &["m4a"]),
                            AudioFormat::Opus => ("Opus 音频", &["opus"]),
                            AudioFormat::Flac => ("FLAC 音频", &["flac"]),
                        },
                        ToolsTab::Danmaku => ("ASS 字幕", &["ass"]),
                        ToolsTab::HotProgress => ("PNG 图像", &["png"]),
                        ToolsTab::Repair => ("FLV 视频", &["flv"]),
                    };
                    if app.tools.batch_inputs.is_empty() {
                        let multi = tab == ToolsTab::Clip && app.tools.clip_editor.multi;
                        ui.field(if multi { "输出文件名前缀 · 自动追加序号和片段名" } else { "输出文件" }).children(|ui| {
                            ui.row().w_fill().gap(6).items_center().children(|ui| {
                                let before = app.tools.output.clone();
                                ui.text_input(&mut app.tools.output).w_fill().placeholder("选择输出路径");
                                if app.tools.output != before {
                                    app.tools.output_edited = true;
                                }
                                if ui.button("选择保存位置").icon(IconName::Save).outline().icon_only().tooltip("选择保存位置").clicked() {
                                    let name = std::path::Path::new(app.tools.output.trim())
                                        .file_name()
                                        .map(|s| s.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| "output".into());
                                    ui.show_file_dialog(
                                        tab.request_key("output"),
                                        FileDialog::save_file().title("选择输出位置").file_name(name).filter(save_name, save_ext),
                                    );
                                }
                            });
                        });
                        if !multi {
                            ui.switch(&mut app.tools.overwrite, "允许覆盖已存在的输出（仅在新输出校验成功后替换）");
                        }
                    }
                });

                widgets::card(ui, |ui| {
                    ui.key(("manual.tools", tab), |ui| {
                    let library = params::Library { store: &app.snapshot.presets, backend: &app.backend, manage: true };
                    match app.tools.tab {
                        ToolsTab::Transcode => {
                            widgets::section_header(ui, "转码参数", "");
                            params::trim(ui, &mut app.tools.trim_start, &mut app.tools.trim_duration);
                            library.encode(ui, &mut app.tools.presets.encode, &mut app.tools.encode, true);
                        }
                        ToolsTab::Audio => {
                            widgets::section_header(ui, "音频参数", "");
                            if params::audio(ui, &mut app.tools.audio_format, &mut app.tools.audio_bitrate) {
                                if app.tools.output_edited && !app.tools.output.trim().is_empty() {
                                    app.tools.output = std::path::Path::new(&app.tools.output)
                                        .with_extension(app.tools.audio_format.extension()).to_string_lossy().into_owned();
                                } else {
                                    app.tools.sync_output(&app.backend);
                                }
                            }
                        }
                        ToolsTab::Danmaku => {
                            widgets::section_header(ui, "DanmakuFactory 样式", "");
                            library.danmaku(ui, &mut app.tools.presets.danmaku, &mut app.tools.danmaku);
                        }
                        ToolsTab::HotProgress => {
                            widgets::section_header(ui, "进度图参数", "");
                            let t = &mut app.tools;
                            params::dimensions(ui, &mut t.hot_width, &mut t.hot_duration);
                            params::hot(ui, &mut t.hot_height, &mut t.hot_interval, &mut t.hot_color, &mut t.hot_fill, false);
                        }
                        ToolsTab::Clip => {
                            clip::editor(app, ui);
                            params::reencode(ui, &mut app.tools.clip_reencode, true);
                            if app.tools.clip_reencode {
                                let library = params::Library { store: &app.snapshot.presets, backend: &app.backend, manage: true };
                                library.encode(ui, &mut app.tools.clip_preset, &mut app.tools.clip_encode, false);
                            }
                        }
                        ToolsTab::Merge => {
                            widgets::section_header(ui, "合并参数", "");
                            params::reencode(ui, &mut app.tools.merge_reencode, false);
                            if ui.button("检查输入流兼容性").outline().small()
                                .disabled(app.tools.merge_inputs.len() < 2 || app.async_rt.is_pending("tools.merge_check")).clicked()
                            {
                                let inputs = app.tools.merge_inputs.clone();
                                app.async_rt.spawn(app.backend.clone(), "tools.merge_check", false, Some("输入流参数相容"), move |backend| {
                                    backend.check_merge_inputs(&inputs).map(|_| crate::async_rt::Payload::None)
                                });
                            }
                            if app.tools.merge_reencode {
                                library.encode(ui, &mut app.tools.merge_preset, &mut app.tools.merge_encode, false);
                            }
                        }
                        ToolsTab::Repair => {
                            params::repair(ui, &mut app.tools.repair_engine);
                            widgets::hint(ui,"“覆盖已有输出”只作用于主输出，其余分段会用 (2)、(3)… 新名称保存。");
                        }
                    }
                    });
                });
            });

            // ---- Execution rail ----
            ui.column().w(340.0).gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "执行", "");
                    if tab == ToolsTab::Clip && app.tools.clip_editor.multi {
                        clip::execute(app, ui, &mut open_task);
                        return;
                    }
                    if !app.tools.batch_inputs.is_empty() {
                        widgets::hint(ui, "批量任务按各自文件名生成输出，自动避开重名。");
                        return;
                    }
                    let summary = app.tools.build();
                    let input_text = if app.tools.tab == ToolsTab::Merge {
                        format!("{} 个输入文件", app.tools.merge_inputs.len())
                    } else {
                        display_name_or_missing(&app.tools.input)
                    };
                    widgets::summary_row(ui, "工具", app.tools.tab.label());
                    widgets::summary_row(ui, "输入", input_text);
                    widgets::summary_row(ui, "输出", display_name_or_missing(&app.tools.output));
                    if app.tools.overwrite {
                        widgets::summary_row(ui, "覆盖", "允许（成功后才替换）");
                    }
                    match &summary {
                        Ok(spec) => {
                            let needs = engine_label_for(spec);
                            let ready = needs.iter().all(|k| tool_info.available(k));
                            let engine_text = if needs.is_empty() {
                                "内置 Rust 绘制，无需外部引擎".to_string()
                            } else {
                                needs.iter().map(|k| tool_info.get(k).map(|t| t.label.as_str()).unwrap_or(k)).collect::<Vec<_>>().join("、")
                            };
                            widgets::summary_row(ui, "依赖引擎", engine_text);
                            if !ready {
                                ui.alert("所需引擎当前不可用。任务会被创建，但运行时会明确失败并给出缺失的路径提示。").warning();
                            }
                        }
                        Err(err) => {
                            widgets::inline_error(ui, err);
                        }
                    }
                    if ui.button("加入任务队列").icon(IconName::Play).primary().w_fill().disabled(summary.is_err()).clicked() {
                        match app.tools.build() {
                            Ok(spec) => match app.backend.add_task(spec) {
                                Ok(task) => {
                                    let detail = if app.backend.queue_paused() {
                                        format!("{} · 队列当前已暂停，请到任务队列点击“继续队列”后才会启动", task.title)
                                    } else {
                                        format!("{} · {}", task.title, &task.id[..8.min(task.id.len())])
                                    };
                                    app.async_rt.toast("已加入任务队列", detail, ToastTone::Success);
                                    app.tools.output_edited = false;
                                    app.tools.sync_output(&app.backend);
                                }
                                Err(err) => app.async_rt.toast("无法加入任务队列", err, ToastTone::Danger),
                            },
                            Err(err) => app.async_rt.toast("参数尚不完整", err, ToastTone::Warning),
                        }
                    }
                });

                match app.tools.tab {
                    ToolsTab::Transcode | ToolsTab::Clip => source_preview(app, ui),
                    _ => {}
                }
                if tab.accepts_batch() && (!app.tools.batch_inputs.is_empty() || !app.tools.batch_report.is_empty()) {
                    batch_media(app, ui);
                }
                if tab == ToolsTab::Merge {
                    merge_batch(app, ui);
                }

                let recent: Vec<&TaskSnapshot> = app.snapshot.tasks
                    .iter()
                    .filter(|t| t.spec.kind() == kind_for_tools(app.tools.tab))
                    .rev()
                    .take(4)
                    .collect();
                if !recent.is_empty() {
                    widgets::card(ui, |ui| {
                        widgets::section_header(ui, "最近记录", "");
                        for task in recent {
                            ui.container(cpui::Style::row().w_fill().py(4).gap(8).items_center()).children(|ui| {
                                let t = ui.theme();
                                let (label, tone) = task_badge(task.status, &t);
                                widgets::badge(ui, label, tone);
                                ui.text(&task.title).text_sm().w_fill().truncate();
                                if ui.button("查看").small().ghost().clicked() {
                                    open_task = Some(task.id.clone());
                                }
                            });
                        }
                    });
                }
            });
        });
    });

    if let Some(id) = open_task {
        app.tasks.selected_id = Some(id);
        app.navigate(Page::Tasks);
    }
}

fn source_preview(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let tab = app.tools.tab;
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "画面预览", "");
        ui.field("取帧时间（秒）").children(|ui| {
            ui.number_input(&mut app.tools.preview_timestamp, 0.0..=604800.0).w_fill();
        });
        if app.tools.tab == ToolsTab::Clip {
            if ui.button("使用切片起点").ghost().small().clicked() {
                app.tools.preview_timestamp = app.tools.clip_start;
            }
        }
        let options = match app.tools.tab {
            ToolsTab::Transcode if !app.tools.encode.encoder.is_copy() => Some(app.tools.encode.clone()),
            ToolsTab::Clip if app.tools.clip_reencode => Some(app.tools.clip_encode.clone()),
            _ => None,
        };
        if options.is_some() {
            ui.switch(&mut app.tools.preview_encoded, "按当前参数编码一秒再预览");
        }
        let encode = if app.tools.preview_encoded { options } else { None };
        let input = app.tools.input.trim().to_owned();
        let second = app.tools.preview_timestamp;
        let pending = [ToolsTab::Clip, ToolsTab::Transcode].iter()
            .any(|tab| app.async_rt.is_pending(&tab.request_key("frame")));
        if ui.button(if pending { "读取中…" } else { "生成预览" })
            .outline().disabled(pending || input.is_empty()).clicked()
        {
            let encode_for_job = encode.clone();
            app.async_rt.spawn(app.backend.clone(), tab.request_key("frame"), false, None, move |backend| {
                let input_path = std::path::Path::new(&input);
                if !input_path.is_file() {
                    return Err("素材文件不可读取".into());
                }
                let tools = backend.resolved_tools();
                let mut encoded_sample = None;
                if let Some(encode) = &encode_for_job {
                    let _slot = backend.reserve_encoding_preview()?;
                    let temp = backend.data_dir().join("tmp");
                    std::fs::create_dir_all(&temp).map_err(|e| e.to_string())?;
                    let name = chrono::Utc::now().timestamp_nanos_opt().ok_or("无法生成预览文件名")?;
                    let sample = TemporaryPreview(temp.join(format!("encoded-preview-{}-{name}.mp4", std::process::id())));
                    let spec = TranscodeSpec {
                        input: input.clone(),
                        output: sample.0.to_string_lossy().into_owned(),
                        trim_start: second,
                        trim_duration: Some(1.0),
                        encode: encode.clone(),
                        overwrite: false,
                    };
                    let mut command = std::process::Command::new(tools.ffmpeg()?);
                    command.args(bililiveloom_core::ffmpeg::build_transcode_args(&spec, &sample.0)?);
                    let (outcome, _, stderr) = bililiveloom_core::process::capture(command)?;
                    if !outcome.success {
                        return Err(format!("当前编码参数无法生成预览：{}", stderr.lines().last().unwrap_or("FFmpeg 失败")));
                    }
                    encoded_sample = Some(sample);
                }
                let (input_path, seek) = encoded_sample.as_ref().map(|sample| (sample.0.as_path(), 0.0))
                    .unwrap_or((input_path, second));
                let mut command = std::process::Command::new(tools.ffmpeg()?);
                bililiveloom_core::process::hide_console(&mut command);
                command.args(["-nostdin", "-v", "error", "-ss", &format!("{seek:.3}"), "-i"])
                    .arg(input_path).args(["-frames:v", "1", "-an", "-sn", "-vf",
                        "scale=576:324:force_original_aspect_ratio=decrease", "-f", "image2pipe",
                        "-vcodec", "png", "pipe:1"]);
                let output = command.output().map_err(|e| e.to_string())?;
                if !output.status.success() || output.stdout.is_empty() {
                    return Err("该时间点无法读取画面，请检查视频与时间".into());
                }
                let bitmap = cpui::Bitmap::from_png(&output.stdout).map_err(|error| error.to_string())?;
                Ok(crate::async_rt::Payload::ToolPreview { tab, input, second, encode: encode_for_job, bitmap })
            });
        }
        if let Some((source, at, applied_encode, image)) = &app.tools.preview_frame {
            if source == app.tools.input.trim() && (*at - second).abs() < 0.001 && applied_encode == &encode {
                let (width, height) = image.size();
                let scale = (305.0 / width as f32).min(210.0 / height as f32);
                ui.image(image).size(width as f32 * scale, height as f32 * scale).alt("源画面");
            }
        }
    });
}

struct TemporaryPreview(std::path::PathBuf);

impl Drop for TemporaryPreview {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn batch_media(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let tab = app.tools.tab;
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "批量处理", "");
        let count = app.tools.batch_inputs.len();
        let pending = app.async_rt.is_pending(&tab.request_key("batch"));
        let submit = ui.button(format!("加入队列 ({count})")).primary().small().disabled(count == 0 || pending).clicked();
        let failed: Vec<_> = app.tools.batch_report.iter().filter(|row| row.outcome.is_err())
            .map(|row| row.input.clone()).collect();
        let retry = !failed.is_empty() && ui.button(format!("重试失败项 ({})", failed.len()))
            .outline().small().disabled(pending).clicked();
        if submit || retry {
            let inputs = if retry { &failed } else { &app.tools.batch_inputs };
            let jobs: Vec<_> = inputs.iter().map(|input| {
                let suggested = app.tools.suggest_output(&app.backend, input);
                let spec = app.tools.build_for_input(input.clone(), suggested.clone(), false);
                (input.clone(), suggested, spec)
            }).collect();
            app.async_rt.spawn(app.backend.clone(), tab.request_key("batch"), false, None, move |backend| {
                use crate::pages::media_batch::{BatchOutputs, ReportRow, check_source};
                let mut outputs = BatchOutputs::new(&backend);
                let mut report = Vec::new();
                for (input, suggested, spec) in jobs {
                    let outcome = (|| {
                        check_source(&input)?;
                        let mut spec = spec?;
                        let output = outputs.reserve(&suggested)?;
                        match &mut spec {
                            TaskSpec::Repair(spec) => spec.output = output,
                            TaskSpec::Transcode(spec) => spec.output = output,
                            TaskSpec::AudioExtract(spec) => spec.output = output,
                            TaskSpec::DanmakuConvert(spec) => spec.output = output,
                            TaskSpec::HotProgress(spec) => spec.output = output,
                            _ => return Err("该工具不支持逐文件批处理".into()),
                        }
                        backend.add_task(spec).map(|task| task.id)
                    })();
                    report.push(ReportRow { input, outcome });
                }
                Ok(crate::async_rt::Payload::MediaBatch { tab: Some(tab), rows: report })
            });
        }
        if let Some(task) = crate::pages::media_batch::report(ui, &app.tools.batch_report, &app.snapshot.tasks) {
            app.tasks.group = crate::forms::TaskGroup::All;
            app.tasks.kind_filter = None;
            app.tasks.source_filter = 0;
            app.tasks.search.clear();
            app.tasks.selected_id = Some(task);
            app.navigate(Page::Tasks);
        }
    });
}

fn merge_batch(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let pending = app.async_rt.is_pending("tools.merge_batch");
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "分组合并", "每组按框内顺序生成一个视频，共用当前合并参数。");
        if ui.button("将当前视频加入一组").outline().small()
            .disabled(pending || app.tools.merge_inputs.len() < 2).clicked()
        {
            let inputs = std::mem::take(&mut app.tools.merge_inputs);
            app.tools.merge_groups.push(inputs);
            app.tools.output.clear();
            app.tools.output_edited = false;
        }

        let mut edit = None;
        let mut remove = None;
        for (index, inputs) in app.tools.merge_groups.iter().enumerate() {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let first = crate::forms::path_file_name(&inputs[0]);
                ui.text(format!("第 {} 组 · {} 个视频 · {first}", index + 1, inputs.len()))
                    .text_sm().w_fill().truncate();
                if ui.button("取回编辑").outline().small()
                    .tooltip(if app.tools.merge_inputs.is_empty() { "将该组放回文件框" } else { "请先处理文件框里的当前输入" })
                    .disabled(pending || !app.tools.merge_inputs.is_empty()).clicked()
                {
                    edit = Some(index);
                }
                if ui.button("移除组").ghost().small().disabled(pending).clicked() {
                    remove = Some(index);
                }
            });
        }
        if let Some(index) = edit {
            app.tools.merge_inputs = app.tools.merge_groups.remove(index);
            app.tools.output_edited = false;
            app.tools.sync_output(&app.backend);
        } else if let Some(index) = remove {
            app.tools.merge_groups.remove(index);
        }
        if ui.button(format!("加入队列（{} 组）", app.tools.merge_groups.len()))
            .primary().small().disabled(pending || app.tools.merge_groups.is_empty()).clicked()
        {
            let groups = app.tools.merge_groups.clone();
            let encode = app.tools.merge_reencode.then(|| app.tools.merge_encode.clone());
            app.async_rt.spawn(app.backend.clone(), "tools.merge_batch", false, None, move |backend| {
                Ok(queue_merge_groups(&backend, groups, encode))
            });
        }
        if let Some(id) = crate::pages::media_batch::report(ui, &app.tools.batch_report, &app.snapshot.tasks) {
            app.tasks.group = crate::forms::TaskGroup::All;
            app.tasks.kind_filter = None;
            app.tasks.source_filter = 0;
            app.tasks.search.clear();
            app.tasks.selected_id = Some(id);
            app.navigate(Page::Tasks);
        }
    });
}

fn queue_merge_groups(
    backend: &bililiveloom_core::Backend,
    groups: Vec<Vec<String>>,
    encode: Option<EncodeOptions>,
) -> crate::async_rt::Payload {
    use crate::pages::media_batch::{BatchOutputs, ReportRow, check_source};
    let mut outputs = BatchOutputs::new(backend);
    let mut rows = Vec::new();
    let mut failed_groups = Vec::new();
    for inputs in groups {
        let first = inputs.first().cloned().unwrap_or_default();
        let outcome = (|| {
            if inputs.len() < 2 {
                return Err("每组至少需要两个视频".into());
            }
            for input in &inputs {
                check_source(input)?;
            }
            if encode.is_none() {
                backend.check_merge_inputs(&inputs)?;
            }
            let output = outputs.reserve(&backend.suggest_output(&first, "-合并", "mp4"))?;
            backend.add_task(TaskSpec::Merge(MergeSpec {
                inputs: inputs.clone(), output, encode: encode.clone(), overwrite: false,
            })).map(|task| task.id)
        })();
        if outcome.is_err() {
            failed_groups.push(inputs);
        }
        rows.push(ReportRow { input: first, outcome });
    }
    crate::async_rt::Payload::MergeBatch { failed_groups, rows }
}

#[cfg(test)]
#[test]
fn merge_batch_keeps_group_order_and_reports_only_failed_groups() {
    let timestamp = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let dir = std::env::temp_dir().join(format!("blll-merge-groups-{}-{timestamp}", std::process::id()));
    let backend = bililiveloom_core::Backend::open(&dir).unwrap();
    backend.set_queue_paused(true);
    let mut paths = Vec::new();
    for name in ["first.mp4", "second.mp4", "third.mp4"] {
        let path = dir.join(name);
        std::fs::write(&path, b"fixture").unwrap();
        paths.push(path.to_string_lossy().into_owned());
    }
    let a = vec![paths[0].clone(), paths[2].clone()];
    let b = vec![paths[0].clone(), paths[1].clone()];
    let incomplete = vec![paths[1].clone()];
    let missing = vec![paths[1].clone(), dir.join("missing.mp4").to_string_lossy().into_owned()];
    let crate::async_rt::Payload::MergeBatch { rows, failed_groups } = queue_merge_groups(
        &backend, vec![a.clone(), incomplete.clone(), b.clone(), missing.clone()], Some(EncodeOptions::default()),
    ) else {
        panic!("expected merge batch result");
    };
    assert_eq!(failed_groups, vec![incomplete, missing]);
    let snapshot = backend.snapshot();
    let mut outputs = Vec::new();
    for (row_index, expected) in [(0, a), (2, b)] {
        let id = rows[row_index].outcome.as_ref().unwrap();
        let task = snapshot.tasks.iter().find(|task| &task.id == id).unwrap();
        let TaskSpec::Merge(spec) = &task.spec else { panic!("expected a merge task") };
        assert_eq!(spec.inputs, expected);
        assert!(!spec.overwrite);
        outputs.push(&spec.output);
    }
    assert_ne!(outputs[0], outputs[1]);
}

fn display_name_or_missing(text: &str) -> String {
    if text.trim().is_empty() { "未选择".into() } else { crate::forms::path_file_name(text.trim()) }
}

fn kind_for_tools(tab: ToolsTab) -> TaskKind {
    match tab {
        ToolsTab::Transcode => TaskKind::Transcode,
        ToolsTab::Audio => TaskKind::AudioExtract,
        ToolsTab::Danmaku => TaskKind::DanmakuConvert,
        ToolsTab::HotProgress => TaskKind::HotProgress,
        ToolsTab::Clip => TaskKind::Clip,
        ToolsTab::Merge => TaskKind::Merge,
        ToolsTab::Repair => TaskKind::Repair,
    }
}

fn engine_label_for(spec: &TaskSpec) -> Vec<&'static str> {
    match spec {
        TaskSpec::Transcode(_) | TaskSpec::AudioExtract(_) | TaskSpec::Clip(_) | TaskSpec::Merge(_) => vec!["ffmpeg"],
        TaskSpec::DanmakuConvert(_) => vec!["danmaku"],
        TaskSpec::HotProgress(_) => vec![],
        TaskSpec::Repair(s) => match s.engine {
            RepairEngine::Bililive => vec!["bililive_engine"],
            RepairEngine::Mesio => vec!["mesio"],
        },
        TaskSpec::Burn(s) => {
            if extension_lower(&s.subtitle) == "xml" { vec!["ffmpeg", "danmaku"] } else { vec!["ffmpeg"] }
        }
        TaskSpec::Download(_) | TaskSpec::Upload(_) => vec!["biliup"],
        TaskSpec::Sync(_) | TaskSpec::Webdav(_) => vec![],
    }
}

fn task_badge(status: TaskStatus, _t: &cpui::Theme) -> (&'static str, widgets::Tone) {
    let tone = match status {
        TaskStatus::Queued | TaskStatus::Cancelled => widgets::Tone::Neutral,
        TaskStatus::Running => widgets::Tone::Accent,
        TaskStatus::Succeeded => widgets::Tone::Success,
        TaskStatus::Failed => widgets::Tone::Danger,
    };
    (status.label(), tone)
}

fn drop_zone_for_tab(tab: ToolsTab) -> (&'static str, &'static str, &'static str, &'static [&'static str]) {
    match tab {
        ToolsTab::Clip => (
            "选择视频或 LosslessCut 工程",
            "每个工程关联一份视频，支持拖入 .llc 文件",
            "视频和切片工程",
            &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm", "avi", "llc"],
        ),
        ToolsTab::Transcode | ToolsTab::Audio => (
            "点击或拖拽文件到该区域",
            "选择视频或音频文件；支持中文与空格路径，也可以直接把文件拖进窗口",
            "音视频",
            &["mp4", "flv", "mkv", "ts", "mov", "m4a", "mp3", "flac"],
        ),
        ToolsTab::Danmaku => (
            "点击或拖拽 XML 弹幕到该区域",
            "用 DanmakuFactory 把 B 站 XML 转成可编辑 ASS 字幕",
            "B 站 XML 弹幕",
            &["xml"],
        ),
        ToolsTab::HotProgress => (
            "点击或拖拽弹幕/字幕到该区域",
            "按弹幕密度画透明 PNG 曲线，无需打开播放器",
            "弹幕或字幕",
            &["xml", "ass", "ssa"],
        ),
        ToolsTab::Repair => (
            "点击或拖拽 FLV 录播到该区域",
            "用内嵌录播姬库或 mesio CLI 修复损坏的 FLV，仅输出 FLV",
            "FLV 视频",
            &["flv"],
        ),
        ToolsTab::Merge => (
            "点击或拖拽多个视频到该区域",
            "按框内顺序拼接。至少选择两个视频",
            "视频文件",
            &["mp4", "flv", "mkv", "ts", "mov", "m4v"],
        ),
    }
}
