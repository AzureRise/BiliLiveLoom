use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::forms::{CreateFlow, CreateSubmission, CreateTab};
use crate::pages::publish::upload;
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    use crate::pages::tools::params;
    let flow = app.create.planned_flow().ok();
    let xml_only = flow == Some(CreateFlow::DanmakuConvert);
    let mut do_preview = false;
    let mut submission = None;
    let mut draft_source = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "工作台", app.page.subtitle(), |_| {});

        if app.create.encode.encoder.is_copy() && flow == Some(CreateFlow::Burn) {
            ui.alert("当前编码是“仅封装”，弹幕压制需要重新编码视频。请在“ffmpeg设置”里换成 H.264 / H.265 / AV1。").title("弹幕压制前需要重编码").warning();
        }

        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.column().w_fill().gap(16).children(|ui| {
                // ---- File drop zone (参照 bililive-tools 压制页) ----
                widgets::card(ui, |ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.text("提交文件").font_semibold();
                        ui.spacer();
                        if ui.button("清空素材").icon(IconName::RotateCcw).ghost().small().clicked() {
                            app.create.clear_media();
                        }
                    });
                    let mut chips = Vec::new();
                    let video_name = crate::forms::path_file_name(&app.create.video);
                    let subtitle_name = crate::forms::path_file_name(&app.create.subtitle);
                    if !video_name.is_empty() {
                        chips.push((format!("视频 · {video_name}"), app.create.video.clone()));
                    }
                    if !subtitle_name.is_empty() {
                        chips.push((format!("弹幕 · {subtitle_name}"), app.create.subtitle.clone()));
                    }
                    if let Some(widgets::FileRowAction::Remove(index)) = widgets::file_drop_zone(
                        ui,
                        "点击或拖拽文件到该区域",
                        "视频 + 弹幕/字幕 = 压制；仅视频 = 转码；仅 XML = 弹幕转换。只添加你选中的文件，不会自动带出同名字幕。",
                        &chips,
                        false,
                        "create.files",
                        FileDialog::open_files().filter("视频与弹幕/字幕", &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm", "xml", "ass", "ssa", "srt"]),
                    ) {
                        if let Some((_, path)) = chips.get(index) {
                            if &app.create.video == path {
                                app.create.video.clear();
                            } else {
                                app.create.subtitle.clear();
                            }
                            app.create.output.clear();
                            app.create.output_edited = false;
                            app.create.auto_upload = false;
                        }
                    }
                    app.create.sync_output(&app.backend);
                    ui.field("输出文件").children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            let edited_before = app.create.output.clone();
                            ui.text_input(&mut app.create.output).w_fill().placeholder(if xml_only { "选择输出 ASS 路径" } else { "选择输出 MP4 路径" });
                            if app.create.output != edited_before {
                                app.create.output_edited = true;
                                app.create.auto_upload = false;
                            }
                            if ui.button("选择保存位置").icon(IconName::Save).outline().icon_only().tooltip("选择保存位置").clicked() {
                                let name = std::path::Path::new(app.create.output.trim())
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| if xml_only { "弹幕.ass".into() } else { "成片.mp4".into() });
                                let (save_label, save_ext): (&str, &[&str]) = if xml_only {
                                    ("ASS 字幕", &["ass"])
                                } else {
                                    ("MP4 视频", &["mp4"])
                                };
                                ui.show_file_dialog(
                                    "create.output",
                                    FileDialog::save_file().title("选择输出保存位置").file_name(name).filter(save_label, save_ext),
                                );
                            }
                        });
                    });
                    if !app.create.video.trim().is_empty() && app.create.subtitle.trim().is_empty() {
                        widgets::hint(ui, "仅选择视频时将按当前编码参数直接转码为 MP4；如需压制弹幕，请再添加弹幕/字幕文件。");
                    } else if xml_only {
                        widgets::hint(ui, "仅选择 XML 时将转换为 ASS 字幕。");
                    }
                });

                // ---- Settings tabs ----
                widgets::card(ui, |ui| {
                    ui.tabs(
                        &mut app.create.tab,
                        &[
                            (CreateTab::Basic, "基础设置"),
                            (CreateTab::Upload, "B站投稿"),
                            (CreateTab::Danmaku, "弹幕设置"),
                            (CreateTab::Ffmpeg, "ffmpeg设置"),
                        ],
                    );
                    match app.create.tab {
                        CreateTab::Basic => {
                            let c = &mut app.create;
                            ui.switch(&mut c.burn_hot_progress, "叠加高能进度条");
                            if c.burn_hot_progress {
                                params::hot(ui, &mut c.burn_hot_progress_height, &mut c.burn_hot_progress_interval,
                                    &mut c.burn_hot_progress_color, &mut c.burn_hot_progress_fill_color, true);
                            }
                            ui.separator();
                            let mut trim = app.create.trim_enabled;
                            if ui.switch(&mut trim, "只输出一个连续区间（输出侧裁剪，字幕时间保持对齐）").changed() {
                                app.create.trim_enabled = trim;
                            }
                            if app.create.trim_enabled {
                                ui.row().gap(16).items_center().children(|ui| {
                                    ui.field("起点（秒）").children(|ui| {
                                        ui.number_input(&mut app.create.trim_start, 0.0..=36000.0).decimals(2).step(1.0).w(150);
                                    });
                                    ui.field("时长（秒）").children(|ui| {
                                        ui.number_input(&mut app.create.trim_duration, 0.1..=36000.0).decimals(2).step(1.0).w(150);
                                    });
                                });
                            }
                            let mut over = app.create.overwrite;
                            if ui.switch(&mut over, "允许覆盖已存在的输出（仅在新成片成功校验后替换）").changed() {
                                app.create.overwrite = over;
                            }
                        }
                        CreateTab::Upload => {
                            draft_source = upload_settings(app, ui, xml_only);
                        }
                        CreateTab::Danmaku => {
                            if !app.create.subtitle.trim().is_empty() && extension_lower(&app.create.subtitle) != "xml" {
                                ui.alert("当前字幕会直接压入视频，无需转换。").title("直接使用字幕").warning();
                            } else {
                                let lib = params::Library { store: &app.snapshot.presets, backend: &app.backend, manage: true };
                                lib.danmaku(ui, &mut app.create.presets.danmaku, &mut app.create.danmaku);
                                ui.separator();
                            }
                            params::subtitle(ui, &mut app.create.subtitle_offset, &mut app.create.fonts_dir, "create.fonts_dir");
                        }
                        CreateTab::Ffmpeg => {
                            let lib = params::Library { store: &app.snapshot.presets, backend: &app.backend, manage: true };
                            lib.encode(ui, &mut app.create.presets.encode, &mut app.create.encode, false);
                        }
                    }
                });
            });

            // ---- Right rail ----
            ui.column().w(340.0).gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "提交摘要", "");
                    widgets::summary_row(
                        ui,
                        "流程",
                        match app.create.planned_flow() {
                            Ok(flow) => flow.label().to_string(),
                            Err(_) => "未选择素材".to_string(),
                        },
                    );
                    widgets::summary_row(ui, "视频", if app.create.video.trim().is_empty() { "未选择".into() } else { crate::forms::path_file_name(&app.create.video) });
                    widgets::summary_row(ui, "弹幕/字幕", if app.create.subtitle.trim().is_empty() { if app.create.video.trim().is_empty() { "未选择".into() } else { "未选择（将直接转码）".into() } } else { crate::forms::path_file_name(&app.create.subtitle) });
                    widgets::summary_row(ui, "编码", format!("{} · {}", app.create.encode.encoder.label(), match app.create.encode.quality { QualityMode::Crf { value } => format!("CRF {value}"), QualityMode::Bitrate { kbps } => format!("{kbps} kbps") }));
                    widgets::summary_row(ui, "帧率", if app.create.encode.fps == 0 { "保持源帧率".to_string() } else { format!("{} fps", app.create.encode.fps) });
                    if app.create.burn_hot_progress {
                        widgets::summary_row(ui, "高能进度", format!("每 {:.1}s 采样 · 高 {}px", app.create.burn_hot_progress_interval, app.create.burn_hot_progress_height));
                        widgets::summary_row(ui, "进度条色", format!("默认 {} → 覆盖 {}", app.create.burn_hot_progress_color.trim(), app.create.burn_hot_progress_fill_color.trim()));
                    }
                    let audio_summary = match app.create.encode.audio.bitrate_kbps() {
                        Some(default_kbps) => {
                            let kbps = if app.create.encode.audio_bitrate_kbps > 0 { app.create.encode.audio_bitrate_kbps } else { default_kbps };
                            format!("{} · {kbps} kbps", app.create.encode.audio.label())
                        }
                        None => app.create.encode.audio.label().to_string(),
                    };
                    widgets::summary_row(ui, "音频", audio_summary);
                    if app.create.trim_enabled {
                        widgets::summary_row(ui, "范围", format!("{:.2}s 起 · {:.2}s 长", app.create.trim_start, app.create.trim_duration));
                    }
                    let validation = validate_submission(app);
                    let uploads = app.create.auto_upload && !xml_only;
                    if uploads {
                        widgets::summary_row(ui, "B站投稿", "成片验收成功后提交");
                    }
                    widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(Clone::clone));
                    if ui.button(if uploads { "开始处理并在完成后投稿" } else { "开始处理" })
                        .icon(IconName::Play)
                        .primary()
                        .w_fill()
                        .disabled(validation.is_err())
                        .clicked()
                    {
                        submission = validation.ok();
                    }
                });
                if !app.create.batch_sources.is_empty() {
                    workbench_batch(app, ui);
                }
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "画面预览", "");
                    if app.create.burn_hot_progress {
                    }
                    let preview_spec = app.create.preview_spec();
                    let preview_valid = preview_spec.validate();
                    let preview_pending = app.async_rt.is_pending("create.preview");
                    ui.field("原视频时间轴上的取帧位置（秒）").children(|ui| {
                        ui.number_input(&mut app.create.preview_time, 0.0..=604800.0).decimals(2).step(1.0).w_fill();
                    });
                    if ui.button(if preview_pending { "正在生成预览帧…" } else { "预览当前画面" }).icon(IconName::Image).outline().w_fill().disabled(preview_valid.is_err() || preview_pending).clicked() {
                        do_preview = true;
                    }
                    if let Err(err) = &preview_valid {
                        widgets::hint(ui, format!("填入视频与弹幕/字幕并确认时间后即可预览：{err}"));
                    }
                    if let Some(err) = &app.create.preview_error {
                        widgets::inline_error(ui, err);
                    }
                    let preview_matches = app.create.preview_applied_spec.as_ref().is_some_and(|spec| *spec == preview_spec);
                    if preview_matches {
                        if let (Some(bitmap), Some(applied)) = (app.create.preview_bitmap.clone(), app.create.preview_applied_spec.as_ref()) {
                            let (bw, bh) = bitmap.size();
                            let shown_w = 300.0_f32;
                            let shown_h = (shown_w * bh as f32 / bw.max(1) as f32).clamp(48.0, 220.0);
                            ui.image(&bitmap).size(shown_w, shown_h).alt("与当前素材、时间和样式一致的弹幕压制预览画面");
                            ui.text(format!("预览对应原视频 {:.2}s · {}×{} · 与当前素材、时间、弹幕样式与偏移一致", applied.time_seconds, bw, bh)).text_sm().muted().w_fill();
                        }
                    } else if app.create.preview_applied_spec.is_some() {
                    }
                });
            });
        });
    });

    if do_preview {
        app.render_create_preview();
    }
    if let Some(source) = draft_source {
        let context = app.workbench_recording(&source);
        app.publish.upload_append_mode = false;
        app.use_in_upload(vec![source], None);
        app.publish.upload_recording = context;
    }
    if let Some((submission, follow)) = submission {
        let upload_attached = follow.is_some();
        match app.backend.add_task_with_follow_up(submission.spec, follow) {
            Ok(task) => {
                let short_id = &task.id[..8.min(task.id.len())];
                let detail = if app.backend.queue_paused() {
                    format!("任务 {short_id} · 队列已暂停，请到任务队列继续")
                } else if upload_attached {
                    format!("任务 {short_id}，成片校验成功后将提交投稿")
                } else {
                    format!("任务 {short_id}，可在任务队列查看进度与日志")
                };
                let title = match submission.flow {
                    CreateFlow::Burn => "已加入压制队列",
                    CreateFlow::Transcode => "已加入转码队列",
                    CreateFlow::DanmakuConvert => "已加入弹幕转换队列",
                };
                app.async_rt.toast(title, detail, ToastTone::Success);
                app.create.clear_media();
                app.create.sync_output(&app.backend);
            }
            Err(err) => app.async_rt.toast("无法加入任务队列", err, ToastTone::Danger),
        }
    }
}

fn workbench_batch(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "批量工作台", "按当前编码和弹幕参数逐个处理，成片生成后可从任务队列送去投稿。");
        let count = app.create.batch_sources.len();
        for path in app.create.batch_sources.iter().take(4) {
            ui.text(crate::forms::path_file_name(path)).text_sm().truncate();
        }
        if ui.button("清空批量素材").ghost().small().clicked() {
            app.create.batch_sources.clear();
        }
        let busy = app.async_rt.is_pending("create.batch");
        if ui.button(format!("批量处理 ({count})")).primary().disabled(busy || count == 0).clicked() {
            let sources = app.create.batch_sources.clone();
            let burn_template = app.create.burn_spec();
            let transcode_template = app.create.transcode_spec();
            app.async_rt.spawn(app.backend.clone(), "create.batch", false, None, move |backend| {
                use crate::pages::media_batch::{BatchOutputs, ReportRow, check_source, path_key};
                let mut outputs = BatchOutputs::new(&backend);
                let mut seen = std::collections::HashSet::new();
                let mut report = Vec::new();
                for input in sources {
                    if !seen.insert(path_key(&input)) { continue; }
                    let outcome = (|| {
                        check_source(&input)?;
                        let source = std::path::Path::new(&input);
                        let subtitle = ["xml", "ass", "srt"].into_iter()
                            .map(|extension| source.with_extension(extension)).find(|candidate| {
                                std::fs::metadata(candidate).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                            });
                        let suffix = if subtitle.is_some() { "-成片" } else { "-转码" };
                        let output = outputs.reserve(&backend.suggest_output(&input, suffix, "mp4"))?;
                        let spec = if let Some(subtitle) = subtitle {
                            TaskSpec::Burn(bililiveloom_core::models::BurnSpec {
                                input: input.clone(), subtitle: subtitle.to_string_lossy().into_owned(),
                                output, overwrite: false, ..burn_template.clone()
                            })
                        } else {
                            TaskSpec::Transcode(bililiveloom_core::models::TranscodeSpec {
                                input: input.clone(), output, overwrite: false, ..transcode_template.clone()
                            })
                        };
                        backend.add_task(spec).map(|task| task.id)
                    })();
                    report.push(ReportRow { input, outcome });
                }
                Ok(crate::async_rt::Payload::MediaBatch { tab: None, rows: report })
            });
        }
        if let Some(id) = crate::pages::media_batch::report(ui, &app.workbench_batch_report, &app.snapshot.tasks) {
            app.tasks.selected_id = Some(id);
            app.tasks.group = crate::forms::TaskGroup::All;
            app.tasks.kind_filter = None;
            app.tasks.source_filter = 0;
            app.tasks.search.clear();
            app.navigate(crate::app::Page::Tasks);
        }
    });
}

fn upload_settings(app: &mut DesktopApp, ui: &mut Ui<'_>, xml_only: bool) -> Option<String> {
    if xml_only {
        widgets::hint(ui, "当前素材将转换为 ASS 字幕。选择视频后可填写投稿资料。");
        return None;
    }
    upload::missing_tool_alert(app, ui);
    let has_video = !app.create.video.trim().is_empty();
    widgets::section_header(ui, "投稿视频", "");
    ui.field("视频来源").children(|ui| {
        ui.select(
            &mut app.create.upload_output,
            &[(false, "当前视频"), (true, "待生成成片")],
        ).w_fill();
        if !app.create.upload_output {
            app.create.auto_upload = false;
        }
    });
    let output = app.create.upload_output;
    let source = if !has_video {
        String::new()
    } else if output {
        app.create.output.trim().to_string()
    } else {
        app.create.video.trim().to_string()
    };
    if source.is_empty() {
        widgets::hint(ui, "请先添加视频并确认所选来源的文件路径。");
    }
    let open_draft = ui.button("带入 B站投稿草稿")
        .outline()
        .disabled(source.is_empty())
        .clicked();
    if output && !source.is_empty() {
        ui.switch(&mut app.create.auto_upload, "成片验收成功后提交");
        widgets::hint(ui, "启动压制或转码时，将本次投稿参数随处理任务一起保存。");
    }
    ui.separator();
    let cover_video = (output && has_video).then(|| app.create.video.trim().to_owned());
    with_workbench_source(app, &source, |app| {
        if !source.is_empty() {
            upload::file_cards(app, ui, false);
        }
        if !source.is_empty() && app.publish.upload_title.trim().is_empty() {
            app.publish.upload_title = "{{stem}}".into();
        }
        upload::fields(app, ui, cover_video.as_deref());
        ui.separator();
        upload::review(app, ui, &app.publish.upload_plan(), !output);
        ui.separator();
        upload::preset_actions(app, ui);
    });
    open_draft.then_some(source)
}

// Workbench uses the same metadata draft while rendering and validating the
// selected file, with the publish page's part list restored afterwards.
fn with_workbench_source<T>(
    app: &mut DesktopApp,
    source: &str,
    use_draft: impl FnOnce(&mut DesktopApp) -> T,
) -> T {
    upload::normalize_account(app);
    let files = std::mem::replace(
        &mut app.publish.upload_files,
        if source.is_empty() { Vec::new() } else { vec![source.to_owned()] },
    );
    let context = app.workbench_recording(source);
    let recording = std::mem::replace(&mut app.publish.upload_recording, context);
    app.publish.swap_workbench_cover_cache(&mut app.create);
    let append_mode = std::mem::replace(&mut app.publish.upload_append_mode, false);
    app.publish.refresh_upload_cover();
    let result = use_draft(app);
    app.publish.upload_files = files;
    app.publish.upload_recording = recording;
    app.publish.swap_workbench_cover_cache(&mut app.create);
    app.publish.upload_append_mode = append_mode;
    result
}

fn validate_submission(app: &mut DesktopApp) -> Result<(CreateSubmission, Option<TaskSpec>), String> {
    let submission = app.create.validate_for_submit()?;
    if !app.create.auto_upload || submission.flow == CreateFlow::DanmakuConvert {
        return Ok((submission, None));
    }
    if !app.snapshot.tools.available("biliup") {
        return Err("请先配置 biliup 引擎，或在「B站投稿」中关闭成片验收后提交。".into());
    }
    let source = app.create.output.trim().to_owned();
    let spec = with_workbench_source(app, &source, |app| app.publish.validated_upload(false))?;
    if !app.upload_account_ready(&spec.account_id) {
        return Err("请在「B站投稿」选择可用的 B 站账户。".into());
    }
    Ok((submission, Some(TaskSpec::Upload(spec))))
}
