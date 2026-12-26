use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::forms::{CreateTab, ToolsTab};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let presets = app.snapshot.presets.clone();
    let has_biliup = app.snapshot.tools.available("biliup");
    let mut do_preview = false;
    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "创作台", app.page.subtitle(), |ui| {
            if ui.button("清空素材").icon(IconName::RotateCcw).ghost().clicked() {
                app.create.clear_media();
            }
        });
        if app.create.encode.encoder.is_copy() {
            ui.alert("当前编码是“仅封装”，弹幕压制需要重新编码视频。请在“画面与编码”里换成 H.264 / H.265 / AV1。").title("弹幕压制前需要重编码").warning();
        }
        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.column().w_fill().gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "素材", "将视频与弹幕/字幕放在一起；支持中文与空格路径，也可以直接把文件拖进窗口");
                    ui.field("视频文件").children(|ui| {
                        widgets::path_picker(
                            ui,
                            &mut app.create.video,
                            "选择或拖入 mp4 / flv / mkv / ts…",
                            "create.video",
                            FileDialog::open_file().filter("视频文件", &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm"]),
                            "选择视频",
                        );
                    });
                    ui.field("弹幕 / 字幕文件").children(|ui| {
                        widgets::path_picker(
                            ui,
                            &mut app.create.subtitle,
                            "选择 B 站 XML、ASS/SSA 或 SRT…",
                            "create.subtitle",
                            FileDialog::open_file().filter("弹幕或字幕", &["xml", "ass", "ssa", "srt"]),
                            "选择弹幕或字幕",
                        );
                    });
                    let old_video = app.create.video.clone();
                    let old_subtitle = app.create.subtitle.clone();
                    if app.create.output_edited {
                        // manual output remains untouched
                    }
                    let _ = (old_video, old_subtitle);
                    app.create.sync_output(&app.backend);
                    ui.field("成片输出").children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            let edited_before = app.create.output.clone();
                            ui.text_input(&mut app.create.output).w_fill().placeholder("选择输出 MP4 路径");
                            if app.create.output != edited_before {
                                app.create.output_edited = true;
                            }
                            if ui.button("选择保存位置").icon(IconName::Save).outline().icon_only().tooltip("选择保存位置").clicked() {
                                let name = std::path::Path::new(app.create.output.trim())
                                    .file_name()
                                    .map(|s| s.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "成片.mp4".into());
                                ui.show_file_dialog(
                                    "create.output",
                                    FileDialog::save_file().title("选择成片保存位置").file_name(name).filter("MP4 视频", &["mp4"]),
                                );
                            }
                        });
                    });
                    if !app.create.video.trim().is_empty() && app.create.subtitle.trim().is_empty() {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text("还没有弹幕/字幕。若只想转码，不需要留在这里。").text_sm().muted().w_fill();
                            if ui.button("改用转码工具").icon(IconName::Wrench).outline().small().clicked() {
                                let video = app.create.video.clone();
                                app.use_in_tools(ToolsTab::Transcode, &video);
                            }
                        });
                    }
                });

                widgets::card(ui, |ui| {
                    ui.tabs(
                        &mut app.create.tab,
                        &[
                            (CreateTab::Encode, "画面与编码"),
                            (CreateTab::Danmaku, "弹幕样式"),
                            (CreateTab::Range, "范围与字幕"),
                        ],
                    );
                    match app.create.tab {
                        CreateTab::Encode => {
                            let template_options: Vec<(String, &str)> = std::iter::once((String::new(), "选择编码模板…"))
                                .chain(presets.encodes.iter().map(|p| (p.id.clone(), p.name.as_str())))
                                .collect();
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text("模板").text_sm().muted();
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
                            widgets::hint(ui, "H.264 兼容性最好；H.265 更省体积；AV1 编码更慢。10-bit（仅 CPU libx265/SVT-AV1）适合需要 10-bit 4:2:0 的场景，目标设备/平台兼容性请自行确认。QSV 需要支持 Intel 核显与对应编码器的 FFmpeg。");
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
                            if extension_lower(&app.create.subtitle) != "xml" {
                                ui.alert("弹幕样式只在弹幕文件是 B 站 XML 时生效；当前所选文件会直接作为字幕压入视频。").title("当前不是 XML 弹幕").warning();
                            }
                            widgets::danmaku_fields(ui, &mut app.create.danmaku);
                        }
                        CreateTab::Range => {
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
                            let mut hot = app.create.burn_hot_progress;
                            if ui.switch(&mut hot, "叠加高能进度条到底部（使用当前弹幕/字幕的活动量）").changed() {
                                app.create.burn_hot_progress = hot;
                            }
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
                                    ui.field("未播放颜色（#RRGGBB）").children(|ui| {
                                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                                            widgets::color_swatch(ui, &preview_unplayed);
                                            ui.text_input(&mut app.create.burn_hot_progress_color).w_fill().placeholder("如 #F9F5F3");
                                        });
                                    });
                                    ui.field("已播放颜色（#RRGGBB）").children(|ui| {
                                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                                            widgets::color_swatch(ui, &preview_played);
                                            ui.text_input(&mut app.create.burn_hot_progress_fill_color).w_fill().placeholder("如 #333333");
                                        });
                                    });
                                });
                                if preview_unplayed.trim().eq_ignore_ascii_case(&preview_played) {
                                    widgets::hint(ui, "未播放与已播放颜色相同：进度条前后颜色一致，可能看不出擦拭进度。");
                                }
                                widgets::hint(ui, "按最终显示宽度生成透明进度图层；已播放部分从左向右填充。两侧颜色使用 #RRGGBB 十六进制（默认浅色未播放 / 深灰已播放），仅对弹幕压制生效；需要 ffprobe 读取视频宽高与时长。");
                            }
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
                            widgets::hint(ui, "范围裁剪放在滤镜之后输出，因此 ASS 时间轴无需手动重算；代价是起点较晚时会先解码前面的画面。");
                        }
                    }
                });
            });

            // ---- Right rail ----
            ui.column().w(340.0).gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "成片与提交", "先校验，再进入持久任务队列");
                    widgets::summary_row(ui, "视频", if app.create.video.trim().is_empty() { "未选择".into() } else { crate::forms::path_file_name(&app.create.video) });
                    widgets::summary_row(ui, "弹幕/字幕", if app.create.subtitle.trim().is_empty() { "未选择".into() } else { crate::forms::path_file_name(&app.create.subtitle) });
                    widgets::summary_row(ui, "编码", format!("{} · {}", app.create.encode.encoder.label(), match app.create.encode.quality { QualityMode::Crf { value } => format!("CRF {value}"), QualityMode::Bitrate { kbps } => format!("{kbps} kbps") }));
                    widgets::summary_row(ui, "帧率", if app.create.encode.fps == 0 { "保持源帧率".to_string() } else { format!("{} fps", app.create.encode.fps) });
                    if app.create.burn_hot_progress {
                        widgets::summary_row(ui, "高能进度", format!("每 {:.1}s 采样 · 高 {}px", app.create.burn_hot_progress_interval, app.create.burn_hot_progress_height));
                        widgets::summary_row(ui, "进度条色", format!("未播 {} → 已播 {}", app.create.burn_hot_progress_color.trim(), app.create.burn_hot_progress_fill_color.trim()));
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
                    let mut auto = app.create.auto_upload;
                    if ui.switch(&mut auto, "压制成功后自动提交 B 站投稿").changed() {
                        app.create.auto_upload = auto;
                    }
                    if app.create.auto_upload {
                        if !has_biliup {
                            ui.alert("biliup CLI 不可用。后续上传任务会被创建，但执行时会明确失败，直到配置 biliup 路径。").warning();
                        }
                        ui.field("投稿标题").children(|ui| {
                            ui.text_input(&mut app.create.upload_title).placeholder("留空则用“视频名 · 弹幕版”").w_fill().max_length(80);
                        });
                        ui.field("标签（逗号分隔）").children(|ui| {
                            ui.text_input(&mut app.create.upload_tags).w_fill();
                        });
                        ui.row().gap(10).children(|ui| {
                            ui.field("分区 tid").children(|ui| {
                                ui.number_input(&mut app.create.upload_tid, 1_u32..=99999).w(110);
                            });
                            ui.field("biliup 账号").children(|ui| {
                                ui.text_input(&mut app.create.upload_account).placeholder("默认账号").w_fill();
                            });
                        });
                        widgets::hint(ui, "投稿会跟随压制任务：即使关掉窗口再打开，只要压制成功，上传任务也会自动进入队列。登录态由 biliup 管理。");
                    }
                    let validation = app.create.validate_for_submit();
                    widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                    let ready = validation.is_ok();
                    let busy_key = "create.submit";
                    if ui.button("开始压制").icon(IconName::Play).primary().w_fill().disabled(!ready).clicked() {
                        if let Ok((burn, upload)) = validation {
                            let follow = upload.map(TaskSpec::Upload);
                            match app.backend.add_task_with_follow_up(TaskSpec::Burn(burn), follow) {
                                Ok(task) => {
                                    let detail = if app.backend.queue_paused() {
                                        format!("任务 {} · 队列当前已暂停，请到任务队列点击“继续队列”后才会启动", &task.id[..8.min(task.id.len())])
                                    } else {
                                        format!("任务 {}，可在任务队列查看进度与日志", &task.id[..8.min(task.id.len())])
                                    };
                                    app.async_rt.toast("已加入压制队列", detail, ToastTone::Success);
                                    app.create.output_edited = false;
                                    app.create.sync_output(&app.backend);
                                }
                                Err(err) => app.async_rt.toast("无法加入压制队列", err, ToastTone::Danger),
                            }
                        }
                        let _ = busy_key;
                    }
                    if !ready {
                        widgets::hint(ui, "补齐视频、弹幕/字幕与输出路径后即可开始。");
                    }
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "画面预览", "先看一帧再加队列；不写入成片，也不改动已有输出");
                    if app.create.burn_hot_progress {
                        widgets::hint(ui, "静态预览帧不含高能进度条叠加；进度条只在最终成片中显示。");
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
                        widgets::hint(ui, "素材、取帧时间或弹幕设置已更改，之前的预览已过期；点击“预览当前画面”重新生成。");
                    }
                    widgets::hint(ui, "预览与最终压制共用 DanmakuFactory、ASS 偏移和 FFmpeg/libass，按原视频时间轴取帧；“范围与字幕”里的裁剪只影响成片，不影响预览位置。高能进度条叠加也只出现在成片中，预览帧不含进度条。生成预览需要短暂启动引擎，不占用任务队列。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "流程说明", "从素材到成片，每一步都可追溯");
                    for (n, line) in [
                        "XML 先用 DanmakuFactory 转成临时 ASS，并应用这里的样式与黑名单。",
                        "ASS/SRT 可按秒偏移，不改动源字幕文件。",
                        "FFmpeg 用 libass 烧录后再裁剪，输出先写临时文件，成功校验后才发布。",
                        "失败或取消会清理临时文件，不会破坏已有成片。",
                    ]
                    .iter()
                    .enumerate() {
                        ui.row().w_fill().gap(8).items_start().children(|ui| {
                            ui.text(format!("{}", n + 1)).text_sm().muted().w(16);
                            ui.text(*line).text_sm().w_fill();
                        });
                    }
                });
            });
        });
    });
    if do_preview {
        app.render_create_preview();
    }
}
