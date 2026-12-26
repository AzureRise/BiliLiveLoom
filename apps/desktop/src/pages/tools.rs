use crate::app::{DesktopApp, Page};
use crate::async_rt::ToastTone;
use crate::forms::{ToolsTab, ToolsForm};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let presets = app.snapshot.presets.clone();
    let tool_info = app.snapshot.tools.clone();
    let all_tasks = app.snapshot.tasks.clone();
    let mut open_task: Option<String> = None;
    let mut pending_nav: Option<Page> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "媒体工具", app.page.subtitle(), |ui| {
            if ui.button("任务队列").icon(IconName::Layers).outline().clicked() {
                pending_nav = Some(Page::Tasks);
            }
        });
        let tab_labels = [
            (ToolsTab::Transcode, "转码"),
            (ToolsTab::Audio, "音频提取"),
            (ToolsTab::Danmaku, "弹幕转 ASS"),
            (ToolsTab::HotProgress, "高能进度"),
            (ToolsTab::Clip, "切片"),
            (ToolsTab::Merge, "合并"),
            (ToolsTab::Repair, "FLV 修复"),
        ];
        ui.tabs(&mut app.tools.tab, &tab_labels);
        if app.tools.tab != app.tools.last_tab {
            app.tools.switch_tab(&app.backend, app.tools.tab);
        }
        widgets::hint(ui, app.tools.tab.hint());

        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.column().w_fill().gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, app.tools.tab.label(), "选择素材与输出位置，参数会直接交给引擎执行");
                    if app.tools.tab == ToolsTab::Merge {
                        merge_inputs_ui(ui, &mut app.tools, &app.backend);
                    } else {
                        let (placeholder, filter_name, extensions): (&str, &str, &[&str]) = match app.tools.tab {
                            ToolsTab::Transcode | ToolsTab::Audio | ToolsTab::Clip => ("选择或拖入视频/音频…", "音视频", &["mp4", "flv", "mkv", "ts", "mov", "m4a", "mp3", "flac"]),
                            ToolsTab::Danmaku => ("选择 B 站 XML 弹幕…", "B 站 XML 弹幕", &["xml"]),
                            ToolsTab::HotProgress => ("选择 XML 弹幕或 ASS 字幕…", "弹幕或字幕", &["xml", "ass", "ssa"]),
                            ToolsTab::Repair => ("选择需要修复的 FLV 录播…", "FLV 视频", &["flv"]),
                            ToolsTab::Merge => unreachable!(),
                        };
                        ui.field(match app.tools.tab { ToolsTab::Repair => "输入 FLV", ToolsTab::Danmaku => "输入 XML 弹幕", ToolsTab::HotProgress => "输入弹幕/字幕", _ => "输入文件" }).children(|ui| {
                            widgets::path_picker(
                                ui,
                                &mut app.tools.input,
                                placeholder,
                                "tools.input",
                                FileDialog::open_file().filter(filter_name, extensions),
                                "选择输入文件",
                            );
                        });
                        // Keep the default output in sync with changed inputs or audio format.
                        let input_before = app.tools.input.clone();
                        if app.tools.tab == ToolsTab::Audio {
                            let ext = app.tools.audio_format.extension();
                            if !app.tools.output.is_empty() && extension_lower(&app.tools.output) != ext && !app.tools.output_edited {
                                app.tools.output.clear();
                            }
                        }
                        app.tools.sync_output(&app.backend);
                        let _ = input_before;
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
                            widgets::section_header(ui, "转码参数", "CPU 与 Intel QSV 编码器；仅封装时保留原始音视频码流");
                            encode_preset_bar(ui, app, &presets, true);
                            widgets::encode_fields(ui, &mut app.tools.encode, true);
                        }
                        ToolsTab::Audio => {
                            widgets::section_header(ui, "音频参数", "从第一条音轨导出，视频、字幕与数据流不会写入输出");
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
                            widgets::hint(ui, "支持 MP3 / AAC(.m4a) / Opus(.opus) / FLAC(.flac)。FLAC 为无损格式，不设置码率。");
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
                            widgets::section_header(ui, "DanmakuFactory 样式", "XML 弹幕 → ASS 字幕；黑名单、字体、时间与密度都会传给 DanmakuFactory");
                            danmaku_preset_bar(ui, app, &presets);
                            widgets::danmaku_fields(ui, &mut app.tools.danmaku);
                        }
                        ToolsTab::HotProgress => {
                            widgets::section_header(ui, "进度图参数", "按弹幕密度分桶并归一化，输出上下两层的透明 PNG");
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
                            widgets::hint(ui, "PNG 尺寸为 宽度 × 单层高度×2；背景透明，上半部分是默认色曲线，下半部分是覆盖色曲线。素材总时长决定横轴时间范围。");
                        }
                        ToolsTab::Clip => {
                            widgets::section_header(ui, "切片参数", "快切直接复制码流，起点会对齐到最近关键帧；精确切片会重新编码");
                            ui.row().w_fill().gap(16).items_center().children(|ui| {
                                ui.field("起点 秒").children(|ui| { ui.number_input(&mut app.tools.clip_start, 0.0..=200_000.0).decimals(2).step(1.0).w(150); });
                                ui.switch(&mut app.tools.clip_use_duration, "限制时长");
                                if app.tools.clip_use_duration {
                                    ui.field("时长 秒").children(|ui| { ui.number_input(&mut app.tools.clip_duration, 0.1..=200_000.0).decimals(2).step(1.0).w(150); });
                                }
                            });
                            ui.switch(&mut app.tools.clip_reencode, "精确切片（重新编码）");
                            if app.tools.clip_reencode {
                                widgets::encode_fields(ui, &mut app.tools.clip_encode, false);
                            } else {
                                widgets::hint(ui, "当前为快速切片：只复制码流，速度快且无损，但起点/终点可能落在最近关键帧上。");
                            }
                        }
                        ToolsTab::Merge => {
                            widgets::section_header(ui, "合并参数", "按列表顺序使用 FFmpeg concat demuxer 拼接；复制码流前会用 ffprobe 检查编码/分辨率/帧率/音轨，不一致会拒绝并提示重新编码");
                            ui.switch(&mut app.tools.merge_reencode, "重新编码（不同编码/分辨率/帧率时使用）");
                            if app.tools.merge_reencode {
                                widgets::encode_fields(ui, &mut app.tools.merge_encode, false);
                            } else {
                                widgets::hint(ui, "当前直接复制码流：只适合编码与参数一致的多个片段。列表顺序就是成片顺序。");
                            }
                        }
                        ToolsTab::Repair => {
                            widgets::section_header(ui, "修复方式", "BililiveRecorder 的修复工具针对直播 FLV 更可靠；不可用时退回 FFmpeg 重封装");
                            let v2_available = tool_info.available("recorder");
                            let mut prefer = app.tools.repair_prefer_bililive;
                            if ui.switch(&mut prefer, if v2_available { "优先使用 BililiveRecorder v2 修复工具" } else { "优先使用 BililiveRecorder v2 工具（当前未配置，将退回 FFmpeg）" }).changed() {
                                app.tools.repair_prefer_bililive = prefer;
                                if !app.tools.output_edited {
                                    app.tools.output.clear();
                                    app.tools.sync_output(&app.backend);
                                }
                            }
                            if app.tools.repair_prefer_bililive && v2_available && extension_lower(&app.tools.output) != "flv" {
                                ui.alert("使用 BililiveRecorder 修复时，输出请使用 .flv；若需要 MP4，请关闭此开关改用 FFmpeg 重封装。").warning();
                            }
                            widgets::hint(ui, "FFmpeg 重封装不会修复损坏的帧，只能重新整理可读的码流与时间戳。修复产生的额外分片会按 .part002.flv 形式一并发布。");
                        }
                    }
                });
            });

            // ---- Execution rail ----
            ui.column().w(340.0).gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "执行", "加入队列后由后台工作线程运行");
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
                    widgets::hint(ui, "取消、重试、日志和输出位置都在“任务队列”。并发数在设置里调整。");
                });

                let recent: Vec<&TaskSnapshot> = all_tasks
                    .iter()
                    .filter(|t| t.spec.kind() == kind_for_tools(app.tools.tab))
                    .rev()
                    .take(4)
                    .collect();
                if !recent.is_empty() {
                    widgets::card(ui, |ui| {
                        widgets::section_header(ui, "最近记录", "点开可查看完整日志");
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
    } else if let Some(page) = pending_nav {
        app.navigate(page);
    }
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
        TaskSpec::Repair(_) => vec!["ffmpeg"],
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

fn merge_inputs_ui(ui: &mut Ui<'_>, tools: &mut ToolsForm, backend: &bililiveloom_core::Backend) {
    ui.row().w_fill().items_center().children(|ui| {
        ui.text("输入视频（按合并顺序）").font_medium();
        ui.spacer();
        widgets::small_file_button(
            ui,
            "添加视频",
            IconName::Plus,
            "tools.merge_add",
            FileDialog::open_files().filter("视频文件", &["mp4", "flv", "mkv", "ts", "mov", "m4v"]),
        );
    });
    if tools.merge_inputs.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::hint(ui, "还没有输入。添加至少两个视频；也可以把多个文件一起拖进窗口。");
        });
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

fn encode_preset_bar(ui: &mut Ui<'_>, app: &mut DesktopApp, presets: &PresetStore, allow_copy: bool) {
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
                    app.tools.encode = preset.encode.clone();
                }
            }
        }
        ui.text_input(&mut app.tools.encode_preset_name).placeholder("新编码模板名称").w(150);
        if ui.button("保存模板").small().outline().clicked() {
            match app.backend.save_encode_preset(&app.tools.encode_preset_name, app.tools.encode.clone()) {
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
