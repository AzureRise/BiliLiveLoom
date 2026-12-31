use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{path_file_name, PublishTab, DOWNLOAD_QUALITY_LABELS, SUB_QUALITIES};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

#[path = "publish_upload.rs"]
pub(crate) mod upload;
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
    let biliup_ready = app.snapshot.tools.available("biliup");

    pages::page_scroll(ui, |ui| {
        let subtitle = if app.publish.tab == PublishTab::Sync {
            "选择文件或目录，再调用同步器。"
        } else {
            app.page.subtitle()
        };
        pages::page_header(ui, app.publish.tab.label(), subtitle, |_| {});
        if !biliup_ready && !matches!(app.publish.tab, PublishTab::Sync) {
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
        }
    });

    if app.publish.tab == PublishTab::Sync {
        let mut state = app.publish.sync_editor.take();
        if let Some(preset) = sync_editor(app, ui, &mut state) {
            app.publish.select_synchronizer(&preset);
        }
        app.publish.sync_editor = state;
    }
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
    let presets = app.backend.synchronizers();
    let mut selection = app.publish.recheck_synchronizer(&presets);
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w_fill().gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "同步文件", "");
                let files: Vec<_> = app.publish.sync_sources.iter().map(|path| {
                    (crate::forms::path_file_name(path), path.clone())
                }).collect();
                if let Some(widgets::FileRowAction::Remove(index)) = widgets::file_drop_zone(
                    ui, "选择或拖放文件", "也可拖入目录，保留目录内的相对结构。",
                    &files, false, "publish.sync.files", FileDialog::open_files().title("选择同步文件"),
                ) {
                    app.publish.sync_sources.remove(index);
                    app.publish.clear_sync_preview();
                }
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if ui.button("添加目录…").outline().small().clicked() {
                        ui.show_file_dialog("publish.sync.source", FileDialog::open_folder().title("选择同步源目录"));
                    }
                    if ui.button("清空").ghost().small().disabled(files.is_empty()).clicked() {
                        app.publish.sync_sources.clear();
                        app.publish.clear_sync_preview();
                    }
                });
            });
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "同步器", "");
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if synchronizer_picker(ui, &presets, &mut app.publish.sync_preset_id) {
                        if let Some(preset) = presets.iter().find(|preset| preset.id == app.publish.sync_preset_id) {
                            app.publish.select_synchronizer(preset);
                        } else {
                            app.publish.sync_preset = None;
                            app.publish.clear_sync_preview();
                        }
                        selection = app.publish.recheck_synchronizer(&presets);
                    }
                    if ui.button("新增同步器").icon(IconName::Plus).outline().clicked() {
                        app.publish.sync_editor = Some(crate::forms::SyncEditor {
                            recursive: true, ..Default::default()
                        });
                    }
                });
                if let Some(preset) = presets.iter().find(|preset| preset.id == app.publish.sync_preset_id) {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        let edit = ui.button("编辑同步器").outline().small().clicked();
                        let duplicate = ui.button("复制同步器").ghost().small().clicked();
                        if ui.button("删除同步器").danger().ghost().small().clicked() {
                            app.publish.sync_delete = Some((preset.id.clone(), preset.name.clone()));
                            ui.open_dialog("sync.delete");
                        }
                        if edit || duplicate {
                            let editor = synchronizer_editor(preset, duplicate);
                            app.publish.sync_editor = Some(editor);
                        }
                    });
                }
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
                            ui.text(format!("{} → {}", item.source.display(), item.destination.display())).w_fill().truncate();
                            ui.text(human_size(item.bytes)).text_sm().muted();
                        });
                    }
                    if plan.items.len() > 10 {
                        widgets::hint(ui, format!("另有 {} 个文件未在预览中展开。", plan.items.len() - 10));
                    }
                });
            }
            if let (Some(files), Ok(TaskSpec::Webdav(spec))) = (&app.publish.webdav_preview, app.publish.sync_task()) {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "WebDAV 计划预览", "服务器上的同名文件在执行时检查。");
                    ui.text(format!("共 {} 个文件", files.len())).text_sm().muted();
                    for file in files.iter().take(10) {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(if file.skip_in_batch { "跳过同名" } else { "待检查" }).text_sm().muted();
                            ui.text(bililiveloom_core::webdav::target_url(&spec, &file.relative)).w_fill().truncate();
                        });
                    }
                });
            }
        });
        ui.column().w(340.0).gap(16).children(|ui| {
            widgets::card(ui, |ui| {
                widgets::section_header(ui, "同步控制", "");
                widgets::summary_row(ui, "源", format!("{} 项", app.publish.sync_sources.len()));
                if let Some(preset) = presets.iter().find(|p| p.id == app.publish.sync_preset_id) {
                    sync_target_summary(ui, &preset.target);
                    if selection.is_err() && ui.button("确认新目标").outline().clicked() {
                        app.publish.select_synchronizer(preset);
                        selection = Ok(preset);
                    }
                }
                let validation = selection.and_then(|_| app.publish.sync_task()).and_then(|spec| validate_spec(&spec));
                widgets::validation_message(ui, &validation.as_ref().map(|_| ()).map_err(|e| e.clone()));
                ui.row().w_fill().gap(8).children(|ui| {
                    let previewing = app.async_rt.is_pending("publish.sync_preview");
                    if ui.button(if previewing { "计算中…" } else { "预览计划" }).icon(IconName::Eye).outline().w_fill().disabled(previewing || validation.is_err()).clicked() {
                        *do_preview = true;
                    }
                    let submitting = app.async_rt.is_pending("publish.sync_start");
                    if ui.button("开始同步").icon(IconName::Sync).primary().w_fill().disabled(submitting || validation.is_err()).clicked() {
                        *do_sync = true;
                    }
                });
            });
        });
    });
    if let Some((id, name)) = app.publish.sync_delete.clone() {
        if ui.alert_dialog("sync.delete", format!("删除同步器“{name}”？"))
            .description("仅删除预设。已入队任务和本地文件保持原样。")
            .cancel("取消").confirm("删除").danger().confirmed()
        {
            match app.backend.delete_synchronizer(&id) {
                Ok(()) => {
                    if app.publish.sync_preset_id == id {
                        app.publish.sync_preset_id.clear();
                        app.publish.sync_preset = None;
                        app.publish.clear_sync_preview();
                    }
                    app.async_rt.toast("同步器已删除", name, ToastTone::Success);
                }
                Err(error) => app.async_rt.toast("无法删除同步器", error, ToastTone::Warning),
            }
            app.publish.sync_delete = None;
        } else if !ui.is_dialog_open("sync.delete") {
            app.publish.sync_delete = None;
        }
    }
}

pub(crate) fn sync_target_summary(ui: &mut Ui<'_>, target: &SynchronizerTarget) {
    let (recursive, conflict) = match target {
        SynchronizerTarget::Local { directory, recursive, conflict } => {
            widgets::summary_row(ui, "目标", directory);
            (*recursive, *conflict)
        }
        SynchronizerTarget::WebDav { base_url, username, remote_dir, recursive, skip_existing, .. } => {
            widgets::summary_row(ui, "服务", base_url);
            widgets::summary_row(ui, "远端目录", if remote_dir.is_empty() { "/" } else { remote_dir });
            widgets::summary_row(ui, "账户", if username.is_empty() { "匿名" } else { username });
            (*recursive, if *skip_existing { SyncConflict::Skip } else { SyncConflict::Overwrite })
        }
    };
    widgets::summary_row(ui, "冲突策略", conflict.label());
    widgets::summary_row(ui, "包含子目录", if recursive { "是" } else { "否" });
}

pub(crate) fn synchronizer_editor(preset: &SynchronizerPreset, duplicate: bool) -> crate::forms::SyncEditor {
    let mut editor = crate::forms::SyncEditor::default();
    if !duplicate {
        editor.id = Some(preset.id.clone());
        editor.name = preset.name.clone();
    }
    match &preset.target {
        SynchronizerTarget::Local { directory, recursive, conflict } => {
            editor.directory = directory.clone();
            editor.recursive = *recursive;
            editor.conflict = *conflict;
        }
        SynchronizerTarget::WebDav { base_url, username, remote_dir, recursive, skip_existing, credential_id } => {
            editor.webdav = true;
            editor.base_url = base_url.clone();
            editor.username = username.clone();
            editor.remote_dir = remote_dir.clone();
            editor.recursive = *recursive;
            editor.overwrite = !skip_existing;
            editor.credential_id = credential_id.clone();
        }
    }
    editor
}

#[cfg(test)]
mod manual_sync_tests {
    use super::*;
    use crate::forms::PublishForm;

    fn local() -> SynchronizerPreset {
        SynchronizerPreset {
            id: "archive".into(), name: "Archive".into(),
            target: SynchronizerTarget::Local {
                directory: std::env::temp_dir().to_string_lossy().into_owned(),
                recursive: true, conflict: SyncConflict::Overwrite,
            },
        }
    }

    #[test]
    fn manual_sync_rename_preserves_preview_but_edit_requires_confirmation() {
        let mut form = PublishForm::new(&Settings::default());
        let mut saved = local();
        form.select_synchronizer(&saved);
        form.sync_sources.push("video.flv".into());
        form.sync_preview = Some(Default::default());
        saved.name = "Renamed".into();
        form.recheck_synchronizer(std::slice::from_ref(&saved)).unwrap();
        assert_eq!(form.sync_preset.as_ref(), Some(&saved));
        assert!(form.sync_preview.is_some());
        if let SynchronizerTarget::Local { directory, .. } = &mut saved.target {
            *directory = std::env::temp_dir().join("changed").to_string_lossy().into_owned();
        }
        let presets = std::slice::from_ref(&saved);
        assert!(form.checked_sync_task(presets).is_err());
        assert!(form.sync_preview.is_none() && form.sync_task().is_err());
        assert!(form.recheck_synchronizer(presets).is_err());
        form.select_synchronizer(&saved);
        let (_, task) = form.checked_sync_task(presets).unwrap();
        assert_eq!(task, saved.task(vec!["video.flv".into()]).unwrap());
    }

    #[test]
    fn manual_sync_never_substitutes_a_same_named_target_or_a_changed_credential() {
        let mut saved = local();
        saved.target = SynchronizerTarget::WebDav {
            base_url: "https://example.test".into(), remote_dir: "videos".into(), username: "user".into(),
            recursive: false, skip_existing: true, credential_id: Some("first".into()),
        };
        let mut form = PublishForm::new(&Settings::default());
        form.select_synchronizer(&saved);
        form.webdav_preview = Some(vec![]);
        let replacement = SynchronizerPreset { id: "other".into(), ..saved.clone() };
        assert!(form.recheck_synchronizer(&[replacement]).is_err());
        assert!(form.webdav_preview.is_none());
        assert_eq!(form.sync_preset_id, saved.id);
        form.select_synchronizer(&saved);
        if let SynchronizerTarget::WebDav { credential_id, .. } = &mut saved.target {
            *credential_id = Some("second".into());
        }
        assert!(form.recheck_synchronizer(&[saved]).is_err());
    }

    #[test]
    fn manual_sync_duplicate_keeps_conflict_policy_without_editing_the_original() {
        let saved = local();
        let copy = synchronizer_editor(&saved, true);
        assert!(copy.id.is_none() && copy.name.is_empty());
        assert_eq!(copy.conflict, SyncConflict::Overwrite);
        assert!(copy.recursive);
        assert_eq!(synchronizer_editor(&saved, false).id, Some(saved.id));
    }
}

pub(crate) fn synchronizer_picker(ui: &mut Ui<'_>, presets: &[SynchronizerPreset], current: &mut String) -> bool {
    let mut choices = vec![(String::new(), "选择同步器".to_string())];
    choices.extend(presets.iter().map(|p| {
        let kind = match &p.target {
            SynchronizerTarget::Local { .. } => "本地",
            SynchronizerTarget::WebDav { .. } => "WebDAV",
        };
        (p.id.clone(), format!("{kind} · {}", p.name))
    }));
    if !current.is_empty() && !presets.iter().any(|p| p.id == *current) {
        choices.push((current.clone(), "同步器已失效".to_string()));
    }
    ui.select(current, &choices).aria_label("选择同步器").w_fill().changed()
}

pub(crate) fn sync_editor(app: &mut DesktopApp, ui: &mut Ui<'_>, state: &mut Option<crate::forms::SyncEditor>) -> Option<SynchronizerPreset> {
    let key = "sync.editor";
    if state.is_none() {
        if ui.is_dialog_open(key) { ui.close_dialog(key); }
        return None;
    }
    if ui.dialog_dismissed(key) {
        *state = None;
        return None;
    }
    if !ui.is_dialog_open(key) { ui.open_dialog(key); }
    let Some(editor) = state.as_mut() else { return None };
    let mut cancel = false;
    let mut saved = None;
    ui.sheet(key)
        .title(if editor.id.is_some() { "编辑同步器" } else { "新增同步器" })
        .description("设置同步方式、目标目录和冲突策略。")
        .size(520.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    ui.field("名称").children(|ui| {
                        ui.text_input(&mut editor.name).w_fill().placeholder("例如 录播备份");
                    });
                    ui.field("同步方式").children(|ui| {
                        ui.select(&mut editor.webdav, &[(false, "本地同步"), (true, "WebDAV")]).w_fill();
                    });
                    if editor.webdav {
                        ui.field("WebDAV 集合地址").children(|ui| {
                            ui.text_input(&mut editor.base_url).w_fill().placeholder("https://dav.example.com/backup");
                        });
                        ui.field("远端目录").children(|ui| {
                            ui.text_input(&mut editor.remote_dir).w_fill().placeholder("留空使用集合根目录");
                        });
                        ui.field("用户名").children(|ui| {
                            ui.text_input(&mut editor.username).w_fill();
                        });
                        ui.field("密码").children(|ui| {
                            let placeholder = if editor.credential_id.is_some() { "留空保留原凭据" } else { "匿名访问可留空" };
                            ui.text_input(&mut editor.password).password().w_fill().placeholder(placeholder);
                        });
                        ui.switch(&mut editor.overwrite, "覆盖已存在的目标文件");
                        let probing = app.async_rt.is_pending("sync.webdav_probe");
                        if ui.button(if probing { "连接测试中…" } else { "测试 WebDAV 连接" })
                            .outline().small().disabled(probing || editor.base_url.trim().is_empty()).clicked()
                        {
                            let spec = WebDavSpec {
                                source: ".".into(),
                                base_url: editor.base_url.trim().to_owned(),
                                username: editor.username.trim().to_owned(),
                                password: editor.password.clone(),
                                credential_id: if editor.password.is_empty() { editor.credential_id.clone() } else { None },
                                use_environment_password: false,
                                ..Default::default()
                            };
                            app.async_rt.spawn(app.backend.clone(), "sync.webdav_probe", false, Some("WebDAV 集合可访问"), move |_| {
                                bililiveloom_core::webdav::probe_connection(&spec)?;
                                Ok(Payload::None)
                            });
                        }
                    } else {
                        ui.field("目标目录").children(|ui| {
                            widgets::path_picker(ui, &mut editor.directory, "选择或输入目标目录", "publish.sync.destination",
                                FileDialog::open_folder().title("选择同步目标目录"), "选择目标目录");
                        });
                        ui.field("冲突策略").children(|ui| {
                            ui.select(&mut editor.conflict, &SyncConflict::ALL).w_fill();
                        });
                    }
                    ui.switch(&mut editor.recursive, "包含子目录");
                    if let Some(error) = &editor.error {
                        widgets::inline_error(ui, error);
                    }
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                cancel = ui.button("取消").outline().clicked();
                let target_empty = if editor.webdav { editor.base_url.trim().is_empty() } else { editor.directory.trim().is_empty() };
                if ui.button("保存同步器").primary().disabled(editor.name.trim().is_empty() || target_empty).clicked() {
                    let result = if editor.webdav {
                        let target = SynchronizerTarget::WebDav {
                            base_url: editor.base_url.clone(),
                            username: editor.username.clone(),
                            remote_dir: editor.remote_dir.clone(),
                            credential_id: editor.credential_id.clone(),
                            recursive: editor.recursive,
                            skip_existing: !editor.overwrite,
                        };
                        app.backend.save_webdav_synchronizer(editor.id.as_deref(), &editor.name, target, &editor.password)
                    } else {
                        let target = SynchronizerTarget::Local {
                            directory: editor.directory.clone(), recursive: editor.recursive, conflict: editor.conflict,
                        };
                        app.backend.save_synchronizer(editor.id.as_deref(), &editor.name, target)
                    };
                    match result {
                        Ok(preset) => saved = Some(preset),
                        Err(error) => editor.error = Some(error),
                    }
                }
            });
        });
    if saved.is_some() || cancel { ui.close_dialog(key); }
    if let Some(preset) = saved {

        *state = None;
        app.async_rt.toast("同步器已保存", preset.name.clone(), ToastTone::Success);
        return Some(preset);
    } else if cancel || ui.dialog_dismissed(key) {
        *state = None;
    }
    None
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
        || app.backend.checking_subscriptions()
        || app.async_rt.is_pending_prefix("publish.sub.check.");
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
        ui.row().w_fill().items_center().gap(10).children(|ui| {
            ui.text("自动检查间隔").font_medium();
            ui.number_input(&mut app.settings.draft.subscription_check_minutes, 1_u64..=1440).w(124);
            ui.text("分钟").text_sm().muted();
            ui.spacer();
            ui.text(app.settings.save.status()).text_sm().muted();
        });
        app.settings_feedback(ui);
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
        });
        if !new_account_ok {
            ui.alert("请先在账户页登录可用的 B 站账号，并在此选择订阅下载账户。").title("需要可用账户").warning();
        }
    });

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
            let filtered = app.publish.upload_record_task_filter.is_some();
            ui.text(if filtered { "未找到记录" } else { "暂无投稿记录" }).muted();
            if ui.button("去投稿").outline().clicked() {
                app.publish.upload_view = crate::forms::UploadView::Edit;
            }
        });
        return;
    }
    let mut action: Option<RecordAct> = None;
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
                    if app.publish.upload_record_task_filter.is_some() {
                        widgets::badge(ui, "关联任务", widgets::Tone::Accent);
                    }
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
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(format!("已移至回收站 {} 个文件", record.recycle.receipts.len())).text_sm().muted();
                        if ui.button("查看应用回收站").icon(IconName::Trash).outline().small().clicked() {
                            app.open_recovery();
                        }
                    });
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
