use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::forms::{
    path_file_name, upload_source_issues, upload_tag_values, PublishForm, UploadLocalMetadata,
    UploadTextPreview,
};
use crate::{pages, widgets};
use bililiveloom_core::models::{human_size, validate_spec, TaskSpec, UploadSpec, UPLOAD_LINES};
use cpui::{FileDialog, IconName, Style, Ui};

const VARIABLES: [&str; 14] = [
    "{{filename}}",
    "{{stem}}",
    "{{index}}",
    "{{now}}",
    "{{yyyy}}",
    "{{MM}}",
    "{{dd}}",
    "{{HH}}",
    "{{mm}}",
    "{{ss}}",
    "{{title}}",
    "{{user}}",
    "{{roomId}}",
    "{{hasDanmaStr}}",
];

pub(super) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let previous_spec = app.publish.upload_spec();
    normalize_account(app);
    let preflight_pending = app.async_rt.is_pending("publish.preflight");
    let biliup_ready = app.snapshot.tools.available("biliup");

    ui.container(Style::column().w_fill().h_fill())
        .children(|ui| {
            ui.container(Style::column().w_fill().px(20).py(10))
                .children(|ui| {
                    pages::page_header(
                        ui,
                        "B 站投稿",
                        "整理视频分 P、编辑稿件或追加到已有稿件。",
                        |_| {},
                    );
                    ui.flow().w_fill().gap(8).items_center().children(|ui| {
                        ui.select(
                            &mut app.publish.upload_append_mode,
                            &[(false, "新投稿"), (true, "续传 · 追加分 P")],
                        )
                        .w(190.0);
                        if ui.button("添加视频").outline().clicked() {
                            ui.show_file_dialog("publish.upload.add", video_dialog());
                        }
                        let spec = app.publish.upload_spec();
                        let ready = biliup_ready
                            && app.upload_account_ready(&spec.account_id)
                            && !preflight_pending
                            && app.publish.validated_upload(true).is_ok();
                        // Appending requires a successful ownership check for
                        // this exact account and target; preflight stays open.
                        let append_verified = !spec.append_only
                            || app
                                .publish
                                .remote_video_verified(app.upload_account_uid(&spec.account_id))
                                .is_ok();
                        if ui
                            .button(if preflight_pending {
                                "预检中…"
                            } else {
                                "只读预检"
                            })
                            .icon(IconName::ShieldCheck)
                            .outline()
                            .disabled(!ready)
                            .clicked()
                        {
                            app.preflight_upload();
                        }
                        let label = if spec.append_only {
                            "追加分 P"
                        } else {
                            "开始上传"
                        };
                        if ui
                            .button(label)
                            .icon(IconName::Upload)
                            .primary()
                            .disabled(!ready || !append_verified)
                            .clicked()
                        {
                            if spec.append_only {
                                app.confirm_append_upload = Some(spec.append_to);
                            } else {
                                app.submit_upload();
                            }
                        }
                    });
                });
            ui.separator();
            pages::page_scroll(ui, |ui| {
                missing_tool_alert(app, ui);
                files(app, ui);
                fields(app, ui, None);
                ui.separator();
                let spec = app.publish.upload_spec();
                if spec != previous_spec {
                    app.publish.preflight = None;
                }
                review(app, ui, &spec, true);
            });
            if !app.publish.upload_append_mode {
                ui.separator();
                ui.container(Style::column().w_fill().px(20).py(8))
                    .children(|ui| preset_actions(app, ui));
            }
        });
}

pub(crate) fn normalize_account(app: &mut DesktopApp) {
    let accounts = &app.snapshot.accounts.accounts;
    app.publish.upload_account = widgets::account_choice_id(accounts, &app.publish.upload_account);
    if app.publish.upload_account.trim().is_empty() {
        app.publish.upload_account = accounts
            .iter()
            .find(|account| account.is_usable())
            .or_else(|| accounts.first())
            .map(|account| account.id.clone())
            .unwrap_or_default();
    }
}

pub(crate) fn missing_tool_alert(app: &DesktopApp, ui: &mut Ui<'_>) {
    if !app.snapshot.tools.available("biliup") {
        ui.alert("请在设置中配置 biliup.exe，或将其放在程序旁的 tools 目录。")
            .title("缺少 biliup 引擎")
            .warning();
    }
}

pub(crate) fn fields(app: &mut DesktopApp, ui: &mut Ui<'_>, cover_video: Option<&str>) {
    ui.field("上传账户").children(|ui| {
        widgets::account_select(ui, &mut app.publish.upload_account, &app.snapshot.accounts.accounts, None);
        if !app.upload_account_ready(&app.publish.upload_account) {
            widgets::inline_error(ui, "请在账户页登录并选择可用的 B 站账号。");
        }
    });
    if app.publish.upload_append_mode {
        ui.field("目标稿件 BV / av 号").children(|ui| {
            ui.text_input(&mut app.publish.upload_append_to)
                .w_fill()
                .placeholder("例如 BV1GJ411x7h7 或 av170001");
            widgets::hint(ui, "将按列表顺序追加到当前账户稿件的末尾。追加前必须查询并核对稿件归属。");
        });
        let lookup_pending = app.async_rt.is_pending("publish.remote_video");
        let target_ready = !app.publish.upload_append_to.trim().is_empty()
            && app.upload_account_ready(&app.publish.upload_account);
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if ui
                .button(if lookup_pending { "查询中…" } else { "核对目标稿件" })
                .icon(IconName::Search)
                .outline()
                .disabled(lookup_pending || !target_ready)
                .clicked()
            {
                app.lookup_remote_video();
            }
            widgets::hint(ui, "只读查询原稿标题、UP 主 UID 与当前分 P 数量，不会修改线上稿件。");
        });
        if lookup_pending {
            widgets::hint(ui, "正在查询目标稿件…");
        } else if let Some((account_id, checked_target, result)) = &app.publish.remote_video {
            if *account_id != app.publish.upload_account.trim()
                || *checked_target != app.publish.upload_append_to.trim()
            {
                widgets::hint(ui, "账户或目标稿件已变更，请重新点击“核对目标稿件”。");
            } else {
                match result {
                    Ok(video) => {
                        let title = if video.title.trim().is_empty() { "（无标题）" } else { video.title.trim() };
                        widgets::hint(
                            ui,
                            format!(
                                "原稿：{title} · UP 主 {}（UID {}）· 当前 {} P",
                                if video.owner_name.trim().is_empty() { "未知" } else { video.owner_name.trim() },
                                video.owner_mid,
                                video.part_count
                            ),
                        );
                        if !video.parts.is_empty() {
                            let titles: Vec<String> = video
                                .parts
                                .iter()
                                .take(6)
                                .map(|part| {
                                    format!(
                                        "{}: {}",
                                        part.index,
                                        if part.title.is_empty() { "（无标题）" } else { part.title.as_str() }
                                    )
                                })
                                .collect();
                            let more = if video.parts.len() > 6 {
                                format!(" 等 {} P", video.parts.len())
                            } else {
                                String::new()
                            };
                            widgets::hint(ui, format!("现有分 P：{}{more}", titles.join(" / ")));
                        }
                        match bililiveloom_core::biliup::verify_remote_ownership(
                            video,
                            app.upload_account_uid(account_id),
                        ) {
                            Ok(()) => widgets::hint(
                                ui,
                                format!(
                                    "归属校验通过：该稿件属于当前所选账户（UID {}）。追加后原有 {} P 的标题与顺序保持不变。",
                                    video.owner_mid, video.part_count
                                ),
                            ),
                            Err(err) => widgets::inline_error(ui, &err),
                        }
                    }
                    Err(err) => widgets::inline_error(ui, err),
                }
            }
        }
    }

    if !app.publish.upload_append_mode {
        ui.separator();
        preset_picker(app, ui);
        ui.separator();
        widgets::section_header(ui, "稿件信息", "");
        cover_field(app, ui, cover_video);
        if app.publish.has_local_upload_files() {
            local_metadata_fields(&mut app.publish.upload_local_metadata, ui);
        }
        template_text_fields(&mut app.publish, ui);
        new_submission_fields(app, ui);
        ui.separator();
        publication_fields(&mut app.publish, ui);
    }

    ui.separator();
    widgets::section_header(ui, "传输选项", "");
    ui.field("提交接口").children(|ui| {
        if ui
            .select(
                &mut app.publish.upload_submit_pref,
                &[(0_usize, "app · 客户端"), (1_usize, "web · 网页端")],
            )
            .w_fill()
            .changed()
        {
            app.publish.upload_submit = if app.publish.upload_submit_pref == 1 {
                "web"
            } else {
                "app"
            }
            .into();
        }
    });
    transfer_fields(app, ui);
}

fn video_dialog() -> FileDialog {
    FileDialog::open_files().filter(
        "视频文件",
        &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm"],
    )
}

enum FileAction {
    Move { from: usize, to: usize },
    Remove(usize),
}

struct PartDrag(String);

fn files(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    widgets::section_header(ui, "投稿视频", "");
    if app.publish.upload_files.is_empty() {
        widgets::file_drop_zone(
            ui,
            "选择或拖放视频",
            "也可从已完成的任务中选择“送去上传”",
            &[],
            "publish.upload.add",
            video_dialog(),
        );
    }
    let mut action = None;
    let len = app.publish.upload_files.len();
    for (index, file) in app.publish.upload_files.iter().enumerate() {
        let (_, row) = ui
            .row()
            .w_fill()
            .gap(10)
            .items_center()
            .children_with_response(|ui| {
                let part = format!("P{}", index + 1);
                if len > 1 {
                    let handle = ui
                        .button(&part)
                        .ghost()
                        .small()
                        .tooltip("拖动调整分 P 顺序")
                        .response();
                    if ui.drag_source(&handle, || PartDrag(file.clone())) {
                        ui.drag_preview(|ui| {
                            ui.text(format!("{part} · {}", path_file_name(file)));
                        });
                    }
                } else {
                    ui.text(part).text_sm().muted().w(38);
                }
                ui.column().w_fill().gap(2).children(|ui| {
                    ui.text(path_file_name(file)).truncate();
                    ui.text(file).text_sm().muted().truncate();
                    if let Some(context) = &app.publish.upload_recording {
                        if context.files_with_danmaku.contains_key(file.trim()) {
                            ui.text(format!(
                                "直播间 {} · 开播 {}",
                                context.room_id,
                                widgets::short_time(context.started_at)
                            ))
                            .text_sm()
                            .muted()
                            .truncate();
                        }
                    }
                    match std::fs::metadata(file) {
                        Ok(meta) if meta.is_file() && meta.len() > 0 => {}
                        Ok(meta) if meta.is_file() => widgets::inline_error(ui, "空文件"),
                        _ => widgets::inline_error(ui, "文件不可读取"),
                    }
                });
                if ui
                    .button("上移")
                    .icon(IconName::ArrowUp)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip("上移一位")
                    .disabled(index == 0)
                    .clicked()
                {
                    action = Some(FileAction::Move {
                        from: index,
                        to: index - 1,
                    });
                }
                if ui
                    .button("下移")
                    .icon(IconName::ArrowDown)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip("下移一位")
                    .disabled(index + 1 == len)
                    .clicked()
                {
                    action = Some(FileAction::Move {
                        from: index,
                        to: index + 1,
                    });
                }
                if ui
                    .button("移除视频")
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip("移除视频")
                    .clicked()
                {
                    action = Some(FileAction::Remove(index));
                }
            });
        if let Some(PartDrag(path)) = ui.drop_target::<PartDrag>(&row).drop() {
            if let Some(from) = app
                .publish
                .upload_files
                .iter()
                .position(|file| file == &path)
            {
                action = Some(FileAction::Move { from, to: index });
            }
        }
    }
    match action {
        Some(FileAction::Move { from, to }) => {
            let file = app.publish.upload_files.remove(from);
            app.publish.upload_files.insert(to, file);
        }
        Some(FileAction::Remove(index)) => {
            let file = app.publish.upload_files.remove(index);
            if let Some(context) = &mut app.publish.upload_recording {
                context.files_with_danmaku.remove(file.trim());
            }
        }
        None => {}
    }
    if len > 1 {
        widgets::hint(
            ui,
            "拖动分 P 编号或使用上下箭头调整提交顺序。分 P 名称由上传引擎生成。",
        );
    }
}

fn template_text_fields(form: &mut PublishForm, ui: &mut Ui<'_>) {
    ui.field("视频标题").children(|ui| {
        ui.text_input(&mut form.upload_title)
            .w_fill()
            .placeholder("给成片起一个标题，支持变量");
        variable_buttons(ui, &mut form.upload_title);
        let preview = form.preview_upload_text(&form.upload_title);
        let title = preview.text.trim();
        preview_text(ui, &form.upload_title, title, &preview);
        let length = title.chars().count();
        if length > 80 {
            widgets::inline_error(ui, &format!("渲染后的标题为 {length} 字，最多 80 字。"));
        } else {
            widgets::hint(ui, format!("{length} / 80 字"));
        }
    });
    ui.field("简介").children(|ui| {
        ui.textarea(&mut form.upload_desc)
            .multiline(4)
            .max_rows(8)
            .w_fill()
            .placeholder("填写简介，支持变量");
        variable_buttons(ui, &mut form.upload_desc);
        let preview = form.preview_upload_text(&form.upload_desc);
        preview_text(ui, &form.upload_desc, &preview.text, &preview);
        widgets::hint(ui, format!("{} 字", preview.text.chars().count()));
    });
}

fn local_metadata_fields(metadata: &mut UploadLocalMetadata, ui: &mut Ui<'_>) {
    widgets::section_header(ui, "本地视频模板资料", "");
    widgets::hint(ui, "标题、简介和标签使用列表第一个视频的资料。");
    ui.grid(230.0).w_fill().gap(10).children(|ui| {
        ui.field("主播").children(|ui| {
            ui.text_input(&mut metadata.user).w_fill().placeholder("{{user}}");
        });
        ui.field("直播标题").children(|ui| {
            ui.text_input(&mut metadata.title).w_fill().placeholder("{{title}}");
        });
        ui.field("直播间号").children(|ui| {
            ui.text_input(&mut metadata.room).w_fill().placeholder("{{roomId}}");
            if let Err(error) = metadata.room_id() {
                widgets::inline_error(ui, error);
            }
        });
        ui.field("直播日期（本地时间）").children(|ui| {
            ui.text_input(&mut metadata.date)
                .w_fill()
                .placeholder("YYYY-MM-DD 或 YYYY-MM-DD HH:MM");
            if let Err(error) = metadata.date_time() {
                widgets::inline_error(ui, error);
            }
        });
    });
}

fn variable_buttons(ui: &mut Ui<'_>, text: &mut String) {
    ui.flow().w_fill().gap(4).items_center().children(|ui| {
        for variable in VARIABLES {
            if ui
                .button(variable)
                .ghost()
                .small()
                .tooltip("添加到输入末尾")
                .clicked()
            {
                text.push_str(variable);
            }
        }
    });
}

fn preview_text(ui: &mut Ui<'_>, template: &str, rendered: &str, preview: &UploadTextPreview) {
    if template.contains("{{") {
        ui.text("提交预览").text_sm().muted();
        ui.text(rendered);
        if !preview.missing.is_empty() {
            widgets::hint(
                ui,
                format!(
                    "当前素材缺少 {} 的值，提交时将保留变量原文。",
                    preview.missing.join("、")
                ),
            );
        }
    }
}

fn tag_field(form: &mut PublishForm, ui: &mut Ui<'_>) {
    ui.field("标签").children(|ui| {
        ui.text_input(&mut form.upload_tags)
            .w_fill()
            .placeholder("输入标签，用逗号分隔，例如 录播,切片");
        let mut tags: Vec<_> = upload_tag_values(&form.upload_tags).collect();
        let mut remove = None;
        if !tags.is_empty() {
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                for (index, tag) in tags.iter().enumerate() {
                    if ui
                        .button(tag)
                        .icon(IconName::Close)
                        .small()
                        .outline()
                        .tooltip("移除此标签")
                        .clicked()
                    {
                        remove = Some(index);
                    }
                }
            });
        }
        if let Some(index) = remove {
            tags.remove(index);
            form.upload_tags = tags.join(",");
        }
        let preview = form.preview_upload_text(&form.upload_tags);
        let rendered: Vec<_> = upload_tag_values(&preview.text).collect();
        let count = rendered.len();
        preview_text(ui, &form.upload_tags, &rendered.join("、"), &preview);
        if count > 12 {
            widgets::inline_error(ui, &format!("{count} / 12 个标签，请移除多余标签。"));
        } else {
            widgets::hint(ui, format!("{count} / 12 个标签"));
        }
    });
}

fn cover_field(app: &mut DesktopApp, ui: &mut Ui<'_>, cover_video: Option<&str>) {
    ui.field("封面图片（可选）").children(|ui| {
        widgets::path_picker(
            ui,
            &mut app.publish.upload_cover,
            "选择本地图片",
            "publish.upload.cover",
            FileDialog::open_file().filter("图片", &["png", "jpg", "jpeg", "webp"]),
            "选择封面",
        );
        if !app.publish.upload_cover.trim().is_empty() {
            if ui.button("清除所选图片").small().ghost().clicked() {
                app.publish.upload_cover.clear();
            }
        } else if let Some(cover) = app.publish.recording_cover() {
            let use_cover = !app.publish.effective_upload_cover().is_empty();
            if use_cover {
                ui.text(format!("录播封面 · {}", path_file_name(cover)))
                    .text_sm()
                    .muted()
                    .truncate();
            }
            let label = if use_cover {
                "移除录播封面"
            } else {
                "使用录播封面"
            };
            if ui.button(label).small().ghost().clicked() {
                if let Some(context) = &mut app.publish.upload_recording {
                    context.use_cover = !use_cover;
                }
            }
        }
        let cover = app.publish.effective_upload_cover();
        if !cover.is_empty()
            && !std::fs::metadata(cover)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            widgets::inline_error(ui, "封面图片不可读取。");
        }
        super::cover::show(app, ui, cover_video);
    });
}

fn new_submission_fields(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    tag_field(&mut app.publish, ui);
    ui.grid(230.0).w_fill().gap(12).children(|ui| {
        ui.field("投稿分区 tid").children(|ui| {
            ui.number_input(&mut app.publish.upload_tid, 1_u32..=99999)
                .w_fill();
        });
        ui.field("投稿类型").children(|ui| {
            ui.select(
                &mut app.publish.upload_copyright,
                &[(1_u8, "自制"), (2_u8, "转载")],
            )
            .w_fill();
        });
    });
    if app.publish.upload_copyright == 2 {
        ui.field("转载来源（必填）").children(|ui| {
            ui.text_input(&mut app.publish.upload_source)
                .w_fill()
                .placeholder("原始链接或作者授权说明");
        });
    }
}

fn publication_fields(form: &mut PublishForm, ui: &mut Ui<'_>) {
    widgets::section_header(ui, "发布与声音", "");
    ui.field("空间动态（可选，发布时同步发送）").children(|ui| {
        ui.textarea(&mut form.upload_dynamic)
            .multiline(2)
            .max_rows(6)
            .max_length(2000)
            .w_fill()
            .placeholder("发布时一并发送到空间动态，可留空");
        ui.text(format!(
            "{} / 2000 字",
            form.upload_dynamic.chars().count()
        ))
        .text_sm()
        .muted();
    });
    ui.field("定时发布（可选，本地时间 YYYY-MM-DD HH:MM）")
        .children(|ui| {
            ui.text_input(&mut form.upload_dtime)
                .w_fill()
                .placeholder("留空立即发布；例如 2026-12-27 20:00，须至少提前 4 小时");
            match form.upload_schedule_preview() {
                Ok(0) => {}
                Ok(ts) => {
                    widgets::hint(
                        ui,
                        format!(
                            "将于本地时间 {} 定时发布；若不足 4 小时会在预检前拦截。",
                            bililiveloom_core::biliup::format_upload_dtime(ts)
                        ),
                    );
                }
                Err(err) => {
                    widgets::inline_error(ui, &err);
                }
            }
        });
    if form.upload_copyright == 1 {
        ui.switch(&mut form.upload_no_reprint, "自制稿件禁止转载");
    } else {
        form.upload_no_reprint = false;
    }
    ui.flow().w_fill().gap(16).items_center().children(|ui| {
        ui.switch(&mut form.upload_dolby, "杜比音效");
        ui.switch(&mut form.upload_hires, "Hi-Res 无损音质");
    });
    ui.separator();
    widgets::section_header(ui, "互动与可见性", "");
    ui.switch(&mut form.upload_only_self, "仅自己可见");
    let client = form.upload_submit_pref == 0;
    let has_interaction = form.upload_up_selection_reply
        || form.upload_up_close_reply
        || form.upload_up_close_danmu;
    if !client {
        if has_interaction {
            widgets::inline_error(ui, "互动选项仅支持客户端接口，请关闭已选选项或切换提交接口。");
        } else {
            widgets::hint(ui, "客户端接口支持精选评论、关闭评论和关闭弹幕。");
        }
    }
    ui.flow().w_fill().gap(16).items_center().children(|ui| {
        let can_toggle_selection = client || form.upload_up_selection_reply;
        if ui.switch(&mut form.upload_up_selection_reply, "精选评论")
            .disabled(!can_toggle_selection).changed() && form.upload_up_selection_reply
        {
            form.upload_up_close_reply = false;
        }
        let can_toggle_reply = client || form.upload_up_close_reply;
        if ui.switch(&mut form.upload_up_close_reply, "关闭评论")
            .disabled(!can_toggle_reply).changed() && form.upload_up_close_reply
        {
            form.upload_up_selection_reply = false;
        }
        let can_toggle_danmaku = client || form.upload_up_close_danmu;
        ui.switch(&mut form.upload_up_close_danmu, "关闭弹幕").disabled(!can_toggle_danmaku);
    });
}

fn transfer_fields(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    ui.grid(230.0).w_fill().gap(12).children(|ui| {
        ui.field("上传线路（可选）").children(|ui| {
            let mut line_options: Vec<(String, &str)> =
                vec![(String::new(), "自动（不传 --line）")];
            for line in UPLOAD_LINES {
                line_options.push(((*line).to_string(), *line));
            }
            ui.select(&mut app.publish.upload_line, &line_options)
                .w_fill();
        });
        ui.field("单文件并发上传数（1–16，默认 3）").children(|ui| {
            ui.number_input(&mut app.publish.upload_limit, 1_u32..=16)
                .w_fill();
        });
    });
}

pub(crate) fn review(app: &DesktopApp, ui: &mut Ui<'_>, spec: &UploadSpec, video_ready: bool) {
    widgets::section_header(ui, "投稿前检查", "");
    let total_bytes: u64 = spec
        .files
        .iter()
        .filter_map(|file| std::fs::metadata(file).ok())
        .map(|metadata| metadata.len())
        .sum();
    let issues = upload_source_issues(spec, video_ready);
    ui.flow().w_fill().gap(16).items_center().children(|ui| {
        if video_ready {
            ui.text(format!("{} 个视频 · {}", spec.files.len(), human_size(total_bytes)))
                .text_sm();
        } else {
            ui.text("成片待生成").text_sm();
        }
        if !spec.append_only {
            ui.text(format!("标题 {} / 80 字", spec.title.chars().count()))
                .text_sm();
        }
    });
    if !issues.is_empty() {
        ui.alert(issues.join("\n")).title("投稿素材不可用").danger();
    }
    if let Err(error) = app.publish.validate_upload_local_metadata().map_err(str::to_owned)
        .and_then(|_| validate_spec(&TaskSpec::Upload(spec.clone())))
    {
        widgets::inline_error(ui, &error);
    } else if issues.is_empty() {
        if let Some(result) = app.publish.preflight.as_ref().filter(|_| {
            video_ready && app.publish.preflight_spec.as_ref() == Some(spec)
        }) {
            ui.alert(result).title("预检通过").success();
        }
    }
}

fn preset_picker(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let templates = &app.snapshot.presets.uploads;
    ui.field("投稿预设").children(|ui| {
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            let mut options = vec![(String::new(), "选择投稿预设")];
            options.extend(
                templates
                    .iter()
                    .map(|preset| (preset.id.clone(), preset.name.as_str())),
            );
            ui.select(&mut app.publish.upload_template_id, &options)
                .w(210.0);
            let selected = templates
                .iter()
                .find(|template| template.id == app.publish.upload_template_id);
            if ui
                .button("套用预设")
                .outline()
                .disabled(selected.is_none())
                .clicked()
            {
                if let Some(template) = selected {
                    app.publish.apply_upload_template(template);
                }
            }
        });
    });
}

pub(crate) fn preset_actions(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let selected = app.snapshot.presets.uploads.iter()
        .find(|template| template.id == app.publish.upload_template_id)
        .cloned();
    ui.flow().w_fill().gap(8).items_center().justify_end().children(|ui| {
        ui.text_input(&mut app.publish.upload_template_name)
            .w(180.0)
            .max_length(40)
            .placeholder("新的预设名称");
        let name = app.publish.upload_template_name.trim().to_string();
        let name_exists = app.snapshot.presets.uploads.iter().any(|template| template.name == name);
        let can_save_new = !name.is_empty() && !name_exists;
        if let Some(template) = selected {
            if ui.button("删除预设").small().ghost().clicked() {
                app.confirm_upload_template_delete = Some(template.id.clone());
            }
            if ui
                .button("重命名预设")
                .small()
                .outline()
                .disabled(!can_save_new)
                .clicked()
            {
                match app.backend.rename_upload_template(&template.id, &name) {
                    Ok(()) => {
                        app.publish.upload_template_name.clear();
                        app.refresh_snapshot();
                        app.async_rt
                            .toast("预设已重命名", &name, ToastTone::Success);
                    }
                    Err(err) => app
                        .async_rt
                        .toast("无法重命名预设", err, ToastTone::Warning),
                }
            }
            if ui
                .button("另存为")
                .small()
                .outline()
                .disabled(!can_save_new)
                .clicked()
            {
                app.save_upload_template_named(&name, false);
            }
            if ui.button("保存预设").small().outline().clicked() {
                app.confirm_upload_template_overwrite = Some(template.name);
            }
        } else if ui
            .button("保存预设")
            .small()
            .outline()
            .disabled(!can_save_new)
            .clicked()
        {
            app.save_upload_template_named(&name, false);
        }
        if name_exists {
            widgets::inline_error(ui, "已有同名预设，请填写其他名称。");
        }
    });
}
