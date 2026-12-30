use crate::app::{DesktopApp, Page};
use crate::async_rt::ToastTone;
use crate::forms::{ToolsForm, ToolsTab};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let presets = app.snapshot.presets.clone();
    let tool_info = app.snapshot.tools.clone();
    let all_tasks = app.snapshot.tasks.clone();
    let mut open_task: Option<String> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, app.tools.tab.label(), app.tools.tab.hint(), |_ui| {});
        if app.tools.tab != app.tools.last_tab {
            app.tools.switch_tab(&app.backend, app.tools.tab);
        }

        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.column().w_fill().gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, app.tools.tab.label(), "选择素材与输出位置，参数会直接交给引擎执行");
                    let is_merge = app.tools.tab == ToolsTab::Merge;
                    let chips: Vec<String> = if is_merge {
                        app.tools.merge_inputs.iter().map(|p| crate::forms::path_file_name(p)).collect()
                    } else {
                        let name = crate::forms::path_file_name(&app.tools.input);
                        if name.is_empty() { Vec::new() } else { vec![name] }
                    };
                    let (dz_title, dz_desc, filter_name, extensions) = drop_zone_for_tab(app.tools.tab);
                    let dialog = if is_merge {
                        FileDialog::open_files().filter(filter_name, extensions)
                    } else {
                        FileDialog::open_file().filter(filter_name, extensions)
                    };
                    widgets::file_drop_zone(
                        ui,
                        dz_title,
                        dz_desc,
                        &chips,
                        if is_merge { "tools.merge_add" } else { "tools.input" },
                        dialog,
                    );
                    if app.tools.tab == ToolsTab::Merge {
                        merge_inputs_ui(ui, &mut app.tools, &app.backend);
                    } else {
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
                    ui.field("输出文件").children(|ui| {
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
                                    "tools.output",
                                    FileDialog::save_file().title("选择输出位置").file_name(name).filter(save_name, save_ext),
                                );
                            }
                        });
                    });
                    ui.switch(&mut app.tools.overwrite, "允许覆盖已存在的输出（仅在新输出校验成功后替换）");
                });

                widgets::card(ui, |ui| {
                    match app.tools.tab {
                        ToolsTab::Transcode => {
                            widgets::section_header(ui, "转码参数", "");
                            encode_preset_bar(ui, app, &presets);
                            widgets::encode_fields(ui, &mut app.tools.encode, true);
                        }
                        ToolsTab::Audio => {
                            widgets::section_header(ui, "音频参数", "");
                            let old_format = app.tools.audio_format;
                            ui.grid(240.0).w_fill().gap(12).children(|ui| {
                                ui.field("输出格式").children(|ui| {
                                    ui.select(&mut app.tools.audio_format, &AudioFormat::ALL).w_fill();
                                });
                                ui.field("码率 kbps").children(|ui| {
                                    let lossless = app.tools.audio_format == AudioFormat::Flac;
                                    ui.number_input(&mut app.tools.audio_bitrate, 32_u32..=320).step(16).disabled(lossless).w_fill();
                                });
                            });
                            if app.tools.audio_format != old_format {
                                app.tools.audio_bitrate = app.tools.audio_format.default_bitrate().max(32);
                                app.tools.output_edited = false;
                                app.tools.sync_output(&app.backend);
                            }
                            let mut test = app.tools.build();
                            if let Ok(TaskSpec::AudioExtract(spec)) = &mut test {
                                if spec.format == AudioFormat::Flac {
                                    spec.bitrate_kbps = None;
                                } else if spec.bitrate_kbps.is_none() {
                                    spec.bitrate_kbps = Some(app.tools.audio_bitrate);
                                }
                            }
                            if let Ok(TaskSpec::AudioExtract(spec)) = &test {
                                widgets::validation_message(ui, &validate_spec(&TaskSpec::AudioExtract(spec.clone())).map(|_| ()).map_err(|e| e));
                            }
                        }
                        ToolsTab::Danmaku => {
                            widgets::section_header(ui, "DanmakuFactory 样式", "");
                            danmaku_preset_bar(ui, app, &presets);
                            widgets::danmaku_fields(ui, &mut app.tools.danmaku);
                        }
                        ToolsTab::HotProgress => {
                            widgets::section_header(ui, "进度图参数", "");
                            ui.grid(210.0).w_fill().gap(12).children(|ui| {
                                ui.field("宽度 px").children(|ui| { ui.number_input(&mut app.tools.hot_width, 100_u32..=8000).step(10).w_fill(); });
                                ui.field("单层高度 px").children(|ui| { ui.number_input(&mut app.tools.hot_height, 20_u32..=1000).step(5).w_fill(); });
                                ui.field("采样间隔 秒").children(|ui| { ui.number_input(&mut app.tools.hot_interval, 0.1..=3600.0).decimals(1).step(1.0).w_fill(); });
                                ui.field("素材总时长 秒").children(|ui| { ui.number_input(&mut app.tools.hot_duration, 1.0..=200_000.0).decimals(1).step(10.0).w_fill(); });
                                ui.field("未播放颜色 #RRGGBB").children(|ui| {
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        widgets::color_swatch(ui, &app.tools.hot_color);
                                        ui.text_input(&mut app.tools.hot_color).w_fill();
                                    });
                                });
                                ui.field("已播放颜色 #RRGGBB").children(|ui| {
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        widgets::color_swatch(ui, &app.tools.hot_fill);
                                        ui.text_input(&mut app.tools.hot_fill).w_fill();
                                    });
                                });
                            });
                        }
                        ToolsTab::Clip => {
                            widgets::section_header(ui, "切片参数", "");
                            ui.row().w_fill().gap(16).items_center().children(|ui| {
                                ui.field("起点 秒").children(|ui| { ui.number_input(&mut app.tools.clip_start, 0.0..=200_000.0).decimals(2).step(1.0).w(150); });
                                ui.switch(&mut app.tools.clip_use_duration, "限制时长");
                                if app.tools.clip_use_duration {
                                    ui.field("时长 秒").children(|ui| { ui.number_input(&mut app.tools.clip_duration, 0.1..=200_000.0).decimals(2).step(1.0).w(150); });
                                }
                            });
                            ui.switch(&mut app.tools.clip_reencode, "精确切片（重新编码）");
                            if app.tools.clip_reencode {
                                encode_preset_bar(ui, app, &presets);
                                widgets::encode_fields(ui, &mut app.tools.clip_encode, false);
                            } else {
                            }
                        }
                        ToolsTab::Merge => {
                            widgets::section_header(ui, "合并参数", "");
                            ui.switch(&mut app.tools.merge_reencode, "重新编码（不同编码/分辨率/帧率时使用）");
                            if ui.button("检查输入流兼容性").outline().small()
                                .disabled(app.tools.merge_inputs.len() < 2 || app.async_rt.is_pending("tools.merge_check")).clicked()
                            {
                                let inputs = app.tools.merge_inputs.clone();
                                app.async_rt.spawn(app.backend.clone(), "tools.merge_check", false, Some("输入流参数相容"), move |backend| {
                                    backend.check_merge_inputs(&inputs).map(|_| crate::async_rt::Payload::None)
                                });
                            }
                            if app.tools.merge_reencode {
                                encode_preset_bar(ui, app, &presets);
                                widgets::encode_fields(ui, &mut app.tools.merge_encode, false);
                            } else {
                            }
                        }
                        ToolsTab::Repair => {
                            widgets::section_header(ui, "修复引擎", "");
                            ui.select(&mut app.tools.repair_engine, &RepairEngine::ALL).w(240);
                            widgets::hint(ui, "录播姬：使用进程内嵌库修复；mesio：调用 mesio CLI --fix。两种方式都只接受 FLV 并输出 FLV，不做转码。“覆盖已有输出”只作用于主输出；多段修复的其余分段会用 (2)、(3)… 新名称保存，不会覆盖已有文件。");
                        }
                    }
                });
            });

            // ---- Execution rail ----
            ui.column().w(340.0).gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "执行", "");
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
                if matches!(app.tools.tab, ToolsTab::Transcode | ToolsTab::Repair) {
                    batch_media(app, ui);
                }

                let recent: Vec<&TaskSnapshot> = all_tasks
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
        let pending = app.async_rt.is_pending("tools.frame");
        if ui.button(if pending { "读取中…" } else { "生成预览" })
            .outline().disabled(pending || input.is_empty()).clicked()
        {
            let encode_for_job = encode.clone();
            app.async_rt.spawn(app.backend.clone(), "tools.frame", false, None, move |backend| {
                let input_path = std::path::Path::new(&input);
                if !input_path.is_file() {
                    return Err("素材文件不可读取".into());
                }
                let tools = backend.resolved_tools();
                let mut encoded_sample = None;
                if let Some(encode) = &encode_for_job {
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
                Ok(crate::async_rt::Payload::ToolPreview { input, second, encode: encode_for_job, bitmap })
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
    let repair = app.tools.tab == ToolsTab::Repair;
    widgets::card(ui, |ui| {
        widgets::section_header(ui, if repair { "批量 FLV 修复" } else { "批量转码" }, "");
        if ui.button("添加批量素材…").outline().small().clicked() {
            let extensions = if repair { &["flv"][..] } else { bililiveloom_core::media::VIDEO_EXTENSIONS };
            ui.show_file_dialog("tools.batch_inputs", FileDialog::open_files().filter("视频", extensions));
        }
        if !app.tools.batch_inputs.is_empty() && ui.button("清空批量素材").ghost().small().clicked() {
            app.tools.batch_inputs.clear();
        }
        let count = app.tools.batch_inputs.len();
        for input in app.tools.batch_inputs.iter().take(4) {
            ui.text(crate::forms::path_file_name(input)).text_sm().truncate();
        }
        let pending = app.async_rt.is_pending("tools.batch");
        if ui.button(format!("加入队列 ({count})")).primary().small().disabled(count == 0 || pending).clicked() {
            let files = app.tools.batch_inputs.clone();
            let encode = app.tools.encode.clone();
            let engine = app.tools.repair_engine;
            app.async_rt.spawn(app.backend.clone(), "tools.batch", false, None, move |backend| {
                use crate::pages::media_batch::{BatchOutputs, ReportRow, check_source, path_key};
                let mut seen = std::collections::HashSet::new();
                let mut outputs = BatchOutputs::new(&backend);
                let mut report = Vec::new();
                let (suffix, extension) = if repair { ("-修复", "flv") } else { ("-转码", "mp4") };
                for input in files {
                    if !seen.insert(path_key(&input)) { continue; }
                    let outcome = (|| {
                        check_source(&input)?;
                        let output = outputs.reserve(&backend.suggest_output(&input, suffix, extension))?;
                        let spec = if repair {
                            TaskSpec::Repair(RepairSpec { input: input.clone(), output, engine, overwrite: false })
                        } else {
                            TaskSpec::Transcode(TranscodeSpec { input: input.clone(), output, encode: encode.clone(),
                                overwrite: false, trim_start: 0.0, trim_duration: None })
                        };
                        backend.add_task(spec).map(|task| task.id)
                    })();
                    report.push(ReportRow { input, outcome });
                }
                Ok(crate::async_rt::Payload::MediaBatch(report))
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
        ToolsTab::Transcode | ToolsTab::Audio | ToolsTab::Clip => (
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
            "按下方列表顺序拼接；至少两个同参数视频，也可以直接拖入窗口",
            "视频文件",
            &["mp4", "flv", "mkv", "ts", "mov", "m4v"],
        ),
    }
}

fn merge_inputs_ui(ui: &mut Ui<'_>, tools: &mut ToolsForm, backend: &bililiveloom_core::Backend) {
    ui.text("输入视频（按合并顺序）").font_medium();
    if tools.merge_inputs.is_empty() {
    } else {
        let mut remove: Option<usize> = None;
        let mut swap: Option<(usize, usize)> = None;
        let len = tools.merge_inputs.len();
        for (i, path) in tools.merge_inputs.iter().enumerate() {
            ui.container(cpui::Style::row().w_fill().gap(8).items_center().px(10).py(6).bg(ui.theme().muted).rounded(ui.theme().radius)).children(|ui| {
                ui.text(format!("{:02}", i + 1)).text_sm().muted().w(26);
                ui.column().w_fill().gap(1).children(|ui| {
                    ui.text(crate::forms::path_file_name(path)).truncate();
                    ui.text(path).text_sm().muted().truncate();
                });
                if ui.button("上移").icon(IconName::ArrowUp).small().ghost().icon_only().tooltip("上移").disabled(i == 0).clicked() {
                    swap = Some((i, i - 1));
                }
                if ui.button("下移").icon(IconName::ArrowDown).small().ghost().icon_only().tooltip("下移").disabled(i + 1 == len).clicked() {
                    swap = Some((i, i + 1));
                }
                if ui.button("移除").icon(IconName::Trash).small().ghost().icon_only().tooltip("移除").clicked() {
                    remove = Some(i);
                }
            });
        }
        if let Some((a, b)) = swap {
            tools.merge_inputs.swap(a, b);
        }
        if let Some(i) = remove {
            tools.merge_inputs.remove(i);
        }
        tools.sync_output(backend);
    }
}

fn encode_preset_bar(ui: &mut Ui<'_>, app: &mut DesktopApp, presets: &PresetStore) {
    let tab = app.tools.tab;
    let allow_copy = tab == ToolsTab::Transcode;
    let encode = match tab {
        ToolsTab::Clip => &mut app.tools.clip_encode,
        ToolsTab::Merge => &mut app.tools.merge_encode,
        _ => &mut app.tools.encode,
    };
    let options: Vec<(String, &str)> = std::iter::once((String::new(), "选择编码模板…"))
        .chain(presets.encodes.iter().map(|p| (p.id.clone(), p.name.as_str())))
        .collect();
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text("模板").text_sm().muted();
        let mut selected = app.tools.encode_preset_id.clone();
        if ui.select(&mut selected, &options).w(200).changed() {
            app.tools.encode_preset_id = selected.clone();
            if let Some(preset) = presets.encodes.iter().find(|p| p.id == selected) {
                if !allow_copy && preset.encode.encoder.is_copy() {
                    app.async_rt.toast("该模板为仅封装", "此工具需要重新编码，请选择其他模板", ToastTone::Warning);
                } else {
                    *encode = preset.encode.clone();
                }
            }
        }
        ui.text_input(&mut app.tools.encode_preset_name).placeholder("新编码模板名称").w(150);
        if ui.button("保存模板").small().outline().clicked() {
            match app.backend.save_encode_preset(&app.tools.encode_preset_name, encode.clone()) {
                Ok(p) => {
                    app.tools.encode_preset_id = p.id;
                    app.tools.encode_preset_name.clear();
                    app.async_rt.toast("编码模板已保存", "", ToastTone::Success);
                }
                Err(err) => app.async_rt.toast("保存编码模板失败", err, ToastTone::Warning),
            }
        }
    });
}

fn danmaku_preset_bar(ui: &mut Ui<'_>, app: &mut DesktopApp, presets: &PresetStore) {
    let options: Vec<(String, &str)> = std::iter::once((String::new(), "选择弹幕预设…"))
        .chain(presets.danmakus.iter().map(|p| (p.id.clone(), p.name.as_str())))
        .collect();
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        ui.text("预设").text_sm().muted();
        let mut selected = app.tools.danmaku_preset_id.clone();
        if ui.select(&mut selected, &options).w(200).changed() {
            app.tools.danmaku_preset_id = selected.clone();
            if let Some(preset) = presets.danmakus.iter().find(|p| p.id == selected) {
                app.tools.danmaku = preset.options.clone();
            }
        }
        ui.text_input(&mut app.tools.danmaku_preset_name).placeholder("新弹幕预设名称").w(150);
        if ui.button("保存预设").small().outline().clicked() {
            match app.backend.save_danmaku_preset(&app.tools.danmaku_preset_name, app.tools.danmaku.clone()) {
                Ok(p) => {
                    app.tools.danmaku_preset_id = p.id;
                    app.tools.danmaku_preset_name.clear();
                    app.async_rt.toast("弹幕预设已保存", "", ToastTone::Success);
                }
                Err(err) => app.async_rt.toast("保存弹幕预设失败", err, ToastTone::Warning),
            }
        }
    });
}
