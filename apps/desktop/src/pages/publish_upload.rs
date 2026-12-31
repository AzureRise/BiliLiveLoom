use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::forms::{
    path_file_name, upload_source_issues, upload_tag_values, UploadPlan, UploadTextPreview,
};
use crate::widgets;
use bililiveloom_core::models::{human_size, validate_spec, TaskSpec, UploadSpec};
use cpui::{FileDialog, IconName, Ui};

const VARIABLES: [(&str, &str); 14] = [
    ("{{filename}}", "视频文件名，含扩展名，例如 录播.mp4"),
    ("{{stem}}", "视频文件名，去掉最后一个扩展名，例如 录播"),
    ("{{index}}", "分 P 序号，从 1 开始。稿件标题、简介和标签取 1。"),
    ("{{now}}", "录制开始日期（年.月.日），例如 2026.01.09。无录制信息时取草稿日期。"),
    ("{{yyyy}}", "录制开始年份（四位），无录制信息时取草稿年份。"),
    ("{{MM}}", "录制开始月份（01–12），无录制信息时取草稿月份。"),
    ("{{dd}}", "录制开始当天是几号（01–31），无录制信息时取草稿日期。"),
    ("{{HH}}", "录制开始的小时（00–23），无录制信息时取草稿时间。"),
    ("{{mm}}", "录制开始的分钟（00–59），无录制信息时取草稿时间。"),
    ("{{ss}}", "录制开始的秒数（00–59），无录制信息时取草稿时间。"),
    ("{{title}}", "视频对应的直播标题，从关联的录制场次读取。"),
    ("{{user}}", "视频对应的主播昵称，从关联的录制场次读取。"),
    ("{{roomId}}", "视频对应的直播间号，从关联的录制场次读取。"),
    ("{{hasDanmaStr}}", "已匹配弹幕时显示“有弹幕”，确认无弹幕时留空。未知时提示缺值。"),
];

#[path = "publish_upload/preview.rs"]
mod preview;
pub(crate) use preview::{Status, sample_preview};
pub(super) use preview::show;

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

struct FieldErrors {
    title: Vec<String>,
    tags: Vec<String>,
    tid: Vec<String>,
    dtime: Vec<String>,
    cover: Vec<String>,
    videos: Vec<String>,
}

fn preflight_field_errors(app: &DesktopApp) -> FieldErrors {
    let empty = || FieldErrors {
        title: Vec::new(),
        tags: Vec::new(),
        tid: Vec::new(),
        dtime: Vec::new(),
        cover: Vec::new(),
        videos: Vec::new(),
    };
    if app.publish.upload_append_mode || app.publish.preflight.is_none() {
        return empty();
    }
    let spec = app.publish.upload_spec();
    if app.publish.preflight_spec.as_ref() != Some(&spec) {
        return empty();
    }
    let Some(outcome) = &app.publish.preflight else {
        return empty();
    };
    let errors = |field: &str| outcome.field_errors(field);
    FieldErrors {
        title: errors("title"),
        tags: errors("tags"),
        tid: errors("tid"),
        dtime: errors("dtime"),
        cover: errors("cover"),
        videos: errors("videos"),
    }
}

fn inline_errors(ui: &mut Ui<'_>, errors: &[String]) {
    for error in errors {
        widgets::inline_error(ui, error);
    }
}

pub(crate) fn fields(app: &mut DesktopApp, ui: &mut Ui<'_>, cover_video: Option<&str>) {
    let field_errors = preflight_field_errors(app);
    ui.field("上传账户").children(|ui| {
        if widgets::account_select(ui, &mut app.publish.upload_account, &app.snapshot.accounts.accounts, None) {
            app.publish.remote_video = None;
            app.publish.remote_videos = None;
            app.publish.remote_video_pick.clear();
        }
        if !app.upload_account_ready(&app.publish.upload_account) {
            widgets::inline_error(ui, "请在账户页登录并选择可用的 B 站账号。");
        }
    });
    if app.publish.upload_append_mode {
        ui.field("目标稿件 BV / av 号").children(|ui| {
            if ui.text_input(&mut app.publish.upload_append_to)
                .w_fill()
                .placeholder("例如 BV1GJ411x7h7 或 av170001").changed() {
                app.publish.remote_video = None;
            }
            widgets::hint(ui, "将按列表顺序追加到当前账户稿件的末尾。追加前必须查询并核对稿件归属。");
            widgets::hint(ui, "追加分 P 会直接修改线上稿件；若传输中断，重试前请先核对当前分 P 数，避免重复追加。追加只提交文件与顺序，不携带新稿标题、封面与投稿资料。");
        });
        let lookup_pending = app.async_rt.is_pending("publish.remote_video");
        let list_pending = app.async_rt.is_pending("publish.remote_videos");
        let target_ready = !app.publish.upload_append_to.trim().is_empty()
            && app.upload_account_ready(&app.publish.upload_account);
        let can_list = app.upload_account_ready(&app.publish.upload_account);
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
            if ui
                .button(if list_pending { "列出中…" } else { "列出我的稿件" })
                .outline()
                .disabled(list_pending || !can_list)
                .clicked()
            {
                app.list_remote_videos();
            }
            widgets::hint(ui, "只读查询原稿标题、UP 主 UID 与当前分 P 数量，不会修改线上稿件。");
        });
        if list_pending {
            widgets::hint(ui, "正在读取当前账户的投稿列表…");
        } else if let Some((listed_account, result)) = &app.publish.remote_videos {
            if *listed_account != app.publish.upload_account.trim() {
                widgets::hint(ui, "账户已变更，请重新点击“列出我的稿件”。");
            } else {
                match result {
                    Ok(videos) if videos.is_empty() => {
                        widgets::hint(ui, "当前账户没有可追加的已投稿稿件。");
                    }
                    Ok(videos) => {
                        let mut options: Vec<(String, String)> = vec![(String::new(), "从稿件列表选择…".into())];
                        options.extend(
                            videos
                                .iter()
                                .map(|video| (video.bvid.clone(), video.label())),
                        );
                        let selected = ui
                            .select(&mut app.publish.remote_video_pick, &options)
                            .w_fill();
                        if selected.changed() && !app.publish.remote_video_pick.trim().is_empty() {
                            app.publish.upload_append_to = app.publish.remote_video_pick.trim().to_string();
                            app.publish.remote_video = None;
                            app.lookup_remote_video();
                        }
                    }
                    Err(err) => widgets::inline_error(ui, err),
                }
            }
        }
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
        if app.page == crate::app::Page::Create {
            preset_picker(app, ui);
            ui.separator();
        }
        widgets::section_header(ui, "稿件信息", "");
        cover_field(app, ui, cover_video, &field_errors.cover);
        template_text_fields(app, ui, &field_errors.title);
        new_submission_fields(app, ui, &field_errors);
        ui.separator();
        publication_fields(app, ui, &field_errors.dtime);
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
    crate::pages::tools::params::upload_transfer(ui, &mut app.publish.upload_line, &mut app.publish.upload_limit);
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

pub(crate) fn file_cards(app: &mut DesktopApp, ui: &mut Ui<'_>, selectable: bool) {
    if app.publish.upload_files.is_empty() && selectable {
        widgets::file_drop_zone(
            ui, "选择或拖放视频", "也可从已完成的任务中选择“送去上传”",
            &[], false, "publish.upload.add", video_dialog(),
        );
        return;
    }

    let theme = ui.theme();
    let len = app.publish.upload_files.len();
    let mut action = None;
    let mut selected = None;
    let offset = preview::part_offset(app);
    // One virtualized child owns scrolling inside the standard preview frame.
    let response = widgets::file_preview_frame(ui, 1, |ui| {
        let list = ui.list(len).row_height(42.).fill().h(162.).scrollbar_gutter().show(|ui,index| {
            let file = &app.publish.upload_files[index];
            let (_, row) = ui.container(widgets::file_preview_row(ui))
                .children_with_response(|ui| {
                    let part = offset.map_or_else(|| "待核对".to_owned(), |n| format!("P{}", index + 1 + n));
                    let handle = ui.button(&part).ghost().small()
                        .tooltip("拖动调整顺序").response();
                    if selectable && len > 1 && ui.drag_source(&handle, || PartDrag(file.clone())) {
                        ui.drag_preview(|ui| { ui.text(path_file_name(file)); });
                    }
                    let label = path_file_name(file);
                    let chars: Vec<_> = label.chars().collect();
                    let label = if chars.len() > 58 {
                        format!("{}…{}", chars[..35].iter().collect::<String>(),
                            chars[chars.len() - 21..].iter().collect::<String>())
                    } else {
                        label
                    };
                    let active = app.publish.upload_selected_part.as_ref() == Some(file);
                    let name_style = cpui::Style::row().w_fill().items_center().px(6).h(28);
                    let name_style = if active { name_style.border(1, theme.accent) } else { name_style };
                    let (_, name) = ui.container(name_style).children_with_response(|ui| {
                        ui.text(label).w_fill().truncate();
                    });
                    if name.hovered() {
                        ui.tooltip(&name, file);
                    }
                    if name.clicked() {
                        selected = Some(file.clone());
                    }
                    if selectable {
                        for (label, icon, to) in [
                            ("上移", IconName::ArrowUp, index.checked_sub(1)),
                            ("下移", IconName::ArrowDown, (index + 1 < len).then_some(index + 1)),
                        ] {
                            if ui.button(label).icon(icon).ghost().small().icon_only()
                                .tooltip(label).disabled(to.is_none()).clicked() {
                                if let Some(to) = to {
                                    action = Some(FileAction::Move { from: index, to });
                                }
                            }
                        }
                        if ui.button("移除视频").icon(IconName::Close).ghost().small()
                            .icon_only().tooltip("移除视频").clicked() {
                            action = Some(FileAction::Remove(index));
                        }
                    }
                });
            if selectable {
                if let Some(PartDrag(path)) = ui.drop_target::<PartDrag>(&row).drop() {
                    if let Some(from) = app.publish.upload_files.iter().position(|file| file == &path) {
                        action = Some(FileAction::Move { from, to: index });
                    }
                }
            }
        });
        if selectable && let Some(row) = app.publish.upload_status.reveal_left.take() && row < len {
            ui.scroll_to_row(&list, row);
        }
    });
    if selectable {
        let add = ui.context_menu(&response).children(|ui| {
            ui.menu_item("追加文件…").clicked()
        }).unwrap_or(false);
        if add || ui.shortcut_pressed(cpui::Shortcut::command('o'))
            || (response.clicked() && selected.is_none() && action.is_none())
        {
            ui.show_file_dialog("publish.upload.add", video_dialog());
        }
    }

    if let Some(file) = selected {
        app.publish.upload_status.reveal_right = app.publish.upload_files.iter().position(|f| f == &file);
        app.publish.upload_selected_part = Some(file);
    }
    match action {
        Some(FileAction::Move { from, to }) => {
            let file = app.publish.upload_files.remove(from);
            app.publish.upload_files.insert(to, file);
        }
        Some(FileAction::Remove(index)) => {
            let file = app.publish.upload_files.remove(index);
            app.publish.upload_part_titles.remove(&file);
            if app.publish.upload_selected_part.as_ref() == Some(&file) {
                app.publish.upload_selected_part = app.publish.upload_files.get(index.min(app.publish.upload_files.len().saturating_sub(1))).cloned();
            }
            crate::forms::UploadRecordingContext::forget(&mut app.publish.upload_recording, &file);
        }
        None => {}
    }
}

fn files(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    ui.row().w_fill().items_center().children(|ui| {
        ui.text("上传文件").font_semibold();
        ui.spacer();
        if ui.button("添加文件").icon(IconName::Plus).outline().small().clicked() {
            ui.show_file_dialog("publish.upload.add", video_dialog());
        }
    });
    file_cards(app, ui, true);
    inline_errors(ui, &preflight_field_errors(app).videos);
}

fn template_text_fields(app: &mut DesktopApp, ui: &mut Ui<'_>, title_errors: &[String]) {
    let form = &mut app.publish;
    ui.field("视频标题").children(|ui| {
        ui.text_input(&mut form.upload_title)
            .w_fill()
            .placeholder("给成片起一个标题，支持变量");
        variable_buttons(ui, &mut form.upload_title);
        let preview = form.preview_upload_text(&form.upload_title);
        let title = preview.text.trim();
        if !preview.missing.is_empty() {
            widgets::inline_error(ui, &format!("标题缺少变量值：{}", preview.missing.join("、")));
        }
        let length = title.chars().count();
        if length > 80 {
            widgets::inline_error(ui, &format!("渲染后的标题为 {length} 字，最多 80 字。"));
        } else {
            widgets::hint(ui, format!("{length} / 80 字"));
        }
        inline_errors(ui, title_errors);
    });
    part_title_field(app, ui);
    let form = &mut app.publish;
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

fn part_title_field(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let form = &mut app.publish;
    ui.field("分 P 标题").children(|ui| {
        ui.text_input(&mut form.upload_part_title).w_fill().placeholder("留空使用文件名");
        variable_buttons(ui, &mut form.upload_part_title);
        let selected = form.upload_selected_part.as_ref()
            .and_then(|key| form.upload_files.iter().position(|file| file == key)).unwrap_or(0);
        if let Some(file) = form.upload_files.get(selected).cloned() {
            let remote_count = form.upload_part_offset();
            let index = selected + 1 + remote_count;
            let title = form.part_title(&file, index);
            widgets::hint(ui, format!("P{index} · {title}"));
            let override_title = form.upload_part_titles.entry(file.clone()).or_default();
            ui.text_input(override_title).w_fill().placeholder("仅修改选中的分 P");
            if ui.button("恢复模板").ghost().small().clicked() {
                form.upload_part_titles.remove(&file);
            }
        }
        if let Err(message) = form.validate_part_titles() {
            widgets::inline_error(ui, &message);
        }
    });
}

fn variable_buttons(ui: &mut Ui<'_>, text: &mut String) {
    ui.flow().w_fill().gap(4).items_center().children(|ui| {
        for (variable, meaning) in VARIABLES {
            if ui
                .button(variable)
                .ghost()
                .small()
                .tooltip(meaning)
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
                    "缺少 {} 的值，请将带有对应信息的视频放在首位或移除变量。",
                    preview.missing.join("、")
                ),
            );
        }
    }
}

fn tag_field(app: &mut DesktopApp, ui: &mut Ui<'_>, tag_errors: &[String]) {
    let pending = app.async_rt.is_pending("publish.recommend_tags");
    let can_recommend = app.upload_account_ready(&app.publish.upload_account)
        && app.snapshot.tools.available("biliup");
    let mut request_tags = false;
    let mut add_tag: Option<String> = None;
    ui.field("标签").children(|ui| {
        let form = &mut app.publish;
        ui.text_input(&mut form.upload_tags)
            .w_fill()
            .placeholder("输入标签，用逗号分隔，例如 录播,切片");
        let mut tags: Vec<_> = upload_tag_values(&form.upload_tags).map(str::to_string).collect();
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
        let rendered: Vec<_> = upload_tag_values(&preview.text).map(str::to_string).collect();
        let count = rendered.len();
        preview_text(ui, &form.upload_tags, &rendered.join("、"), &preview);
        if count > 12 {
            widgets::inline_error(ui, &format!("{count} / 12 个标签，请移除多余标签。"));
        } else {
            widgets::hint(ui, format!("{count} / 12 个标签"));
        }
        inline_errors(ui, tag_errors);
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if ui
                .button(if pending { "获取中…" } else { "获取推荐标签" })
                .outline()
                .small()
                .disabled(pending || !can_recommend)
                .clicked()
            {
                request_tags = true;
            }
            widgets::hint(ui, "根据当前标题与分区向 B 站查询推荐标签（只读）。");
        });
    });
    if request_tags {
        app.load_tag_suggestions();
    }
    if let Some(result) = &app.publish.upload_tag_suggestions {
        match result {
            Ok(suggestions) => {
                ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    for tag in suggestions.iter().take(12) {
                        if ui.button(format!("+ {tag}")).small().outline().clicked() {
                            add_tag = Some(tag.clone());
                        }
                    }
                });
            }
            Err(err) => widgets::inline_error(ui, err),
        }
    }
    if let Some(tag) = add_tag {
        let mut tags: Vec<String> = upload_tag_values(&app.publish.upload_tags)
            .map(str::to_string)
            .collect();
        if !tags.iter().any(|existing| existing == &tag) {
            tags.push(tag);
            app.publish.upload_tags = tags.join(",");
        }
    }
}

fn cover_field(app: &mut DesktopApp, ui: &mut Ui<'_>, cover_video: Option<&str>, cover_errors: &[String]) {
    app.publish.refresh_upload_cover();
    ui.row().w_fill().gap(12).children(|ui| {
        ui.row().w(88).gap(3).items_center().children(|ui| {
            ui.text("封面");
            ui.button("?").ghost().small()
                .tooltip("默认按 P1 的场次与文件名匹配，可手动更换或设计封面。");
        });
        ui.column().w_fill().gap(6).children(|ui| {
            super::cover::show(app, ui, cover_video);
            inline_errors(ui, cover_errors);
        });
    });
}

fn new_submission_fields(app: &mut DesktopApp, ui: &mut Ui<'_>, errors: &FieldErrors) {
    tag_field(app, ui, &errors.tags);
    let categories_pending = app.async_rt.is_pending("publish.categories");
    let can_query_categories = app.upload_account_ready(&app.publish.upload_account)
        && app.snapshot.tools.available("biliup");
    let mut request_categories = false;
    ui.grid(230.0).w_fill().gap(12).children(|ui| {
        ui.field("投稿分区 tid").children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.number_input(&mut app.publish.upload_tid, 1_u32..=99999)
                    .w_fill();
                if ui
                    .button(if categories_pending { "查询中…" } else { "分区列表" })
                    .outline()
                    .small()
                    .disabled(categories_pending || !can_query_categories)
                    .clicked()
                {
                    request_categories = true;
                }
            });
            inline_errors(ui, &errors.tid);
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
    if request_categories {
        app.load_upload_categories();
    }
    if let Some((account_id, result)) = &app.publish.upload_categories {
        if *account_id != app.publish.upload_account.trim() {
            widgets::hint(ui, "账户已变更，请重新获取分区列表。");
        } else {
            match result {
                Ok(categories) => {
                    let options: Vec<(u32, String)> = categories
                        .iter()
                        .map(|category| (category.id, format!("{} · {}", category.id, category.path)))
                        .collect();
                    let rendered: Vec<(u32, &str)> = options
                        .iter()
                        .map(|(id, label)| (*id, label.as_str()))
                        .collect();
                    ui.field("从分区列表选择").children(|ui| {
                        if ui.select(&mut app.publish.upload_tid, &rendered).w_fill().changed() {
                            // selection writes directly into tid
                        }
                    });
                }
                Err(err) => widgets::inline_error(ui, err),
            }
        }
    }
}

fn publication_fields(app: &mut DesktopApp, ui: &mut Ui<'_>, dtime_errors: &[String]) {
    let form = &mut app.publish;
    widgets::section_header(ui, "发布与声音", "");
    ui.field("空间动态（可选，发布时同步发送）").children(|ui| {
        ui.textarea(&mut form.upload_dynamic)
            .multiline(2)
            .max_rows(6)
            .max_length(2000)
            .w_fill()
            .placeholder("发布时一并发送到空间动态，可留空");
        let preview = form.preview_upload_text(&form.upload_dynamic);
        preview_text(ui, &form.upload_dynamic, &preview.text, &preview);
        ui.text(format!(
            "{} / 2000 字",
            preview.text.chars().count()
        ))
        .text_sm()
        .muted();
    });
    ui.field("预约 / 定时发布（可选，本地时间 YYYY-MM-DD HH:MM）")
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
                            "将于本地时间 {} 定时发布；app 与 web 接口均须至少提前 4 小时，不足时会在预检和提交前拦截。",
                            bililiveloom_core::biliup::format_upload_dtime(ts)
                        ),
                    );
                }
                Err(err) => {
                    widgets::inline_error(ui, &err);
                }
            }
            inline_errors(ui, dtime_errors);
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
    ui.switch(
        &mut form.upload_no_watermark,
        "关闭平台自动水印（--extra-fields watermark.state=0）",
    );
    widgets::hint(
        ui,
        "水印通过 biliup --extra-fields 发送；随包 CLI 的干跑与预检已接受该参数，实际线上效果需在授权测试稿件上核对。",
    );
    ui.separator();
    widgets::section_header(ui, "暂不支持直接配置的资料", "");
    widgets::hint(
        ui,
        "话题、创作声明在当前随包 biliup 1.5.1 通道没有提交参数（extra_fields 未经线上验证），本版未提供输入框，避免界面可填但提交时静默丢失。",
    );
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
    ui.separator();
    widgets::section_header(ui, "投稿后处理（可选）", "");
    ui.grid(260.0).w_fill().gap(12).children(|ui| {
        ui.field("审核通过后加入合集小节 ID（可选）").children(|ui| {
            ui.text_input(&mut form.upload_post.season_section)
                .w_fill()
                .placeholder("数字小节 ID，留空不加入合集");
            widgets::hint(ui, "需要授权账号并已创建合集小节；失败可单独重试此步骤。");
        });
    });
    ui.field("审核通过后发布评论（可选）").children(|ui| {
        ui.textarea(&mut form.upload_post.comment)
            .multiline(2)
            .max_rows(4)
            .max_length(1000)
            .w_fill()
            .placeholder("留空不发布评论；最高 1000 字");
        ui.text(format!("{} / 1000 字", form.upload_post.comment.chars().count()))
            .text_sm()
            .muted();
        ui.switch(&mut form.upload_post.pin_comment, "审核通过后置顶该评论");
    });
    ui.switch(
        &mut form.upload_post.recycle_source,
        "审核通过后将本次上传的源文件移至应用回收站（默认关闭）",
    );
    widgets::hint(
        ui,
        "回收只在稿件审核通过、本次为新投稿、源文件未被修改或替换，且未被其他投稿或任务引用时执行；追加分 P 永不回收。评论、置顶与合集为真实写操作，仅在填写/选择后才会执行，失败只重试对应步骤，已成功的步骤不会重复执行。",
    );
}

pub(crate) fn review(app: &DesktopApp, ui: &mut Ui<'_>, plan: &UploadPlan, video_ready: bool) {
    let spec = &plan.spec;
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
    if let Err(error) = app.publish.validate_upload_variables(plan)
        .and_then(|_| validate_spec(&TaskSpec::Upload(spec.clone())))
    {
        widgets::inline_error(ui, &error);
    } else if issues.is_empty() {
        if let Some(outcome) = app.publish.preflight.as_ref().filter(|_| {
            video_ready && app.publish.preflight_spec.as_ref() == Some(spec)
        }) {
            if outcome.ok {
                ui.alert(&outcome.summary).title("预检通过").success();
            } else {
                ui.alert(&outcome.summary).title("预检未通过").warning();
            }
            if let Some(report) = &outcome.report {
                let mut lines: Vec<String> = Vec::new();
                for check in &report.checks {
                    if check.status != "ok" && !check.message.is_empty() {
                        lines.push(format!("{} · {}：{}", check.status, check.name, check.message));
                    }
                }
                for warning in &report.warnings {
                    lines.push(format!("提醒：{warning}"));
                }
                if let Some(duplicate) = &report.duplicate {
                    lines.push(format!("可能重复投稿：{duplicate}"));
                }
                if !lines.is_empty() {
                    widgets::hint(ui, lines.join("\n"));
                }
            }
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
            let changed = ui.select(&mut app.publish.upload_template_id, &options)
                .w(210.0).changed();
            let selected = templates
                .iter()
                .find(|template| template.id == app.publish.upload_template_id);
            let reapply = ui
                .button("重新套用")
                .outline()
                .disabled(selected.is_none())
                .clicked();
            if changed || reapply {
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
