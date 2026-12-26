use crate::app::{DesktopApp, Page};
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{PublishTab, DOWNLOAD_QUALITIES, DOWNLOAD_QUALITY_LABELS, SUB_QUALITIES};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Style, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let mut do_auth = false;
    let mut do_login = false;
    let mut do_preflight = false;
    let mut do_upload = false;
    let mut do_download = false;
    let mut do_preview_sync = false;
    let mut do_sync = false;
    let mut do_add_sub = false;
    let mut do_check_all_subs = false;
    let mut do_check_sub: Option<String> = None;
    let mut do_toggle_sub: Option<(String, bool)> = None;
    let mut do_remove_sub: Option<String> = None;
    let mut do_webdav = false;
    let mut go_tasks = false;
    let biliup_ready = app.snapshot.tools.available("biliup");

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "发布中心", app.page.subtitle(), |ui| {
            if ui.button("任务队列").icon(IconName::Layers).outline().clicked() {
                app.tasks.selected_id = None;
                go_tasks = true;
            }
        });
        ui.tabs(&mut app.publish.tab, &PublishTab::ALL);
        if !biliup_ready && !matches!(app.publish.tab, PublishTab::Sync | PublishTab::Webdav) {
            ui.alert("biliup CLI 不可用。上传、登录检查与视频下载会明确失败，直到在设置中配置 biliup.exe 或把它放到程序旁的 tools 目录。").title("缺少 biliup 引擎").warning();
        }

        match app.publish.tab {
            PublishTab::Upload => upload_tab(
                app,
                ui,
                &mut do_auth,
                &mut do_login,
                &mut do_preflight,
                &mut do_upload,
            ),
            PublishTab::Download => download_tab(app, ui, &mut do_download),
            PublishTab::Sync => sync_tab(app, ui, &mut do_preview_sync, &mut do_sync),
            PublishTab::Subscribe => subscribe_tab(
                app,
                ui,
                &mut do_add_sub,
                &mut do_check_all_subs,
                &mut do_check_sub,
                &mut do_toggle_sub,
                &mut do_remove_sub,
            ),
            PublishTab::Webdav => webdav_tab(app, ui, &mut do_webdav),
        }
    });

    if do_auth { app.check_upload_auth(); }
    if do_login { app.open_login_console(); }
    if do_preflight { app.preflight_upload(); }
    if do_upload { app.submit_upload(); }
    if do_download { app.submit_download(); }
    if do_preview_sync { app.preview_sync(); }
    if do_sync { app.submit_sync(); }
    if do_add_sub { app.add_subscription(); }
    if do_check_all_subs { app.check_all_subscriptions(true); }
    if let Some(id) = do_check_sub { app.check_subscription(&id); }
    if let Some((id, enabled)) = do_toggle_sub {
        app.async_rt.spawn(app.backend.clone(), "publish.sub.toggle", false, None, move |b| {
            b.set_subscription_enabled(&id, enabled).map(|_| Payload::None)
        });
    }
    if let Some(id) = do_remove_sub { app.confirm_subscription_remove = Some(id); }
    if do_webdav { app.submit_webdav(); }
    if go_tasks { app.navigate(Page::Tasks); }
}

fn upload_tab(
    app: &mut DesktopApp,
    ui: &mut Ui<'_>,
    do_auth: &mut bool,
    do_login: &mut bool,
    do_preflight: &mut bool,
    do_upload: &mut bool,
) {
    let auth_pending = app.async_rt.is_pending("publish.auth");
    let preflight_pending = app.async_rt.is_pending("publish.preflight");
    let mut info_changed = false;

    widgets::card(ui, |ui| {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            let t = ui.theme();
            ui.heading("biliup 账号");
            ui.spacer();
            match &app.publish.auth {
                None => {
                    widgets::dot(ui, t.muted_foreground, 8.0);
                    ui.text(if auth_pending { "正在检查登录态…" } else { "尚未检查登录态" }).text_sm().muted();
                }
                Some(auth) if auth.logged_in => {
                    widgets::dot(ui, t.success, 8.0);
                    ui.text(auth.display()).text_sm();
                }
                Some(auth) => {
                    widgets::dot(ui, t.warning, 8.0);
                    ui.text(format!("{} · {}", auth.display(), auth_status_label(&auth.status))).text_sm().muted();
                }
            }
            if ui.button(if auth_pending { "检查中…" } else { "刷新登录态" }).icon(IconName::Refresh).outline().small().disabled(auth_pending).clicked() {
                *do_auth = true;
            }
            if ui.button("打开登录终端").icon(IconName::LogIn).primary().small().clicked() {
                *do_login = true;
            }
        });
        widgets::hint(ui, "登录在独立终端中由 biliup 完成扫码；本应用不读取、保存或显示 Cookie。修改 biliup 账号名后，请重新检查登录态。");
    });

    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "投稿视频", "可添加多个视频文件；分 P 与一致性由 biliup 提交接口处理");
                if app.publish.upload_files.is_empty() {
                    widgets::inset(ui, |ui| {
                        widgets::hint(ui, "尚未添加文件。选择本地视频，或把视频拖进窗口；也可以从任务完成后点击“送去上传”。");
                    });
                } else {
                    let mut remove: Option<usize> = None;
                    for (i, file) in app.publish.upload_files.iter().enumerate() {
                        let file_issue = match std::fs::metadata(file) {
                            Ok(meta) if meta.is_file() && meta.len() > 0 => None,
                            Ok(meta) if meta.is_file() => Some("空文件"),
                            _ => Some("文件不存在"),
                        };
                        ui.container(Style::row().w_fill().gap(10).items_center().px(10).py(6).bg(ui.theme().muted).rounded(ui.theme().radius)).children(|ui| {
                            ui.text(format!("{:02}", i + 1)).text_sm().muted().w(26);
                            ui.column().w_fill().gap(1).children(|ui| {
                                ui.text(crate::forms::path_file_name(file)).truncate();
                                ui.text(file).text_sm().muted().truncate();
                                if let Some(issue) = file_issue {
                                    widgets::inline_error(ui, issue);
                                }
                            });
                            if ui.button("移除视频").icon(IconName::Close).ghost().small().icon_only().tooltip("移除").clicked() {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(i) = remove {
                        app.publish.upload_files.remove(i);
                        app.publish.preflight = None;
                    }
                }
                if ui.button("添加视频文件").icon(IconName::Plus).outline().clicked() {
                    ui.show_file_dialog(
                        "publish.upload.add",
                        FileDialog::open_files().filter("视频文件", &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm"]),
                    );
                }
            });

            widgets::card(ui, |ui| {
                let append_mode = app.publish.upload_append_mode;
                if append_mode {
                    widgets::section_header(ui, "追加设置", "只新增分 P；不修改原稿件的标题、简介、标签、封面与可见性");
                } else {
                    widgets::section_header(ui, "投稿信息", "填写标题、简介与标签；其余参数会交给 biliup 提交");
                }
                if ui.switch(&mut app.publish.upload_append_mode, "追加分 P 到已有稿件（不新建投稿）").changed() {
                    info_changed = true;
                }
                if !app.publish.upload_append_mode {
                let upload_templates = app.snapshot.presets.uploads.clone();
                ui.field("投稿模板（保存文案与发布选项，不含文件、账号、封面）").children(|ui| {
                    // A wrapping flow keeps every control reachable at the
                    // 1180px minimum window as well as on the wide desktop.
                    ui.flow().w_fill().gap(8).items_center().children(|ui| {
                        let mut template_options: Vec<(String, &str)> = vec![(String::new(), "选择已保存的模板…")];
                        for preset in &upload_templates {
                            template_options.push((preset.id.clone(), preset.name.as_str()));
                        }
                        ui.select(&mut app.publish.upload_template_id, &template_options).w(230.0);
                        let selected = upload_templates.iter().find(|t| t.id == app.publish.upload_template_id).cloned();
                        if ui.button("套用模板").small().outline().disabled(selected.is_none()).clicked() {
                            if let Some(template) = selected.clone() {
                                let files = app.publish.upload_files.clone();
                                app.publish.apply_upload_template(&template, &files);
                                info_changed = true;
                                let visibility = if template.only_self { "仅自己可见" } else { "公开可见" };
                                let type_label = if template.copyright == 2 { "转载" } else if template.no_reprint { "自制 · 禁止转载" } else { "自制" };
                                app.async_rt.toast(
                                    "已套用投稿模板",
                                    format!("{} · 已套用标题、简介、标签、分区与发布选项（{visibility}，{type_label}）；文件/日期变量已按第一个已选文件与当前时间渲染，未选文件或直播变量保留原样；文件、账号、封面保持不变", template.name),
                                    ToastTone::Info,
                                );
                            }
                        }
                        ui.text("模板名称").text_sm().muted();
                        ui.text_input(&mut app.publish.upload_template_name).w(160.0).max_length(40).placeholder("例如：读评论模板");
                        let typed_name = app.publish.upload_template_name.trim().to_string();
                        let name_exists = !typed_name.is_empty() && upload_templates.iter().any(|t| t.name == typed_name);
                        if ui.button(if name_exists { "更新模板…" } else { "保存模板" }).small().outline().disabled(typed_name.is_empty()).clicked() {
                            if name_exists {
                                // Never overwrite an existing template silently.
                                app.confirm_upload_template_overwrite = Some(typed_name);
                            } else {
                                app.save_upload_template_named(&typed_name, false);
                            }
                        }
                        if let Some(template) = selected {
                            if ui.button("删除模板").small().ghost().clicked() {
                                app.confirm_upload_template_delete = Some(template.id.clone());
                            }
                        }
                    });
                    widgets::hint(ui, "套用模板时会在标题/简介/标签渲染：{{filename}}（首个已选文件全名）、{{stem}}（去扩展名）、{{now}}（YYYY.MM.DD）以及 {{yyyy}}/{{MM}}/{{dd}}/{{HH}}/{{mm}}/{{ss}}；未选文件时 filename/stem 保留原样，{{user}}/{{roomId}}/{{title}} 等直播变量也保留原样（手动上传无直播上下文）。");
                    if upload_templates.is_empty() {
                        widgets::hint(ui, "还没有投稿模板。填写名称并点击“保存模板”即可创建；之后可在下拉框选中并套用。");
                    }
                });
                ui.field("标题（必填，最多 80 字）").children(|ui| {
                    info_changed |= ui.text_input(&mut app.publish.upload_title).w_fill().max_length(80).placeholder("给成片起一个标题").changed();
                });
                ui.field("简介").children(|ui| {
                    info_changed |= ui.textarea(&mut app.publish.upload_desc).multiline(4).max_rows(8).w_fill().placeholder("简介会原样提交").changed();
                });
                ui.field("标签（逗号分隔）").children(|ui| {
                    info_changed |= ui.text_input(&mut app.publish.upload_tags).w_fill().placeholder("录播,切片").changed();
                });
                ui.grid(230.0).w_fill().gap(12).children(|ui| {
                    ui.field("投稿分区 tid").children(|ui| {
                        info_changed |= ui.number_input(&mut app.publish.upload_tid, 1_u32..=99999).w_fill().changed();
                    });
                    ui.field("投稿类型").children(|ui| {
                        info_changed |= ui.select(&mut app.publish.upload_copyright, &[(1_u8, "自制"), (2_u8, "转载")]).w_fill().changed();
                    });
                    ui.field("提交接口").children(|ui| {
                        let mut labels = ["app · 客户端", "web · 网页端"];
                        let before = app.publish.upload_submit_pref;
                        if ui.select(&mut app.publish.upload_submit_pref, &[(0_usize, labels[0]), (1_usize, labels[1])]).w_fill().changed() {
                            app.publish.upload_submit = if app.publish.upload_submit_pref == 1 { "web" } else { "app" }.into();
                            info_changed = true;
                        }
                        let _ = (&mut labels, before);
                    });
                    ui.field("封面图片（可选）").children(|ui| {
                        let cover_before = app.publish.upload_cover.clone();
                        widgets::path_picker(
                            ui,
                            &mut app.publish.upload_cover,
                            "可选；留空则不设置封面",
                            "publish.upload.cover",
                            FileDialog::open_file().filter("图片", &["png", "jpg", "jpeg", "webp"]),
                            "选择封面",
                        );
                        if app.publish.upload_cover != cover_before {
                            info_changed = true;
                        }
                    });
                });
                if app.publish.upload_copyright == 2 {
                    ui.field("转载来源（必填）").children(|ui| {
                        info_changed |= ui.text_input(&mut app.publish.upload_source).w_fill().placeholder("原始链接或作者授权说明").changed();
                    });
                }
                ui.field("空间动态（可选，发布时同步发送）").children(|ui| {
                    info_changed |= ui.textarea(&mut app.publish.upload_dynamic).multiline(2).max_rows(6).max_length(2000).w_fill().placeholder("发布时一并发送到空间动态，可留空").changed();
                    ui.text(format!("{} / 2000 字", app.publish.upload_dynamic.chars().count())).text_sm().muted();
                });
                ui.field("定时发布（可选，本地时间 YYYY-MM-DD HH:MM）").children(|ui| {
                    info_changed |= ui.text_input(&mut app.publish.upload_dtime).w_fill().placeholder("留空立即发布；例如 2026-12-27 20:00，须至少提前 4 小时").changed();
                    match app.publish.upload_schedule_preview() {
                        Ok(0) => {}
                        Ok(ts) => { widgets::hint(ui, format!("将于本地时间 {} 定时发布；若不足 4 小时会在预检前拦截。", bililiveloom_core::biliup::format_upload_dtime(ts))); }
                        Err(err) => { widgets::inline_error(ui, &err); }
                    }
                });
                ui.grid(230.0).w_fill().gap(12).children(|ui| {
                    ui.field("上传线路（可选）").children(|ui| {
                        let mut line_options: Vec<(String, &str)> = vec![(String::new(), "自动（不传 --line）")];
                        for line in bililiveloom_core::models::UPLOAD_LINES {
                            line_options.push(((*line).to_string(), *line));
                        }
                        info_changed |= ui.select(&mut app.publish.upload_line, &line_options).w_fill().changed();
                    });
                    ui.field("单文件并发上传数（1–16，默认 3）").children(|ui| {
                        info_changed |= ui.number_input(&mut app.publish.upload_limit, 1_u32..=16).w_fill().changed();
                    });
                });
                widgets::hint(ui, "上传线路与并发数会传给 biliup 的 upload / video append（--line / --limit）；并发保持默认 3 时不额外传参，模板会保存这两项。");
                ui.column().gap(6).children(|ui| {
                    if app.publish.upload_copyright == 1 {
                        let mut no_reprint = app.publish.upload_no_reprint;
                        if ui.switch(&mut no_reprint, "自制稿件禁止转载").changed() {
                            app.publish.upload_no_reprint = no_reprint;
                            info_changed = true;
                        }
                    } else {
                        if app.publish.upload_no_reprint {
                            app.publish.upload_no_reprint = false;
                            info_changed = true;
                        }
                        widgets::hint(ui, "当前投稿类型为转载，不适用“禁止转载”选项。");
                    }
                    let mut only_self = app.publish.upload_only_self;
                    if ui.switch(&mut only_self, "仅自己可见（不公开投稿）").changed() {
                        app.publish.upload_only_self = only_self;
                        info_changed = true;
                    }
                });
                ui.field("biliup 账号名（可选）").children(|ui| {
                    if ui.text_input(&mut app.publish.upload_account).w_fill().placeholder("留空使用默认账号").changed() {
                        app.publish.auth = None;
                        info_changed = true;
                    }
                });
                } else {
                    ui.field("目标稿件 BV / av 号（必填）").children(|ui| {
                        info_changed |= ui.text_input(&mut app.publish.upload_append_to).w_fill().placeholder("例如 BV1GJ411x7h7 或 av170001；仅可追加到当前登录账号自己的稿件").changed();
                    });
                    ui.field("提交接口").children(|ui| {
                        let mut labels = ["app · 客户端", "web · 网页端"];
                        if ui.select(&mut app.publish.upload_submit_pref, &[(0_usize, labels[0]), (1_usize, labels[1])]).w_fill().changed() {
                            app.publish.upload_submit = if app.publish.upload_submit_pref == 1 { "web" } else { "app" }.into();
                            info_changed = true;
                        }
                        let _ = &mut labels;
                    });
                    ui.field("biliup 账号名（可选）").children(|ui| {
                        if ui.text_input(&mut app.publish.upload_account).w_fill().placeholder("留空使用默认账号").changed() {
                            app.publish.auth = None;
                            info_changed = true;
                        }
                    });
                    ui.grid(230.0).w_fill().gap(12).children(|ui| {
                        ui.field("上传线路（可选）").children(|ui| {
                            let mut line_options: Vec<(String, &str)> = vec![(String::new(), "自动（不传 --line）")];
                            for line in bililiveloom_core::models::UPLOAD_LINES {
                                line_options.push(((*line).to_string(), *line));
                            }
                            info_changed |= ui.select(&mut app.publish.upload_line, &line_options).w_fill().changed();
                        });
                        ui.field("单文件并发上传数（1–16，默认 3）").children(|ui| {
                            info_changed |= ui.number_input(&mut app.publish.upload_limit, 1_u32..=16).w_fill().changed();
                        });
                    });
                    widgets::hint(ui, "追加分 P 同样会使用这里的上传线路与并发数（biliup video append 的 --line / --limit）；切换投稿/追加模式不会隐藏或重置已选值。");
                    widgets::hint(ui, "追加会为已有稿件新增分 P，不替换原有分 P，也不更改标题/简介/标签/封面/动态/定时设置；请确认目标稿件属于当前登录账号。提交成功后会直接修改线上稿件，本应用不能撤回或删除新增分 P，如需移除请到 B 站稿件管理。");
                }
            });
        });

        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "投稿前检查", "预检不会上传文件或创建稿件");
                let title_len = app.publish.upload_title.trim().chars().count();
                let total_bytes: u64 = app.publish.upload_files.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
                let spec = app.publish.upload_spec();
                let validation = validate_spec(&TaskSpec::Upload(spec.clone()));
                let issues = crate::forms::upload_source_issues(&spec);
                let append_mode = app.publish.upload_append_mode;
                if !append_mode {
                    widgets::summary_row(ui, "标题长度", format!("{title_len} / 80"));
                    widgets::summary_row(ui, "文件数量", app.publish.upload_files.len());
                    widgets::summary_row(ui, "本地体积", if issues.is_empty() { human_size(total_bytes) } else { "—（有文件不可读取）".into() });
                    widgets::summary_row(ui, "登录态", app.publish.auth.as_ref().map(|a| a.display()).unwrap_or_else(|| "尚未检查".into()));
                    widgets::summary_row(ui, "发布时间", if spec.dtime > 0 { bililiveloom_core::biliup::format_upload_dtime(spec.dtime) } else if spec.dtime < 0 { "定时格式有误".into() } else { "立即发布".into() });
                } else {
                    let target_label = if spec.append_to.trim().is_empty() { "待填写目标稿件".to_string() } else { format!("追加分 P → {}", spec.append_to) };
                    widgets::summary_row(ui, "投稿方式", target_label);
                    widgets::summary_row(ui, "文件数量", app.publish.upload_files.len());
                    widgets::summary_row(ui, "本地体积", if issues.is_empty() { human_size(total_bytes) } else { "—（有文件不可读取）".into() });
                    widgets::summary_row(ui, "登录态", app.publish.auth.as_ref().map(|a| a.display()).unwrap_or_else(|| "尚未检查".into()));
                }
                if !issues.is_empty() {
                    ui.alert(issues.iter().take(3).cloned().collect::<Vec<_>>().join("\n")).title("投稿文件不可用").danger();
                } else if let Err(err) = &validation {
                    ui.alert(err.clone()).title(if append_mode { "追加信息不完整" } else { "投稿信息不完整" }).warning();
                }
                if let Some(result) = &app.publish.preflight {
                    ui.alert(result).title("预检通过").success();
                }
                if app.publish.preflight.is_none() && issues.is_empty() && app.publish.auth.as_ref().is_some_and(|a| !a.logged_in) {
                    ui.alert(if append_mode { "当前 biliup 未登录，不能开始追加分 P。先打开登录终端完成扫码，再刷新登录态。" } else { "当前 biliup 未登录，不能开始上传。先打开登录终端完成扫码，再刷新登录态。" }).title("需要登录").warning();
                }
                let spec_ok = validation.is_ok() && issues.is_empty();
                let logged_in = app.publish.auth.as_ref().is_some_and(|a| a.logged_in);
                ui.row().w_fill().gap(8).children(|ui| {
                    if ui.button(if preflight_pending { "预检中…" } else { "只读预检" }).icon(IconName::ShieldCheck).outline().w_fill().disabled(preflight_pending || !spec_ok).clicked() {
                        *do_preflight = true;
                    }
                    if ui.button(if append_mode { "追加分 P" } else { "开始上传" }).icon(IconName::Upload).primary().w_fill().disabled(!spec_ok || preflight_pending || !logged_in).clicked() {
                        if append_mode {
                            // Appending modifies an existing online submission; get explicit confirmation with target/files/submit first.
                            app.confirm_append_upload = Some(spec.append_to.clone());
                        } else {
                            *do_upload = true;
                        }
                    }
                });
                widgets::hint(ui, if append_mode { "预检只读检查登录态、目标与文件；真正追加以后台任务运行，进度和日志在任务队列。" } else { "预检只读核对登录态、文件与投稿信息，不上传、不创建稿件。真正上传以后台任务运行，进度和日志在任务队列。" });
            });
        });
    });
    if info_changed {
        app.publish.preflight = None;
    }
}

fn download_tab(app: &mut DesktopApp, ui: &mut Ui<'_>, do_download: &mut bool) {
    let biliup_ready = app.snapshot.tools.available("biliup");
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "B 站视频 / 直播回放下载", "调用 biliup 的解析与下载引擎，输出目录按标题生成文件");
                ui.field("视频链接").children(|ui| {
                    ui.text_input(&mut app.publish.download_url).w_fill().placeholder("https://www.bilibili.com/video/BV… 或直播回放链接").icon(IconName::Link);
                });
                ui.field("保存目录").children(|ui| {
                    widgets::path_picker(
                        ui,
                        &mut app.publish.download_dir,
                        "选择下载保存目录",
                        "publish.download.dir",
                        FileDialog::open_folder().title("选择下载目录"),
                        "选择下载目录",
                    );
                });
                ui.grid(260.0).w_fill().gap(12).children(|ui| {
                    ui.field("下载内容").children(|ui| {
                        ui.select(&mut app.publish.download_mode, &[(0usize, "视频"), (1, "仅音频"), (2, "仅封面"), (3, "仅字幕")]).w_fill();
                    });
                    if app.publish.download_mode == 0 {
                        ui.field("清晰度").children(|ui| {
                            let options: Vec<(usize, &str)> = DOWNLOAD_QUALITY_LABELS.iter().enumerate().take(5).map(|(i, label)| (i, *label)).collect();
                            ui.select(&mut app.publish.download_quality, &options).w_fill();
                        });
                    } else if app.publish.download_mode == 3 {
                        ui.field("字幕语言（留空自动）").children(|ui| {
                            ui.text_input(&mut app.publish.download_subtitle_lang).w_fill().placeholder("如 zh-CN、ai-zh、en");
                        });
                    }
                });
                if matches!(app.publish.download_mode, 0 | 3) {
                    ui.field("分 P 范围（可选）").children(|ui| {
                        ui.text_input(&mut app.publish.download_pages).w_fill().placeholder("留空默认第一 P；1-3 表示第 1 到 3 P；1-3,5");
                    });
                    if app.publish.download_mode == 3 {
                        widgets::hint(ui, "仅字幕模式也可以指定分 P 范围；留空时由 biliup 按默认选集处理。");
                    } else if app.publish.download_pages.trim().is_empty() {
                        ui.switch(&mut app.publish.download_all_pages, "下载多 P 视频的全部选集");
                    } else {
                        widgets::hint(ui, "已填写分 P 范围，将按范围下载；清空范围后可改用“全部选集”。");
                    }
                }
                let quality = DOWNLOAD_QUALITIES.get(app.publish.download_quality).copied().unwrap_or("best");
                widgets::hint(ui, if app.publish.download_mode == 0 {
                    format!("当前请求清晰度：{quality}。高清晰度与部分回放可能需要登录 biliup 账号或有对应权限；若平台只返回较低画质，biliup 会在日志中说明。")
                } else {
                    "音频、封面与字幕是独立的只下载模式，不会同时下载视频。字幕仅包含稿件提供或自动生成的字幕轨；没有字幕时会失败或没有输出。".into()
                });
            });
        });
        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "下载任务", "完成后必须核对到真实的新文件");
                widgets::summary_row(ui, "引擎", if biliup_ready { "biliup 可用" } else { "biliup 缺失" });
                widgets::summary_row(ui, "保存到", app.publish.download_dir.clone());
                let spec = app.publish.download_spec();
                let validation = validate_spec(&TaskSpec::Download(spec));
                widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                if ui.button("解析并下载").icon(IconName::Download).primary().w_fill().disabled(validation.is_err()).clicked() {
                    *do_download = true;
                }
                widgets::hint(ui, "下载在后台任务中进行，日志会实时写入任务详情。完成后会核对输出目录里新生成且非空的文件；缺失或为空时会报错。");
            });
        });
    });
}

fn sync_tab(app: &mut DesktopApp, ui: &mut Ui<'_>, do_preview: &mut bool, do_sync: &mut bool) {
    let mut changed = false;
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "本地文件夹同步", "不删除目标中的额外文件；每个文件先写临时副本，成功后再原子发布");
                ui.field("同步源（目录或单个文件）").children(|ui| {
                    widgets::path_picker(
                        ui,
                        &mut app.publish.sync_source,
                        "选择源目录或输入路径",
                        "publish.sync.source",
                        FileDialog::open_folder().title("选择同步源目录"),
                        "选择源目录",
                    );
                });
                ui.field("目标目录").children(|ui| {
                    widgets::path_picker(
                        ui,
                        &mut app.publish.sync_destination,
                        "选择接收文件的目标目录",
                        "publish.sync.destination",
                        FileDialog::open_folder().title("选择同步目标目录"),
                        "选择目标目录",
                    );
                });
                let old_recursive = app.publish.sync_recursive;
                let old_conflict = app.publish.sync_conflict;
                ui.grid(240.0).w_fill().gap(12).children(|ui| {
                    ui.field("范围").children(|ui| {
                        ui.switch(&mut app.publish.sync_recursive, "包含子目录（镜像目录结构）");
                    });
                    ui.field("冲突策略").children(|ui| {
                        ui.select(&mut app.publish.sync_conflict, &SyncConflict::ALL).w_fill();
                    });
                });
                changed = changed || old_recursive != app.publish.sync_recursive || old_conflict != app.publish.sync_conflict;
                widgets::hint(ui, "安全限制：目标不能等于源；当源是目录时，目标不能位于源目录内部。同步不会删除源文件。");
            });
            if let Some(plan) = &app.publish.sync_preview {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "执行计划预览", "下面只是计划，尚未复制任何文件");
                    ui.row().w_fill().gap(24).children(|ui| {
                        widgets::stat_cell(ui, "待复制", plan.copy_count, &human_size(plan.bytes_to_copy()), None);
                        widgets::stat_cell(ui, "将跳过", plan.skip_count, "目标已存在且策略为跳过", None);
                        widgets::stat_cell(ui, "计划总量", plan.items.len(), "文件条目", None);
                    });
                    for item in plan.items.iter().take(10) {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            let (label, tone) = match item.action { bililiveloom_core::sync::SyncAction::Copy => ("复制", widgets::Tone::Accent), bililiveloom_core::sync::SyncAction::Skip => ("跳过", widgets::Tone::Neutral) };
                            widgets::badge(ui, label, tone);
                            ui.text(item.source.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()).w_fill().truncate();
                            ui.text(human_size(item.bytes)).text_sm().muted();
                        });
                    }
                    if plan.items.len() > 10 {
                        widgets::hint(ui, format!("另有 {} 个文件未在预览中展开。", plan.items.len() - 10));
                    }
                });
            }
        });
        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "同步控制", "先看计划，再决定是否复制");
                widgets::summary_row(ui, "源", if app.publish.sync_source.trim().is_empty() { "未选择".into() } else { app.publish.sync_source.clone() });
                widgets::summary_row(ui, "目标", if app.publish.sync_destination.trim().is_empty() { "未选择".into() } else { app.publish.sync_destination.clone() });
                widgets::summary_row(ui, "策略", app.publish.sync_conflict.label());
                let spec = app.publish.sync_spec();
                let validation = validate_spec(&TaskSpec::Sync(spec));
                widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                ui.row().w_fill().gap(8).children(|ui| {
                    let previewing = app.async_rt.is_pending("publish.sync_preview");
                    if ui.button(if previewing { "计算中…" } else { "预览计划" }).icon(IconName::Eye).outline().w_fill().disabled(previewing || validation.is_err()).clicked() {
                        *do_preview = true;
                    }
                    if ui.button("开始同步").icon(IconName::Sync).primary().w_fill().disabled(validation.is_err()).clicked() {
                        *do_sync = true;
                    }
                });
                widgets::hint(ui, "同步在后台任务中执行：1 MiB 分块复制，支持取消；取消会删除当前不完整的临时文件，已完整发布的文件保留。");
            });
        });
    });
    if changed {
        app.publish.sync_preview = None;
        app.publish.sync_preview_note.clear();
    }
}

fn subscribe_tab(
    app: &mut DesktopApp,
    ui: &mut Ui<'_>,
    do_add: &mut bool,
    do_check_all: &mut bool,
    do_check_one: &mut Option<String>,
    do_toggle: &mut Option<(String, bool)>,
    do_remove: &mut Option<String>,
) {
    let add_pending = app.async_rt.is_pending("publish.sub.add");
    let all_pending = app.async_rt.is_pending("publish.sub.check_all");
    let any_checking = all_pending
        || app.async_rt.is_pending("publish.sub.auto")
        || app.async_rt.is_pending_prefix("publish.sub.check.");
    let minutes = app.snapshot.settings.subscription_check_minutes.max(1);
    let subs = app.snapshot.subscriptions.clone();
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "B 站合集与系列订阅", "自动发现合集/系列的新投稿，并逐条送入下载队列");
        ui.field("合集或系列链接").children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut app.publish.sub_url).w_fill().placeholder("https://space.bilibili.com/<UID>/lists/<ID>?type=season 或 series").icon(IconName::Link);
                if ui.button(if add_pending { "读取中…" } else { "添加订阅" }).icon(IconName::Plus).primary().disabled(add_pending || app.publish.sub_url.trim().is_empty()).clicked() {
                    *do_add = true;
                }
            });
        });
        ui.grid(260.0).w_fill().gap(12).children(|ui| {
            ui.field("保存目录（每个订阅在其中建同名子目录）").children(|ui| {
                widgets::path_picker(
                    ui,
                    &mut app.publish.sub_dir,
                    "选择订阅下载目录",
                    "publish.sub.dir",
                    FileDialog::open_folder().title("选择订阅下载目录"),
                    "选择目录",
                );
            });
            ui.field("新投稿清晰度").children(|ui| {
                let options: Vec<(usize, &str)> = SUB_QUALITIES.iter().enumerate().map(|(i, (_, label))| (i, *label)).collect();
                ui.select(&mut app.publish.sub_quality, &options).w_fill();
            });
        });
        widgets::hint(ui, format!("添加后会自动进行第一次基线检查：只记录已有视频，不下载旧投稿。之后每 {minutes} 分钟自动检查一次（也可在设置的“录制、自动化与投稿”里调整），只把新出现的 BV 号交给 biliup 下载。"));
        ui.text("示例：https://space.bilibili.com/2132180406/lists/576913?type=season（合集） · https://space.bilibili.com/1891335475/lists/5157111?type=series（系列）").text_sm().muted().w_fill();
    });

    if subs.is_empty() {
        widgets::card(ui, |ui| {
            widgets::empty_block(ui, IconName::Inbox, "还没有订阅", "粘贴一个 B 站合集或系列链接。添加后会自动建立基线；之后有新投稿时，下载任务会出现在任务队列。", None);
        });
        return;
    }

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        let enabled = subs.iter().filter(|s| s.enabled).count();
        ui.text(format!("{} 个订阅 · {enabled} 个启用 · 暂停的订阅只可手工检查", subs.len())).text_sm().muted();
        ui.spacer();
        if ui.button(if any_checking { "检查中…" } else { "立即检查全部启用订阅" }).icon(IconName::Refresh).outline().small().disabled(any_checking).clicked() {
            *do_check_all = true;
        }
    });

    for sub in subs {
        let checking = any_checking;
        let editing = app.publish.sub_edit_id.as_deref() == Some(sub.id.as_str());
        let dirty = editing && app.publish.sub_edit_dirty_for(&sub);
        let sub_id_for_edit = sub.id.clone();
        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(&sub.name).font_medium().w_fill().truncate();
                if dirty {
                    widgets::badge(ui, "未保存", widgets::Tone::Warning);
                }
                if sub.last_error.is_some() {
                    widgets::badge(ui, "上次检查失败", widgets::Tone::Danger);
                }
                widgets::badge(ui, if sub.kind == "season" { "合集" } else { "系列" }, widgets::Tone::Accent);
                let mut enabled = sub.enabled;
                if ui.switch(&mut enabled, "自动检查").aria_label(format!("自动检查订阅：{}", sub.name)).changed() {
                    *do_toggle = Some((sub.id.clone(), enabled));
                }
            });
            ui.text(&sub.url).text_sm().mono().muted().w_fill().truncate();
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                let last = sub.last_checked.map(|t| widgets::ago(t)).unwrap_or_else(|| "尚未检查".into());
                let last_label = if sub.last_error.is_some() { "上次尝试" } else { "上次检查" };
                ui.text(format!("{last_label}：{last}")).text_sm().muted();
                ui.text(format!("已记录 {} 条 · 清晰度 {}", sub.seen.len(), sub_quality_label(&sub.quality))).text_sm().muted();
                if sub.last_found > 0 {
                    widgets::badge(ui, format!("上次新增 {}", sub.last_found), widgets::Tone::Accent);
                }
                if !sub.baseline_done {
                    widgets::badge(ui, "待建立基线", widgets::Tone::Warning);
                }
                if !sub.enabled {
                    widgets::badge(ui, "已暂停", widgets::Tone::Neutral);
                }
                ui.spacer();
                if ui.button(if editing { "取消编辑" } else { "编辑订阅" }).small().ghost().aria_label(format!("编辑订阅：{}", sub.name)).clicked() {
                    if editing {
                        if dirty {
                            app.confirm_sub_edit_cancel = true;
                        } else {
                            app.publish.cancel_subscription_edit();
                        }
                    } else {
                        let other_dirty = app.publish.sub_edit_id.as_ref()
                            .and_then(|id| app.snapshot.subscriptions.iter().find(|cur| &cur.id == id))
                            .is_some_and(|cur| app.publish.sub_edit_dirty_for(cur));
                        if other_dirty {
                            app.confirm_sub_edit_switch = Some(sub.id.clone());
                        } else {
                            app.publish.begin_subscription_edit(&sub);
                        }
                    }
                }
                if ui.button(if checking { "检查中…" } else { "立即检查" }).icon(IconName::Refresh).outline().small().disabled(checking).aria_label(format!("立即检查订阅：{}", sub.name)).clicked() {
                    *do_check_one = Some(sub.id.clone());
                }
                if ui.button("移除订阅").icon(IconName::Trash).ghost().small().aria_label(format!("移除订阅：{}", sub.name)).clicked() {
                    *do_remove = Some(sub.id.clone());
                }
            });
            ui.text(format!("下载到：{} / <BV号>（每个视频独立子目录）", std::path::Path::new(&sub.download_dir).join(bililiveloom_core::subscription::safe_folder_name(&sub.name)).display())).text_sm().mono().muted().w_fill().truncate();
            if editing {
                widgets::inset(ui, |ui| {
                    ui.grid(260.0).w_fill().gap(12).children(|ui| {
                        ui.field("新投稿清晰度").children(|ui| {
                            let mut options: Vec<(usize, &str)> = SUB_QUALITIES.iter().enumerate().map(|(i, (_, label))| (i, *label)).collect();
                            options.push((SUB_QUALITIES.len(), "仅音频（audio）"));
                            ui.select(&mut app.publish.sub_edit_quality, &options).w_fill();
                        });
                        ui.field("保存目录（每个视频仍建独立 BV 子目录）").children(|ui| {
                            widgets::path_picker(
                                ui,
                                &mut app.publish.sub_edit_dir,
                                "选择新的订阅下载目录",
                                "publish.sub.edit.dir",
                                FileDialog::open_folder().title("选择订阅下载目录"),
                                "选择目录",
                            );
                        });
                    });
                    if let Some(err) = app.publish.sub_edit_error.clone() {
                        widgets::inline_error(ui, &err);
                    }
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if ui.button("保存订阅设置").small().primary().clicked() {
                            let quality = app.publish.sub_edit_quality_value();
                            match app.backend.set_subscription_options(&sub_id_for_edit, quality, &app.publish.sub_edit_dir) {
                                Ok(()) => {
                                    app.publish.cancel_subscription_edit();
                                    app.async_rt.toast("订阅设置已更新", "只影响之后的新稿下载；已记录视频/已下载文件与基线保持不变", ToastTone::Success);
                                }
                                Err(err) => {
                                    app.publish.sub_edit_error = Some(err.clone());
                                    app.async_rt.toast("更新订阅设置失败", err, ToastTone::Warning);
                                }
                            }
                        }
                        if ui.button("取消").small().ghost().clicked() {
                            if dirty {
                                app.confirm_sub_edit_cancel = true;
                            } else {
                                app.publish.cancel_subscription_edit();
                            }
                        }
                        ui.text("只影响之后的新稿：已记录的视频、已下载文件不会移动或重下；基线保持不变。").text_sm().muted().w_fill().truncate();
                    });
                });
            }
            if let Some(err) = &sub.last_error {
                let short: String = err.chars().take(260).collect();
                widgets::inline_error(ui, &format!("上次检查失败：{short}"));
            }
        });
    }
}

fn webdav_tab(app: &mut DesktopApp, ui: &mut Ui<'_>, do_webdav: &mut bool) {
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "WebDAV 远端同步", "把录播工作目录增量上传到 WebDAV 集合；只新增或按选择覆盖，绝不删除远端文件");
                ui.field("本地源（目录或单个文件）").children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text_input(&mut app.publish.webdav_source).w_fill().placeholder("目录或单个文件路径").icon(IconName::Folder);
                        if ui.button("选择文件").outline().small().clicked() {
                            ui.show_file_dialog("publish.webdav.source_file", FileDialog::open_file().title("选择要上传的文件"));
                        }
                        if ui.button("选择目录").outline().small().clicked() {
                            ui.show_file_dialog("publish.webdav.source_dir", FileDialog::open_folder().title("选择要上传的目录"));
                        }
                    });
                });
                ui.field("WebDAV 集合地址").children(|ui| {
                    ui.text_input(&mut app.publish.webdav_url).w_fill().placeholder("https://dav.example.com/dav/backup（已存在的集合）").icon(IconName::Link);
                });
                ui.field("远端子目录（可选）").children(|ui| {
                    ui.text_input(&mut app.publish.webdav_remote_dir).w_fill().placeholder("BiliLiveLoom/录播；会按需创建");
                });
                ui.grid(240.0).w_fill().gap(12).children(|ui| {
                    ui.field("用户名").children(|ui| {
                        ui.text_input(&mut app.publish.webdav_username).w_fill().placeholder("Basic 认证用户名，可留空");
                    });
                    ui.field("密码（可留空）").children(|ui| {
                        ui.text_input(&mut app.publish.webdav_password).password().w_fill().placeholder("留空则读取 BLT_WEBDAV_PASSWORD");
                    });
                });
                ui.column().gap(6).children(|ui| {
                    ui.switch(&mut app.publish.webdav_recursive, "包含子目录（保留相对目录结构）");
                    ui.switch(&mut app.publish.webdav_skip_existing, "跳过远端已存在的文件（关闭则覆盖）");
                });
                widgets::hint(ui, "连接标准 WebDAV 服务（例如 Nextcloud，或 Alist 提供的 WebDAV 地址）；不跟随重定向，避免把账号信息发送到其它站点；不包含百度/夸克/123 等平台专有接口。");
                widgets::hint(ui, "凭据提示：这里填写的密码会随任务保存在本机数据目录的 tasks.json。如果不希望落盘，请把密码留空，并设置环境变量 BLT_WEBDAV_PASSWORD 后重启应用。");
            });
        });
        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "远端同步任务", "先校验，再由后台任务逐文件上传");
                let spec = app.publish.webdav_spec();
                let source_ok = !spec.source.is_empty()
                    && std::fs::metadata(&spec.source).map(|m| m.is_file() || m.is_dir()).unwrap_or(false);
                let validation = validate_spec(&TaskSpec::Webdav(spec.clone())).and_then(|_| {
                    if source_ok { Ok(()) } else { Err(format!("本地源不存在或不可读取：{}", spec.source)) }
                });
                widgets::summary_row(ui, "引擎", "内置 WebDAV 上传");
                widgets::summary_row(ui, "来源", if spec.source.is_empty() { "未选择".into() } else {
                    let kind = std::fs::metadata(&spec.source).map(|m| if m.is_dir() { "目录" } else { "文件" }).unwrap_or("不可读取");
                    format!("{kind} · {}", crate::forms::path_file_name(&spec.source))
                });
                widgets::summary_row(ui, "目标", if spec.base_url.is_empty() { "未填写".into() } else {
                    match spec.remote_dir.as_str() {
                        "" => spec.base_url.clone(),
                        dir => format!("{}/{dir}", spec.base_url),
                    }
                });
                widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                if ui.button("开始 WebDAV 上传").icon(IconName::Cloud).primary().w_fill().disabled(validation.is_err()).clicked() {
                    *do_webdav = true;
                }
                widgets::hint(ui, "上传在后台任务中运行，单个文件较大时按流发送。取消会在当前读取块结束后中止上传；已经上传成功的文件会保留在任务输出里，重试时默认跳过它们。");
            });
        });
    });
}

fn auth_status_label(status: &str) -> &str {
    match status.trim().to_ascii_lowercase().as_str() {
        "" | "missing" => "尚无凭据",
        "expired" => "凭据已过期",
        "valid" | "active" | "ok" => "凭据有效",
        _ => "状态未知",
    }
}

fn sub_quality_label(quality: &str) -> &str {
    match quality {
        "best" | "highest" => "最佳可用",
        "4k" => "4K",
        "1080p" => "1080P",
        "720p" => "720P",
        "480p" => "480P",
        "360p" => "360P",
        "audio" => "仅音频",
        other => other,
    }
}
