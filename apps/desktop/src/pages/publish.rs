use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{path_file_name, PublishTab, DOWNLOAD_QUALITY_LABELS, SUB_QUALITIES};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

#[path = "publish_upload.rs"]
pub(super) mod upload;
#[path = "publish_cover.rs"]
pub(crate) mod cover;

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    if app.publish.tab == PublishTab::Upload {
        upload::show(app, ui);
        return;
    }
    let mut do_download = false;
    let mut do_preview_sync = false;
    let mut do_sync = false;
    let mut do_add_sub = false;
    let mut do_check_all_subs = false;
    let mut do_check_sub: Option<String> = None;
    let mut do_toggle_sub: Option<(String, bool)> = None;
    let mut do_remove_sub: Option<String> = None;
    let mut do_webdav = false;
    let biliup_ready = app.snapshot.tools.available("biliup");

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, app.publish.tab.label(), app.page.subtitle(), |_| {});
        if !biliup_ready && !matches!(app.publish.tab, PublishTab::Sync | PublishTab::Webdav) {
            ui.alert("biliup CLI 不可用。上传与视频下载会明确失败，直到在设置中配置 biliup.exe 或把它放到程序旁的 tools 目录。B 站登录与账户管理在左侧“账户”页。").title("缺少 biliup 引擎").warning();
        }

        match app.publish.tab {
            PublishTab::Upload => unreachable!(),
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
            PublishTab::Records => records_tab(app, ui),
        }
    });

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
                ui.field("视频链接（每行一条）").children(|ui| {
                    ui.textarea(&mut app.publish.download_url).w_fill().multiline(3)
                        .placeholder("https://www.bilibili.com/video/BV… 1-3,5");
                    widgets::hint(ui, "每行链接后可用空格指定分 P 范围。省略时使用下方的共同设置。");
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
                let entries = app.publish.download_batch();
                let valid = entries.iter().filter(|(_, result)| result.is_ok()).count();
                for (line, result) in entries.iter().filter(|(_, result)| result.is_err()).take(4) {
                    if let Err(error) = result {
                        widgets::inline_error(ui, &format!("第 {line} 行 {error}"));
                    }
                }
                if !account_ok {
                    ui.alert("当前保存的下载账户无法解析或不可用；请重新选择，系统不会自动改用其他账号或匿名下载。").title("需要可用账户").warning();
                }
                if ui.button(format!("加入下载队列 ({valid})")).icon(IconName::Download).primary().w_fill().disabled(valid == 0 || !account_ok || app.async_rt.is_pending("publish.download")).clicked() {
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
        ui.switch(&mut app.publish.sub_include_existing, "首次检查也下载扫描到的已有投稿")
            .disabled(add_pending);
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
                "默认用已有投稿建立基线。勾选首次检查下载选项后，扫描到的已有投稿也会进入队列。",
                None,
            );
        });
        return;
    }

    ui.row().w_fill().gap(8).items_center().children(|ui| {
        let enabled = subs.iter().filter(|s| s.enabled).count();
        ui.text(format!("{} 个订阅 · {enabled} 个启用", subs.len())).text_sm().muted();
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
                ui.text(format!(
                    "已记录 {} 条 · 上次扫描 {} 条 · 清晰度 {}",
                    sub.seen.len(),
                    sub.last_listed,
                    sub_quality_label(&sub.quality)
                )).text_sm().muted();
                if let Some(next) = bililiveloom_core::subscription::next_check_at(
                    &sub,
                    app.snapshot.settings.subscription_check_minutes,
                    chrono::Utc::now(),
                ) {
                    let next_label = if sub.last_checked.is_none() {
                        "下次检查：立即".to_string()
                    } else {
                        format!("下次检查：{}", widgets::short_time(next))
                    };
                    ui.text(next_label).text_sm().muted();
                }
                if sub.last_found > 0 {
                    widgets::badge(ui, format!("上次新增 {}", sub.last_found), widgets::Tone::Accent);
                } else if sub.last_checked.is_some() && sub.last_error.is_none() && sub.baseline_done {
                    widgets::hint(ui, "上次检查无新增");
                }
                if !sub.baseline_done {
                    widgets::badge(ui, if sub.include_existing { "待检查历史稿件" } else { "待建立基线" }, widgets::Tone::Warning);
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

enum RecordAct {
    Check(String),
    Step(String, String),
    ResolveStep(String, String, bool),
    Task(String),
    Recycle(String),
    Confirm(String),
    Retry(String),
}

fn record_status_tone(status: bililiveloom_core::upload_records::UploadRecordStatus) -> widgets::Tone {
    use bililiveloom_core::upload_records::UploadRecordStatus as S;
    match status {
        S::Approved => widgets::Tone::Success,
        S::Submitted | S::Pending => widgets::Tone::Accent,
        S::Unknown => widgets::Tone::Warning,
        S::Rejected => widgets::Tone::Danger,
        S::Failed => widgets::Tone::Danger,
        S::NotSubmitted => widgets::Tone::Neutral,
    }
}

fn record_step_tone(status: bililiveloom_core::upload_records::PostStepStatus) -> widgets::Tone {
    use bililiveloom_core::upload_records::PostStepStatus as S;
    match status {
        S::Succeeded => widgets::Tone::Success,
        S::Failed => widgets::Tone::Danger,
        S::Unknown => widgets::Tone::Warning,
        S::Pending | S::Running => widgets::Tone::Accent,
        S::Blocked | S::Skipped => widgets::Tone::Neutral,
    }
}

fn records_tab(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    use bililiveloom_core::upload_records::{
        step_label, PostStepStatus, RecycleStatus, UploadRecordStatus,
    };
    if app.publish.upload_record_task_filter.is_some()
        && ui.button("显示全部投稿记录").outline().small().clicked()
    {
        app.publish.upload_record_task_filter = None;
    }
    let records: Vec<_> = app.snapshot.upload_records.iter()
        .filter(|record| app.publish.upload_record_task_filter.as_ref()
            .is_none_or(|task| record.task_id.as_ref() == Some(task)))
        .cloned().collect();
    if records.is_empty() {
        widgets::card(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::Inbox,
                "还没有投稿记录",
                "从「B站投稿」提交或追加分 P 后，会在这里保存提交结果、稿件审核状态、投稿后处理步骤与源文件回收记录。",
                None,
            );
        });
        return;
    }
    let mut action: Option<RecordAct> = None;
    widgets::card(ui, |ui| {
        ui.row().w_fill().items_center().children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                ui.heading("投稿记录与审核跟踪");
                ui.text("记录提交结果、审核状态、合集/评论/置顶步骤和源文件回收。结果未知的记录会阻止重复投稿，先核对或确认未提交后再重试。")
                    .text_sm()
                    .muted();
            });
        });
    });
    for record in &records {
        let id = record.id.clone();
        let target = record.target.trim().to_string();
        let has_vid = record.bvid.as_deref().is_some_and(|v| !v.trim().is_empty())
            || target.to_ascii_lowercase().starts_with("bv")
            || target.to_ascii_lowercase().starts_with("av");
        let check_pending = app.async_rt.is_pending(&format!("publish.record.check.{id}"));
        let recycle_pending = app.async_rt.is_pending(&format!("publish.record.recycle.{id}"));
        let confirm_pending = app.async_rt.is_pending(&format!("publish.record.confirm.{id}"));
        let retry_pending = app.async_rt.is_pending(&format!("publish.record.retry.{id}"));
        widgets::card(ui, |ui| {
            ui.column().w_fill().gap(5).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    widgets::badge(ui, record.status.label(), record_status_tone(record.status));
                    widgets::badge(
                        ui,
                        if record.is_append() { "追加分 P" } else { "新投稿" },
                        widgets::Tone::Neutral,
                    );
                    if record.auto_merge {
                        widgets::badge(ui, "断播自动追加", widgets::Tone::Accent);
                    }
                    ui.text(if record.title.trim().is_empty() { "（无标题）" } else { record.title.trim() })
                        .font_medium()
                        .w_fill()
                        .truncate();
                    ui.text(widgets::ago(record.created_at)).text_sm().muted();
                });
                if let Some(link) = record.link() {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text(&link).text_sm().mono().muted().w_fill().truncate();
                        if ui.button("复制链接").icon(IconName::Copy).ghost().small().clicked() {
                            ui.copy_text(&link);
                        }
                    });
                }
                if !record.status_message.trim().is_empty() {
                    ui.text(&record.status_message).text_sm().muted().w_fill();
                }
                if !record.reject_reason.trim().is_empty() {
                    widgets::inline_error(ui, &format!("退回原因：{}", record.reject_reason));
                }
                if record.is_append() {
                    widgets::hint(ui, "追加审核结果请在 B 站稿件管理核对新增分 P。");
                }
                if let Some(err) = &record.last_check_error {
                    widgets::inline_error(ui, &format!("最近一次审核查询失败：{err}"));
                }
                let mut meta = format!(
                    "源文件 {} 个 · 已记录分 P {} 个",
                    record.files.len(),
                    record.parts.len()
                );
                if let Some(checked) = record.last_checked_at {
                    meta.push_str(&format!(" · 上次核对 {}", widgets::ago(checked)));
                }
                if let Some(next) = record.next_audit_at() {
                    meta.push_str(&format!(" · 下次核对 {}", widgets::short_time(next)));
                }
                ui.text(meta).text_sm().muted();
                if let Some(task_id) = &record.task_id {
                    if app.snapshot.tasks.iter().any(|task| &task.id == task_id)
                        && ui.button("打开上传任务").ghost().small().clicked()
                    {
                        action = Some(RecordAct::Task(task_id.clone()));
                    }
                }
                if !record.files.is_empty() {
                    let names: Vec<String> = record
                        .files
                        .iter()
                        .take(3)
                        .map(|file| path_file_name(&file.path))
                        .collect();
                    let more = if record.files.len() > 3 {
                        format!(" 等 {} 个", record.files.len())
                    } else {
                        String::new()
                    };
                    ui.text(format!("源文件：{}{more}", names.join("、")))
                        .text_sm()
                        .muted()
                        .w_fill()
                        .truncate();
                }
                if !record.steps.is_empty() {
                    widgets::hint(ui, "投稿后处理（各步骤独立记录，失败只重试对应步骤）：");
                    for step in &record.steps {
                        let step_key = format!("publish.record.step.{id}.{}", step.kind);
                        let step_pending = app.async_rt.is_pending(&step_key);
                        let pin_waiting = step.kind == bililiveloom_core::upload_records::STEP_PIN
                            && record
                                .step(bililiveloom_core::upload_records::STEP_COMMENT)
                                .is_none_or(|comment| comment.status != PostStepStatus::Succeeded);
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(step_label(&step.kind)).text_sm().font_medium();
                            widgets::badge(ui, step.status.label(), record_step_tone(step.status));
                            if step.attempts > 0 {
                                ui.text(format!("尝试 {} 次", step.attempts)).text_sm().muted();
                            }
                            ui.text(&step.message).text_sm().muted().w_fill().truncate();
                            if record.status == UploadRecordStatus::Approved
                                && matches!(step.status, PostStepStatus::Pending | PostStepStatus::Failed | PostStepStatus::Unknown)
                            {
                                if pin_waiting {
                                    widgets::hint(ui, "等待评论步骤成功");
                                } else if step.status == PostStepStatus::Unknown {
                                    if ui.button("已完成…").ghost().small().disabled(step_pending).clicked() {
                                        action = Some(RecordAct::ResolveStep(id.clone(), step.kind.clone(), true));
                                    }
                                    if ui.button("核对后重试…").outline().small().disabled(step_pending).clicked() {
                                        action = Some(RecordAct::ResolveStep(id.clone(), step.kind.clone(), false));
                                    }
                                } else {
                                    let label = if step.status == PostStepStatus::Failed {
                                        "重试此步骤"
                                    } else {
                                        "执行此步骤"
                                    };
                                    if ui.button(label).outline().small().disabled(step_pending).clicked() {
                                        action = Some(RecordAct::Step(id.clone(), step.kind.clone()));
                                    }
                                }
                            }
                        });
                    }
                }
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(format!(
                        "源文件回收：{}",
                        record.recycle.status.label()
                    ))
                    .text_sm()
                    .muted();
                    if !record.recycle.message.trim().is_empty() {
                        ui.text(&record.recycle.message).text_sm().muted().w_fill().truncate();
                    }
                });
                if !record.recycle.receipts.is_empty() {
                    widgets::hint(
                        ui,
                        format!("已移至回收站 {} 个文件，可在素材库回收站还原。", record.recycle.receipts.len()),
                    );
                }
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if has_vid && !record.is_append()
                        && matches!(
                            record.status,
                            UploadRecordStatus::Submitted
                                | UploadRecordStatus::Approved
                                | UploadRecordStatus::Rejected
                                | UploadRecordStatus::Unknown
                        )
                    {
                        if ui
                            .button(if check_pending { "查询中…" } else { "检查审核状态" })
                            .icon(IconName::Refresh)
                            .outline()
                            .small()
                            .disabled(check_pending)
                            .clicked()
                        {
                            action = Some(RecordAct::Check(id.clone()));
                        }
                    }
                    if record.status == UploadRecordStatus::Unknown {
                        if ui
                            .button(if confirm_pending { "确认中…" } else { "确认未提交" })
                            .outline()
                            .small()
                            .disabled(confirm_pending)
                            .tooltip("仅在已核对平台确认没有该稿件时使用；确认后允许重新投稿")
                            .clicked()
                        {
                            action = Some(RecordAct::Confirm(id.clone()));
                        }
                    }
                    if record.status.can_retry() && !record.retry_claimed {
                        if ui
                            .button(if retry_pending { "提交中…" } else { "按原参数重新投稿" })
                            .icon(IconName::Upload)
                            .primary()
                            .small()
                            .disabled(retry_pending)
                            .clicked()
                        {
                            action = Some(RecordAct::Retry(id.clone()));
                        }
                    }
                    if record.status == UploadRecordStatus::Approved
                        && !record.is_append()
                        && record.recycle.status != RecycleStatus::Done
                    {
                        if ui
                            .button(if recycle_pending { "回收中…" } else { "回收源文件…" })
                            .outline()
                            .small()
                            .disabled(recycle_pending)
                            .tooltip("移至应用回收站；会先核对文件身份与其他引用")
                            .clicked()
                        {
                            action = Some(RecordAct::Recycle(id.clone()));
                        }
                    }
                });
                if record.status == UploadRecordStatus::Pending {
                    widgets::hint(ui, "上传任务仍在排队或执行中，完成后会自动更新此记录。");
                }
            });
        });
    }
    match action {
        Some(RecordAct::Check(id)) => app.check_upload_record(&id),
        Some(RecordAct::Step(id, kind)) => app.run_upload_post_step(&id, &kind, false),
        Some(RecordAct::ResolveStep(id, kind, done)) => app.confirm_upload_post_retry = Some((id, kind, done)),
        Some(RecordAct::Task(id)) => {
            app.tasks.group = crate::forms::TaskGroup::All;
            app.tasks.kind_filter = None;
        app.tasks.source_filter = 0;
            app.tasks.search.clear();
            app.tasks.selected_id = Some(id);
            app.navigate(crate::app::Page::Tasks);
        }
        Some(RecordAct::Recycle(id)) => app.recycle_upload_sources(&id, true),
        Some(RecordAct::Confirm(id)) => app.confirm_upload_record_not_submitted(&id),
        Some(RecordAct::Retry(id)) => app.retry_upload_record(&id),
        None => {}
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
