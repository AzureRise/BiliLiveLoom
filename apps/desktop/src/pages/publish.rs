use crate::app::{DesktopApp, Page};
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{PublishTab, DOWNLOAD_QUALITY_LABELS, SUB_QUALITIES};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Style, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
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
        pages::page_header(ui, app.publish.tab.label(), app.page.subtitle(), |ui| {
            if ui.button("任务队列").icon(IconName::Layers).outline().clicked() {
                app.tasks.selected_id = None;
                go_tasks = true;
            }
        });
        if !biliup_ready && !matches!(app.publish.tab, PublishTab::Sync | PublishTab::Webdav) {
            ui.alert("biliup CLI 不可用。上传与视频下载会明确失败，直到在设置中配置 biliup.exe 或把它放到程序旁的 tools 目录。B 站登录与账户管理在左侧“账户”页。").title("缺少 biliup 引擎").warning();
        }

        match app.publish.tab {
            PublishTab::Upload => upload_tab(
                app, ui, &mut do_preflight, &mut do_upload,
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
    do_preflight: &mut bool,
    do_upload: &mut bool,
) {
    let preflight_pending = app.async_rt.is_pending("publish.preflight");
    let upload_paused = app.snapshot.settings.execution.upload_paused;
    let mut info_changed = false;
    let accounts = app.snapshot.accounts.accounts.clone();
    app.publish.upload_account =
        widgets::account_choice_id(&accounts, &app.publish.upload_account);
    if app.publish.upload_account.trim().is_empty() {
        app.publish.upload_account = accounts
            .iter()
            .find(|account| account.is_usable())
            .or_else(|| accounts.first())
            .map(|account| account.id.clone())
            .unwrap_or_default();
    }
    let selected_account = accounts
        .iter()
        .find(|account| account.id == app.publish.upload_account)
        .cloned();
    let account_ok = selected_account.as_ref().is_some_and(|account| account.is_usable());

    if upload_paused {
        ui.alert("B 站投稿上传在当前重构阶段暂停执行。已保存的模板、设置与队列保留，恢复功能后可继续使用。")
            .title("上传暂不可用")
            .warning();
    }

    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "投稿视频", "");
                let chips: Vec<String> = app.publish.upload_files.iter().map(|f| crate::forms::path_file_name(f)).collect();
                widgets::file_drop_zone(
                    ui,
                    "点击或拖拽视频到该区域",
                    "选择本地视频文件，或把视频拖进窗口；也可以从任务完成后点击“送去上传”",
                    &chips,
                    "publish.upload.add",
                    FileDialog::open_files().filter("视频文件", &["mp4", "flv", "mkv", "ts", "mov", "m4v", "webm"]),
                );
                if !app.publish.upload_files.is_empty() {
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
            });

            widgets::card(ui, |ui| {
                let append_mode = app.publish.upload_append_mode;
                if append_mode {
                    widgets::section_header(ui, "追加设置", "");
                } else {
                    widgets::section_header(ui, "投稿信息", "");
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
                    if upload_templates.is_empty() {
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
                    }
                    let mut only_self = app.publish.upload_only_self;
                    if ui.switch(&mut only_self, "仅自己可见（不公开投稿）").changed() {
                        app.publish.upload_only_self = only_self;
                        info_changed = true;
                    }
                });
                ui.field("上传账户").children(|ui| {
                    info_changed |= widgets::account_select(
                        ui,
                        &mut app.publish.upload_account,
                        &accounts,
                        None,
                    );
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
                    ui.field("上传账户").children(|ui| {
                        info_changed |= widgets::account_select(
                            ui,
                            &mut app.publish.upload_account,
                            &accounts,
                            None,
                        );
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
                }
            });
        });

        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "投稿前检查", "");
                let title_len = app.publish.upload_title.trim().chars().count();
                let total_bytes: u64 = app.publish.upload_files.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
                let spec = app.publish.upload_spec();
                let validation = validate_spec(&TaskSpec::Upload(spec.clone()));
                let issues = crate::forms::upload_source_issues(&spec);
                let append_mode = app.publish.upload_append_mode;
                let account_label = selected_account
                    .as_ref()
                    .map(|account| {
                        format!(
                            "{}（{}）",
                            account.display_name(),
                            if account.is_usable() { "可用" } else { "不可用" }
                        )
                    })
                    .unwrap_or_else(|| "未选择".into());
                if !append_mode {
                    widgets::summary_row(ui, "标题长度", format!("{title_len} / 80"));
                    widgets::summary_row(ui, "文件数量", app.publish.upload_files.len());
                    widgets::summary_row(ui, "本地体积", if issues.is_empty() { human_size(total_bytes) } else { "—（有文件不可读取）".into() });
                    widgets::summary_row(ui, "上传账户", account_label);
                    widgets::summary_row(ui, "发布时间", if spec.dtime > 0 { bililiveloom_core::biliup::format_upload_dtime(spec.dtime) } else if spec.dtime < 0 { "定时格式有误".into() } else { "立即发布".into() });
                } else {
                    let target_label = if spec.append_to.trim().is_empty() { "待填写目标稿件".to_string() } else { format!("追加分 P → {}", spec.append_to) };
                    widgets::summary_row(ui, "投稿方式", target_label);
                    widgets::summary_row(ui, "文件数量", app.publish.upload_files.len());
                    widgets::summary_row(ui, "本地体积", if issues.is_empty() { human_size(total_bytes) } else { "—（有文件不可读取）".into() });
                    widgets::summary_row(ui, "上传账户", account_label);
                }
                if !issues.is_empty() {
                    ui.alert(issues.iter().take(3).cloned().collect::<Vec<_>>().join("\n")).title("投稿文件不可用").danger();
                } else if let Err(err) = &validation {
                    ui.alert(err.clone()).title(if append_mode { "追加信息不完整" } else { "投稿信息不完整" }).warning();
                }
                if let Some(result) = &app.publish.preflight {
                    ui.alert(result).title("预检通过").success();
                }
                if !account_ok {
                    ui.alert(if app.publish.upload_account.trim().is_empty() {
                        "请先在左侧“账户”页登录可用的 B 站账号，并在此选择上传账户。"
                    } else {
                        "当前保存的上传账户无法解析或不可用；请重新选择，系统不会自动改用其他账号。"
                    }).title("需要可用账户").warning();
                }
                let spec_ok = validation.is_ok() && issues.is_empty();
                ui.row().w_fill().gap(8).children(|ui| {
                    if ui.button(if preflight_pending { "预检中…" } else { "只读预检" }).icon(IconName::ShieldCheck).outline().w_fill().disabled(preflight_pending || !spec_ok || !account_ok || upload_paused).clicked() {
                        *do_preflight = true;
                    }
                    if ui.button(if append_mode { "追加分 P" } else { "开始上传" }).icon(IconName::Upload).primary().w_fill().disabled(!spec_ok || preflight_pending || !account_ok || upload_paused).clicked() {
                        if append_mode {
                            // Appending modifies an existing online submission; get explicit confirmation with target/files/submit first.
                            app.confirm_append_upload = Some(spec.append_to.clone());
                        } else {
                            *do_upload = true;
                        }
                    }
                });
            });
        });
    });
    if info_changed {
        app.publish.preflight = None;
    }
}

fn download_tab(app: &mut DesktopApp, ui: &mut Ui<'_>, do_download: &mut bool) {
    let accounts = app.snapshot.accounts.accounts.clone();
    if !app.publish.download_account.trim().is_empty() {
        // Empty is an explicit anonymous choice; only a non-empty legacy value
        // is upgraded to an account id.
        app.publish.download_account =
            widgets::account_choice_id(&accounts, &app.publish.download_account);
    }
    let selected_account = accounts
        .iter()
        .find(|account| account.id == app.publish.download_account)
        .cloned();
    let account_ok = app.publish.download_account.trim().is_empty()
        || selected_account
            .as_ref()
            .is_some_and(|account| account.is_usable());
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "B 站视频 / 直播回放下载", "");
                ui.field("视频链接").children(|ui| {
                    ui.text_input(&mut app.publish.download_url).w_fill().placeholder("https://www.bilibili.com/video/BV… 或直播回放链接").icon(IconName::Link);
                });
                ui.field("下载账户").children(|ui| {
                    widgets::account_select(
                        ui,
                        &mut app.publish.download_account,
                        &accounts,
                        Some("不使用账户（匿名下载）"),
                    );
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
                    } else if app.publish.download_pages.trim().is_empty() {
                        ui.switch(&mut app.publish.download_all_pages, "下载多 P 视频的全部选集");
                    } else {
                    }
                }
            });
        });
        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "下载任务", "");
                widgets::summary_row(ui, "保存到", app.publish.download_dir.clone());
                widgets::summary_row(
                    ui,
                    "下载账户",
                    selected_account
                        .as_ref()
                        .map(|account| account.display_name().to_string())
                        .unwrap_or_else(|| if app.publish.download_account.trim().is_empty() {
                            "不使用账户（匿名）".into()
                        } else {
                            "未解析的账户（需重新选择）".into()
                        }),
                );
                let spec = app.publish.download_spec();
                let validation = validate_spec(&TaskSpec::Download(spec));
                widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                if !account_ok {
                    ui.alert("当前保存的下载账户无法解析或不可用；请重新选择，系统不会自动改用其他账号或匿名下载。").title("需要可用账户").warning();
                }
                if ui.button("解析并下载").icon(IconName::Download).primary().w_fill().disabled(validation.is_err() || !account_ok).clicked() {
                    *do_download = true;
                }
            });
        });
    });
}

fn sync_tab(app: &mut DesktopApp, ui: &mut Ui<'_>, do_preview: &mut bool, do_sync: &mut bool) {
    let mut changed = false;
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "本地文件夹同步", "");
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
            });
            if let Some(plan) = &app.publish.sync_preview {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "执行计划预览", "");
                    ui.row().w_fill().gap(20).children(|ui| {
                        widgets::stat_cell(ui, "待复制", plan.copy_count, &human_size(plan.bytes_to_copy()), None);
                        widgets::stat_divider(ui);
                        widgets::stat_cell(ui, "将跳过", plan.skip_count, "目标已存在且策略为跳过", None);
                        widgets::stat_divider(ui);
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
                widgets::section_header(ui, "同步控制", "");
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
    let checks_paused = app.snapshot.settings.execution.automation_paused
        || app.snapshot.settings.execution.subscription_auto_paused;
    let mut save_interval = false;
    let subs = app.snapshot.subscriptions.clone();
    let accounts = app.snapshot.accounts.accounts.clone();
    app.publish.sub_account =
        widgets::account_choice_id(&accounts, &app.publish.sub_account);
    if app.publish.sub_edit_id.is_some() {
        app.publish.sub_edit_account =
            widgets::account_choice_id(&accounts, &app.publish.sub_edit_account);
    }
    let new_account_ok = app.publish.sub_account.trim().is_empty()
        || accounts.iter().any(|account| {
            account.id == app.publish.sub_account && account.is_usable()
        });
    if checks_paused {
        ui.alert("订阅的检查、基线建立、新投稿下载与自动处理在当前重构阶段均暂停执行；订阅设置与已有基线保留，WebHook、录制与手动稿件下载不受影响。")
            .title("订阅处理已暂停")
            .warning();
    }
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "B 站合集与系列订阅", "");
        ui.field("合集或系列链接").children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut app.publish.sub_url).w_fill().placeholder("https://space.bilibili.com/<UID>/lists/<ID>?type=season 或 series").icon(IconName::Link);
                if ui.button(if add_pending { "读取中…" } else { "添加订阅" }).icon(IconName::Plus).primary().disabled(add_pending || app.publish.sub_url.trim().is_empty() || !new_account_ok).clicked() {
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
            ui.field("下载账户").children(|ui| {
                widgets::account_select(
                    ui,
                    &mut app.publish.sub_account,
                    &accounts,
                    Some("不使用账户（匿名下载）"),
                );
            });
            ui.field("自动检查间隔（分钟）").children(|ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    ui.number_input(&mut app.settings.draft.subscription_check_minutes, 1_u64..=1440).w_fill();
                    if ui.button("保存间隔").outline().small().clicked() {
                        save_interval = true;
                    }
                });
            });
        });
        if !new_account_ok {
            ui.alert("请先在账户页登录可用的 B 站账号，并在此选择订阅下载账户。").title("需要可用账户").warning();
        }
    });
    if save_interval {
        let minutes = app.settings.draft.subscription_check_minutes;
        let mut settings = app.snapshot.settings.clone();
        settings.subscription_check_minutes = minutes;
        match app.backend.save_settings(settings) {
            Ok(()) => {
                app.settings.draft.subscription_check_minutes = minutes;
                app.async_rt.toast("订阅检查间隔已保存", "", ToastTone::Success);
            }
            Err(err) => app.async_rt.toast("保存订阅检查间隔失败", err, ToastTone::Danger),
        }
    }

    if subs.is_empty() {
        widgets::card(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::Inbox,
                "还没有订阅",
                if checks_paused {
                    "粘贴一个 B 站合集或系列链接即可保存订阅。当前阶段订阅检查与自动处理暂停，恢复功能后才会建立基线与下载新投稿。"
                } else {
                    "粘贴一个 B 站合集或系列链接。添加后会自动建立基线；之后有新投稿时，下载任务会出现在任务队列。"
                },
                None,
            );
        });
        return;
    }

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        let enabled = subs.iter().filter(|s| s.enabled).count();
        ui.text(format!(
            "{} 个订阅 · {enabled} 个启用{}",
            subs.len(),
            if checks_paused { " · 检查与自动处理已暂停" } else { "" }
        )).text_sm().muted();
        ui.spacer();
        if ui.button(if any_checking { "检查中…" } else { "立即检查全部启用订阅" }).icon(IconName::Refresh).outline().small().disabled(any_checking || checks_paused).clicked() {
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
                if ui.button(if checking { "检查中…" } else { "立即检查" }).icon(IconName::Refresh).outline().small().disabled(checking || checks_paused).aria_label(format!("立即检查订阅：{}", sub.name)).clicked() {
                    *do_check_one = Some(sub.id.clone());
                }
                if ui.button("移除订阅").icon(IconName::Trash).ghost().small().aria_label(format!("移除订阅：{}", sub.name)).clicked() {
                    *do_remove = Some(sub.id.clone());
                }
            });
            ui.text(format!("下载到：{} / <BV号>（每个视频独立子目录）", std::path::Path::new(&sub.download_dir).join(bililiveloom_core::subscription::safe_folder_name(&sub.name)).display())).text_sm().mono().muted().w_fill().truncate();
            let sub_anonymous = sub.account_id == ANONYMOUS_ACCOUNT_ID && sub.account.trim().is_empty();
            let sub_has_account = (!sub.account.trim().is_empty() || !sub.account_id.trim().is_empty())
                && !sub_anonymous;
            let sub_account_ok = accounts.iter().any(|account| {
                account.is_usable()
                    && if sub.account_id.trim().is_empty() {
                        account.backend_key == sub.account
                    } else {
                        account.id == sub.account_id
                    }
            });
            if (!sub_has_account && !sub_anonymous) || (sub_has_account && !sub_account_ok)
            {
                ui.alert("这个订阅没有可解析的下载账户（旧记录可能还未迁移）；请点击“编辑订阅”重新选择账户，或明确改为不使用账户。系统不会自动改用其他账号。").warning();
            }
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
                        ui.field("下载账户").children(|ui| {
                            widgets::account_select(
                                ui,
                                &mut app.publish.sub_edit_account,
                                &accounts,
                                Some("不使用账户（匿名下载）"),
                            );
                        });
                    });
                    if let Some(err) = app.publish.sub_edit_error.clone() {
                        widgets::inline_error(ui, &err);
                    }
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let edit_account_ok = app.publish.sub_edit_account.trim().is_empty()
                            || accounts.iter().any(|account| {
                                account.id == app.publish.sub_edit_account
                                    && account.is_usable()
                            });
                        if ui.button("保存订阅设置").small().primary().disabled(!edit_account_ok).clicked() {
                            let quality = app.publish.sub_edit_quality_value();
                            let account_id = if app.publish.sub_edit_account.trim().is_empty() {
                                ANONYMOUS_ACCOUNT_ID.to_string()
                            } else {
                                app.publish.sub_edit_account.trim().to_string()
                            };
                            match app.backend.set_subscription_options(
                                &sub_id_for_edit,
                                quality,
                                &app.publish.sub_edit_dir,
                                &account_id,
                            ) {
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
                widgets::section_header(ui, "WebDAV 远端同步", "");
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
            });
        });
        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "远端同步任务", "");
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
            });
        });
    });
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
