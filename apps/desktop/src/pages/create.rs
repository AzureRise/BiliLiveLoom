use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::forms::{CreateFlow, CreateTab};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let presets = app.snapshot.presets.clone();
    let accounts = app.snapshot.accounts.accounts.clone();
    let has_biliup = app.snapshot.tools.available("biliup");
    let upload_paused = app.snapshot.settings.execution.upload_paused;
    let flow = app.create.planned_flow().ok();
    // XML-only materials run DanmakuConvert and never upload; the auto-upload
    // switch is ignored for that flow.
    let xml_only = flow == Some(CreateFlow::DanmakuConvert);
    app.create.upload_account =
        widgets::account_choice_id(&accounts, &app.create.upload_account);
    if app.create.auto_upload && app.create.upload_account.trim().is_empty() {
        app.create.upload_account = accounts
            .iter()
            .find(|account| account.is_usable())
            .map(|account| account.id.clone())
            .unwrap_or_default();
    }
    let upload_account_ok = upload_paused || xml_only || !app.create.auto_upload
        || accounts.iter().any(|account| {
            account.id == app.create.upload_account && account.is_usable()
        });
    let mut do_preview = false;
    let mut do_submit = false;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "工作台", app.page.subtitle(), |_ui| {});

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
                        chips.push(format!("视频 · {video_name}"));
                    }
                    if !subtitle_name.is_empty() {
                        chips.push(format!("弹幕 · {subtitle_name}"));
                    }
                    widgets::file_drop_zone(
                        ui,
                        "点击或拖拽文件到该区域",
                        "视频 + 弹幕/字幕 = 压制并可选上传；仅视频 = 转码；仅 XML = 弹幕转换（不上传）。只添加你选中的文件，不会自动带出同名字幕。",
                        &chips,
                        "create.files",
                        FileDialog::open_files().filter("视频与弹幕/字幕", &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm", "xml", "ass", "ssa", "srt"]),
                    );
                    app.create.sync_output(&app.backend);
                    ui.field("输出文件").children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            let edited_before = app.create.output.clone();
                            ui.text_input(&mut app.create.output).w_fill().placeholder(if xml_only { "选择输出 ASS 路径" } else { "选择输出 MP4 路径" });
                            if app.create.output != edited_before {
                                app.create.output_edited = true;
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
                        widgets::hint(ui, "仅选择 XML 时将转换为 ASS 字幕；自动上传不适用，本次提交会忽略“完成后自动上传”。");
                    }
                });

                // ---- Settings tabs (基础设置 / 上传设置 / 弹幕设置 / ffmpeg设置) ----
                widgets::card(ui, |ui| {
                    ui.tabs(
                        &mut app.create.tab,
                        &[
                            (CreateTab::Basic, "基础设置"),
                            (CreateTab::Upload, "上传设置"),
                            (CreateTab::Danmaku, "弹幕设置"),
                            (CreateTab::Ffmpeg, "ffmpeg设置"),
                        ],
                    );
                    match app.create.tab {
                        CreateTab::Basic => {
                            ui.row().w_fill().gap(22).items_center().children(|ui| {
                                let mut hot = app.create.burn_hot_progress;
                                if ui.switch(&mut hot, "高能进度条").changed() {
                                    app.create.burn_hot_progress = hot;
                                }
                                if upload_paused {
                                    widgets::hint(ui, "完成后自动上传：当前阶段已暂停执行");
                                } else if xml_only {
                                    let mut auto = app.create.auto_upload;
                                    let _ = ui.switch(&mut auto, "完成后自动上传").disabled(true);
                                    widgets::hint(ui, "仅 XML → 弹幕转换：自动上传不适用，本次提交会忽略“完成后自动上传”。");
                                } else {
                                    let mut auto = app.create.auto_upload;
                                    if ui.switch(&mut auto, "完成后自动上传").changed() {
                                        app.create.auto_upload = auto;
                                    }
                                }
                            });
                            if app.create.burn_hot_progress {
                                let preview_unplayed = app.create.burn_hot_progress_color.clone();
                                let preview_played = app.create.burn_hot_progress_fill_color.clone();
                                ui.grid(150.0).w_fill().gap(10).children(|ui| {
                                    ui.field("采样间隔（秒，0.5–600）").children(|ui| {
                                        ui.number_input(&mut app.create.burn_hot_progress_interval, 0.5..=600.0).decimals(1).step(1.0).w_fill();
                                    });
                                    ui.field("高度（px，20–300）").children(|ui| {
                                        ui.number_input(&mut app.create.burn_hot_progress_height, 20_u32..=300).w_fill();
                                    });
                                    ui.field("默认颜色（#RRGGBB）").children(|ui| {
                                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                                            widgets::color_swatch(ui, &preview_unplayed);
                                            ui.text_input(&mut app.create.burn_hot_progress_color).w_fill().placeholder("如 #F9F5F3");
                                        });
                                    });
                                    ui.field("覆盖颜色（#RRGGBB）").children(|ui| {
                                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                                            widgets::color_swatch(ui, &preview_played);
                                            ui.text_input(&mut app.create.burn_hot_progress_fill_color).w_fill().placeholder("如 #333333");
                                        });
                                    });
                                });
                                if preview_unplayed.trim().eq_ignore_ascii_case(&preview_played) {
                                }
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
                            widgets::section_header(ui, "投稿信息", "");
                            if !has_biliup {
                                ui.alert("biliup CLI 不可用。后续上传任务会被创建，但执行时会明确失败，直到配置 biliup 路径。").warning();
                            }
                            ui.field("视频标题（留空则用“视频名 · 弹幕版”）").children(|ui| {
                                ui.text_input(&mut app.create.upload_title).placeholder("【直播回放】标题").w_fill().max_length(80);
                            });
                            ui.row().w_fill().gap(12).children(|ui| {
                                ui.field("分区 tid").children(|ui| {
                                    ui.number_input(&mut app.create.upload_tid, 1_u32..=99999).w(140);
                                });
                                ui.field("biliup 账号").children(|ui| {
                                    widgets::account_select(
                                        ui,
                                        &mut app.create.upload_account,
                                        &accounts,
                                        None,
                                    );
                                });
                            });
                            ui.field("标签（逗号分隔）").children(|ui| {
                                ui.text_input(&mut app.create.upload_tags).w_fill();
                            });
                        }
                        CreateTab::Danmaku => {
                            let template_options: Vec<(String, &str)> = std::iter::once((String::new(), "选择弹幕预设…"))
                                .chain(presets.danmakus.iter().map(|p| (p.id.clone(), p.name.as_str())))
                                .collect();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text("预设").text_sm().muted();
                                let mut selected = app.create.danmaku_preset_id.clone();
                                if ui.select(&mut selected, &template_options).w(210).changed() {
                                    app.create.danmaku_preset_id = selected.clone();
                                    if let Some(preset) = presets.danmakus.iter().find(|p| p.id == selected) {
                                        app.create.danmaku = preset.options.clone();
                                    }
                                }
                                ui.text_input(&mut app.create.danmaku_preset_name).placeholder("新弹幕预设名称").w(160);
                                if ui.button("保存预设").small().outline().clicked() {
                                    match app.backend.save_danmaku_preset(&app.create.danmaku_preset_name, app.create.danmaku.clone()) {
                                        Ok(preset) => {
                                            app.create.danmaku_preset_id = preset.id;
                                            app.create.danmaku_preset_name.clear();
                                            app.async_rt.toast("弹幕预设已保存", "", ToastTone::Success);
                                        }
                                        Err(err) => app.async_rt.toast("保存弹幕预设失败", err, ToastTone::Warning),
                                    }
                                }
                                if !app.create.danmaku_preset_id.is_empty()
                                    && ui.button("删除所选预设").icon(IconName::Trash).ghost().small().icon_only().tooltip("删除所选预设").clicked()
                                {
                                    match app.backend.delete_danmaku_preset(&app.create.danmaku_preset_id) {
                                        Ok(()) => {
                                            app.create.danmaku_preset_id.clear();
                                            app.async_rt.toast("弹幕预设已删除", "", ToastTone::Info);
                                        }
                                        Err(err) => app.async_rt.toast("删除弹幕预设失败", err, ToastTone::Warning),
                                    }
                                }
                            });
                            if !app.create.subtitle.trim().is_empty()
                                && extension_lower(&app.create.subtitle) != "xml"
                            {
                                ui.alert("弹幕样式只在弹幕文件是 B 站 XML 时生效；当前所选文件会直接作为字幕压入视频。").title("当前不是 XML 弹幕").warning();
                            }
                            widgets::danmaku_fields(ui, &mut app.create.danmaku);
                            ui.separator();
                            ui.grid(250.0).w_fill().gap(12).children(|ui| {
                                ui.field("字幕时间偏移（秒，正数延后）").children(|ui| {
                                    ui.number_input(&mut app.create.subtitle_offset, -3600.0..=3600.0).decimals(2).step(0.1).w_fill();
                                });
                                ui.field("字体目录（可选）").children(|ui| {
                                    widgets::path_picker(
                                        ui,
                                        &mut app.create.fonts_dir,
                                        "留空使用系统字体",
                                        "create.fonts_dir",
                                        FileDialog::open_folder().title("选择字体目录"),
                                        "选择字体目录",
                                    );
                                });
                            });
                        }
                        CreateTab::Ffmpeg => {
                            let template_options: Vec<(String, &str)> = std::iter::once((String::new(), "选择编码模板…"))
                                .chain(presets.encodes.iter().map(|p| (p.id.clone(), p.name.as_str())))
                                .collect();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text("预设").text_sm().muted();
                                let mut selected = app.create.encode_preset_id.clone();
                                if ui.select(&mut selected, &template_options).w(210).changed() {
                                    app.create.encode_preset_id = selected.clone();
                                    if let Some(preset) = presets.encodes.iter().find(|p| p.id == selected) {
                                        app.create.encode = preset.encode.clone();
                                        if app.create.encode.encoder.is_copy() {
                                            app.create.encode.audio = AudioCodec::Copy;
                                        }
                                    }
                                }
                                ui.text_input(&mut app.create.encode_preset_name).placeholder("新模板名称").w(160);
                                if ui.button("保存模板").small().outline().clicked() {
                                    match app.backend.save_encode_preset(&app.create.encode_preset_name, app.create.encode.clone()) {
                                        Ok(preset) => {
                                            app.create.encode_preset_id = preset.id;
                                            app.create.encode_preset_name.clear();
                                            app.async_rt.toast("编码模板已保存", "", ToastTone::Success);
                                        }
                                        Err(err) => app.async_rt.toast("保存编码模板失败", err, ToastTone::Warning),
                                    }
                                }
                                if !app.create.encode_preset_id.is_empty()
                                    && ui.button("删除所选模板").icon(IconName::Trash).ghost().small().icon_only().tooltip("删除所选模板").clicked()
                                {
                                    match app.backend.delete_encode_preset(&app.create.encode_preset_id) {
                                        Ok(()) => {
                                            app.create.encode_preset_id.clear();
                                            app.async_rt.toast("编码模板已删除", "", ToastTone::Info);
                                        }
                                        Err(err) => app.async_rt.toast("删除编码模板失败", err, ToastTone::Warning),
                                    }
                                }
                            });
                            widgets::encode_fields(ui, &mut app.create.encode, false);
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
                    if app.create.auto_upload && !upload_paused && !xml_only {
                        widgets::summary_row(ui, "自动上传", format!("tid {} · {}", app.create.upload_tid, if app.create.upload_account.trim().is_empty() { "默认账号" } else { app.create.upload_account.trim() }));
                        if !upload_account_ok {
                            ui.alert("请先在账户页登录可用的 B 站账号，并在“上传设置”中选择自动上传账户。").title("需要可用账户").warning();
                        }
                    } else if app.create.auto_upload && xml_only {
                        widgets::summary_row(ui, "自动上传", "不适用（仅弹幕转换）");
                    }
                    let validation = if upload_paused {
                        let previous_auto_upload = app.create.auto_upload;
                        app.create.auto_upload = false;
                        let result = app.create.validate_for_submit();
                        app.create.auto_upload = previous_auto_upload;
                        result
                    } else {
                        app.create.validate_for_submit()
                    };
                    widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                    if ui.button("启动！").icon(IconName::Play).primary().w_fill().disabled(validation.is_err() || !upload_account_ok).clicked() {
                        do_submit = true;
                    }
                    if validation.is_err() {
                    }
                });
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
    if do_submit {
        if !upload_paused
            && !xml_only
            && app.create.auto_upload
            && !app.create.upload_account.trim().is_empty()
            && !app.snapshot.accounts.accounts.iter().any(|account| {
                account.id == app.create.upload_account.trim() && account.is_usable()
            })
        {
            app.async_rt.toast(
                "自动上传账户不可用",
                "请到账户页登录可用的 B 站账号，并在工作台重新选择上传账户",
                ToastTone::Warning,
            );
        } else {
            // While uploads are paused, validate and submit only the media step;
            // keep the form's saved auto-upload preference untouched.
            let previous_auto_upload = app.create.auto_upload;
            if upload_paused {
                app.create.auto_upload = false;
            }
            let validation = app.create.validate_for_submit();
            app.create.auto_upload = previous_auto_upload;
            match validation {
                Ok(submission) => {
                    let flow = submission.flow;
                    let upload_attached = !upload_paused && submission.upload.is_some();
                    let follow = if upload_paused {
                        None
                    } else {
                        submission.upload.map(TaskSpec::Upload)
                    };
                    match app.backend.add_task_with_follow_up(submission.spec, follow) {
                        Ok(task) => {
                            let detail = if app.backend.queue_paused() {
                                format!("任务 {} · 队列当前已暂停，请到任务队列点击“继续队列”后才会启动", &task.id[..8.min(task.id.len())])
                            } else if upload_attached {
                                format!("任务 {}，完成后会自动上传；可在任务队列查看进度与日志", &task.id[..8.min(task.id.len())])
                            } else {
                                format!("任务 {}，可在任务队列查看进度与日志", &task.id[..8.min(task.id.len())])
                            };
                            let title = match flow {
                                CreateFlow::Burn => "已加入压制队列",
                                CreateFlow::Transcode => "已加入转码队列",
                                CreateFlow::DanmakuConvert => "已加入弹幕转换队列",
                            };
                            app.async_rt.toast(title, detail, ToastTone::Success);
                            // Accepted: clear materials and reset the output path
                            // but keep encoding/danmaku/upload settings.
                            app.create.clear_media();
                            app.create.sync_output(&app.backend);
                        }
                        Err(err) => app.async_rt.toast("无法加入任务队列", err, ToastTone::Danger),
                    }
                }
                Err(err) => app.async_rt.toast("工作台参数尚不完整", err, ToastTone::Warning),
            }
        }
    }
}
