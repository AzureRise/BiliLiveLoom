use crate::app::{DesktopApp, Page};
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{AutomationTab, RuleActionKind, RuleDraft};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    if app.sheet_rule_open {
        app.sheet_rule_open = false;
        ui.open_dialog("rule.edit");
    }
    let rules = app.snapshot.automation.rules.clone();
    let runs = {
        let mut r = app.snapshot.automation.runs.clone();
        r.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        r
    };
    let inbox = {
        let mut n = app.snapshot.inbox.items.clone();
        n.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        n
    };
    let webhook = app.snapshot.webhook.clone();
    let accounts = app.snapshot.accounts.accounts.clone();
    let mut open_tasks: Option<String> = None;
    let mut hook_start = false;
    let mut hook_stop = false;
    let mut save_hook_settings = false;
    let mut new_rule = false;
    let mut edit_rule: Option<AutomationRule> = None;
    let mut delete_rule: Option<String> = None;
    let mut toggle_rule: Option<(String, bool)> = None;
    let mut move_rule: Option<(String, bool)> = None;
    let mut duplicate_rule: Option<AutomationRule> = None;
    let mut mark_read = false;
    let mut clear_read = false;
    let mut clear_runs = false;
    let mut retry_run: Option<String> = None;
    let mut view_inbox = None;
    let mut open_upload = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "自动化", app.page.subtitle(), |ui| {
            if app.automation.tab == AutomationTab::Rules
                && ui.button("新建规则").icon(IconName::Plus).primary().clicked()
            {
                new_rule = true;
            }
        });
        ui.tabs(&mut app.automation.tab, &AutomationTab::ALL);

        match app.automation.tab {
            AutomationTab::Rules => {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let t = ui.theme();
                        widgets::dot(ui, if webhook.running { t.success } else { t.warning }, 8.0);
                        ui.text(if webhook.running { format!("WebHook 正在监听 {} · 已接收 {} 个事件", webhook.address, webhook.received) } else { "WebHook 接收器未监听：外部录播姬、blrec、DDTV、oneLiveRec 与 FFmpeg 录制事件不会进入规则".into() }).text_sm();
                        ui.spacer();
                        if ui.button("查看事件").ghost().small().clicked() {
                            app.automation.tab = AutomationTab::Events;
                        }
                    });
                    let merge_minutes = app.snapshot.settings.break_merge_minutes;
                    if merge_minutes > 0 {
                        widgets::hint(ui, format!("断播归并已开启（{merge_minutes} 分钟）：同一房间断播后再次录制，自动投稿规则会在上一稿已提交时自动追加为分 P（同一规则、同一账户）。"));
                    } else {
                        widgets::hint(ui, "断播归并当前关闭：每次录制完成仍会创建新投稿。可在“事件与 WebHook”页设置断播归并窗口。");
                    }
                });
                if rules.is_empty() {
                    widgets::inset(ui, |ui| {
                        if widgets::empty_block(
                            ui,
                            IconName::Zap,
                            "还没有自动化规则",
                            "例如：外部录播姬 FileClosed 后，把录播转成 MP4；或者把带 XML 的录播压制后自动投稿。先建立一条“完成后转码”的规则即可开始。",
                            Some("新建规则"),
                        ) {
                            new_rule = true;
                        }
                    });
                } else {
                    for (index, rule) in rules.iter().enumerate() {
                        widgets::card(ui, |ui| {
                            ui.row().w_fill().gap(10).items_start().children(|ui| {
                                let mut enabled = rule.enabled;
                                if ui.switch(&mut enabled, "").aria_label(format!("启用或停用规则：{}", rule.name)).changed() {
                                    toggle_rule = Some((rule.id.clone(), enabled));
                                }
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.heading(&rule.name);
                                        widgets::badge(ui, rule.action.label(), widgets::Tone::Accent);
                                        if !rule.enabled {
                                            widgets::badge(ui, "已停用", widgets::Tone::Neutral);
                                        }
                                    });
                                    let event = match rule.event_type.as_str() {
                                        "" => "任意 WebHook 事件",
                                        "FileClosed" => "录制文件完成（FileClosed）",
                                        "StreamEnded" => "直播结束（StreamEnded）",
                                        other => other,
                                    };
                                    let room = rule.room_id.map(|r| format!("直播间 {r}")).unwrap_or_else(|| "全部直播间".into());
                                    let title = if rule.title_contains.trim().is_empty() { "任意标题".into() } else { format!("标题含“{}”", rule.title_contains) };
                                    ui.text(format!("触发：{event} · 范围：{room} · {title}")).text_sm().muted();
                                });
                                ui.row().gap(4).children(|ui| {
                                    if ui.button("上移").ghost().small().disabled(index == 0).clicked() {
                                        move_rule = Some((rule.id.clone(), true));
                                    }
                                    if ui.button("下移").ghost().small().disabled(index + 1 == rules.len()).clicked() {
                                        move_rule = Some((rule.id.clone(), false));
                                    }
                                    if ui.button("复制").outline().small().clicked() {
                                        duplicate_rule = Some(rule.clone());
                                    }
                                    if ui.button("编辑").icon(IconName::Edit).outline().small().clicked() {
                                        edit_rule = Some(rule.clone());
                                    }
                                    if ui.button("删除").icon(IconName::Trash).ghost().small().clicked() {
                                        delete_rule = Some(rule.id.clone());
                                    }
                                });
                            });
                        });
                    }
                }
            }
            AutomationTab::Events => {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let t = ui.theme();
                        widgets::dot(ui, if webhook.running { t.success } else { t.warning }, 8.0);
                        ui.column().gap(2).children(|ui| {
                            ui.text(if webhook.running { "WebHook 接收器运行中" } else { "WebHook 接收器未监听" }).font_medium();
                            ui.text(webhook.address.clone()).text_sm().mono().muted();
                        });
                        ui.spacer();
                        ui.text(format!("已接收 {} · 拒绝 {}", webhook.received, webhook.rejected)).text_sm().muted();
                        if webhook.running {
                            if ui.button("停止接收器").icon(IconName::Stop).outline().small().clicked() {
                                hook_stop = true;
                            }
                        } else {
                            if ui.button("启动接收器").icon(IconName::Play).primary().small().clicked() {
                                hook_start = true;
                            }
                        }
                    });
                    if let Some(err) = &webhook.last_error {
                        widgets::hint(ui, format!("最近一次被拒绝的原因：{err}"));
                    }
                    // Advertise exactly the public routes the server accepts
                    // (custom / blrec / ddtv / oneliverec); the recorder address
                    // itself is already shown from the server status above.
                    for (label, path) in bililiveloom_core::webhook::PUBLIC_WEBHOOK_HINTS {
                        let endpoint = webhook
                            .address
                            .replace(bililiveloom_core::webhook::WEBHOOK_PATH, *path);
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(*label).text_sm().muted();
                            ui.text(endpoint.clone()).text_sm().mono().w_fill().truncate();
                            if ui.button(format!("复制 {label}")).small().ghost().clicked() { ui.copy_text(&endpoint); }
                        });
                    }
                    widgets::hint(ui, "DDTV 与 oneLiveRec 只在录制完成后上报，适配器会同步补出 FileOpening / FileClosed；oneLiveRec 不提供标题与主播名。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "WebHook 设置", "");
                    ui.grid(260.0).w_fill().gap(12).children(|ui| {
                        ui.field("接收端口").children(|ui| {
                            ui.number_input(&mut app.settings.draft.webhook_port, 1024_u16..=65535).w_fill();
                        });
                        ui.field("黑名单（直播间号，逗号分隔；* 为全部）").children(|ui| {
                            ui.text_input(&mut app.settings.draft.webhook_blacklist).w_fill().placeholder("例如：123456,5440（* 忽略全部事件）");
                        });
                        ui.field("断播归并窗口（分钟，0 关闭）").children(|ui| {
                            ui.number_input(&mut app.settings.draft.break_merge_minutes, 0_u64..=1440).w_fill();
                        });
                    });
                    widgets::hint(ui, "断播归并仅作用于自动上传规则：同一房间上一场录制结束后的窗口内又开始录制，且上一场已提交取得 BV 号、属于同一规则与同一账户时，新录制会自动追加为上一稿件的分 P；否则仍创建新投稿。");
                    ui.switch(&mut app.settings.draft.auto_start_webhook, "启用 WebHook 接收器（应用启动时自动开始监听）");
                    ui.switch(&mut app.settings.draft.webhook_allow_external_files, "允许 custom / blrec / ddtv / oneliverec WebHook 引用录制目录之外的绝对文件路径（高风险）");
                    if ui.button("保存 WebHook 设置").icon(IconName::Save).outline().small().clicked() {
                        save_hook_settings = true;
                    }
                });
            }
            AutomationTab::Runs => {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.heading("规则运行记录");
                            ui.text("最近 500 次匹配结果。失败会说明是文件未找到、参数无效，还是任务无法创建。").text_sm().muted();
                        });
                        if ui.button("清空运行记录").icon(IconName::Trash).ghost().small().disabled(runs.is_empty()).clicked() {
                            clear_runs = true;
                        }
                    });
                });
                if runs.is_empty() {
                    widgets::inset(ui, |ui| {
                        widgets::empty_block(ui, IconName::History, "还没有规则运行记录", "当启用的规则匹配到新的 WebHook 事件时，这里会记录它创建了哪个任务，或为什么没有创建。", None);
                    });
                } else {
                    for run in runs.iter().take(120) {
                        widgets::card(ui, |ui| {
                            ui.row().w_fill().gap(10).items_start().children(|ui| {
                                widgets::badge(ui, if run.status == "success" { "成功" } else { "失败" }, if run.status == "success" { widgets::Tone::Success } else { widgets::Tone::Danger });
                                ui.column().w_fill().gap(3).children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&run.rule_name).font_medium();
                                        ui.text(widgets::short_time(run.created_at)).text_sm().muted();
                                        if run.retry_count > 0 {
                                            widgets::badge(ui, format!("已重试 {} 次", run.retry_count), widgets::Tone::Warning);
                                        }
                                    });
                                    ui.text(&run.message).text_sm().muted().w_fill();
                                    let mut detail = format!("事件 {}", run.event_id);
                                    if !run.event_type.is_empty() {
                                        detail.push_str(&format!(" · {}", run.event_type));
                                    }
                                    if let Some(room) = run.room_id {
                                        detail.push_str(&format!(" · 直播间 {room}"));
                                    }
                                    if !run.event_title.trim().is_empty() {
                                        detail.push_str(&format!(" · {}", run.event_title.trim()));
                                    }
                                    if let Some(file) = run.relative_path.as_deref().filter(|p| !p.trim().is_empty()) {
                                        detail.push_str(&format!(" · {file}"));
                                    }
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        ui.text(detail).text_sm().muted().w_fill().truncate();
                                        if ui.button("复制事件 ID").ghost().small().clicked() {
                                            ui.copy_text(&run.event_id);
                                        }
                                    });
                                });
                                ui.column().gap(4).children(|ui| {
                                    if !run.event_source.is_empty() {
                                        ui.text(format!("来源 {} · {}", run.event_source, run.event_id))
                                            .text_sm().muted().truncate();
                                    }
                                    if let Some(task_id) = &run.task_id {
                                        if ui.button("打开任务").icon(IconName::ArrowRight).outline().small().clicked() {
                                            open_tasks = Some(task_id.clone());
                                        }
                                    }
                                    if let Some(task_id) = &run.task_id {
                                        if app.snapshot.upload_records.iter().any(|record| record.task_id.as_ref() == Some(task_id))
                                            && ui.button("打开投稿记录").outline().small().clicked()
                                        {
                                            open_upload = Some(task_id.clone());
                                        }
                                    }
                                    if let Some(notification_id) = &run.notification_id {
                                        if ui.button("查看通知").icon(IconName::ArrowRight).outline().small().clicked() {
                                            view_inbox = Some(notification_id.clone());
                                        }
                                    }
                                    if run.retry_in_flight {
                                        widgets::hint(ui, "重试结果待核对");
                                    }
                                    if run.status == "failed"
                                        && !run.retry_in_flight
                                        && run.task_id.is_none()
                                        && run.notification_id.is_none()
                                    {
                                        let retry_key = format!("automation.retry_run.{}", run.id);
                                        let pending = app.async_rt.is_pending(&retry_key);
                                        if ui
                                            .button(if pending { "重试中…" } else { "重试失败步骤" })
                                            .icon(IconName::Refresh)
                                            .outline()
                                            .small()
                                            .disabled(pending)
                                            .tooltip("只重试这次失败的动作，不会重复已创建的任务或通知")
                                            .clicked()
                                        {
                                            retry_run = Some(run.id.clone());
                                        }
                                    }
                                });
                            });
                        });
                    }
                }
            }
            AutomationTab::Inbox => {
                if app.automation.inbox_notification_filter.is_some()
                    && ui.button("显示全部通知").outline().small().clicked()
                {
                    app.automation.inbox_notification_filter = None;
                }
                let inbox: Vec<_> = inbox.iter().filter(|item| {
                    app.automation.inbox_notification_filter.as_ref().is_none_or(|id| id == &item.id)
                }).collect();
                widgets::card(ui, |ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.heading("通知收件箱");
                            ui.text(format!("{} 条未读 · 共 {} 条。任务完成通知可在设置中开启；出站 WebHook 地址也在设置中配置。", inbox.iter().filter(|n| !n.read).count(), inbox.len())).text_sm().muted();
                        });
                        if ui.button("全部标为已读").icon(IconName::Check).outline().small().disabled(inbox.iter().all(|n| n.read)).clicked() {
                            mark_read = true;
                        }
                        if ui.button("清除已读").icon(IconName::Trash).ghost().small().disabled(inbox.iter().all(|n| !n.read)).clicked() {
                            clear_read = true;
                        }
                    });
                });
                if inbox.is_empty() {
                    widgets::inset(ui, |ui| {
                        widgets::empty_block(ui, IconName::Bell, "收件箱为空", "自动化里的“通知”动作、规则运行失败提示，以及开启后的任务完成通知会出现在这里。", None);
                    });
                } else {
                    for item in &inbox {
                        widgets::card(ui, |ui| {
                            ui.row().w_fill().gap(10).items_start().children(|ui| {
                                let t = ui.theme();
                                widgets::dot(ui, if item.read { t.muted_foreground } else { tone_color(&t, &item.tone) }, 8.0);
                                ui.column().w_fill().gap(3).children(|ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.text(&item.title).font_medium();
                                        if !item.read {
                                            widgets::badge(ui, "未读", widgets::Tone::Accent);
                                        }
                                        ui.text(widgets::ago(item.created_at)).text_sm().muted();
                                    });
                                    ui.text(&item.body).text_sm().muted().w_fill();
                                });
                            });
                        });
                    }
                }
            }
        }
    });

    if let Some((id, up)) = move_rule {
        if let Err(err) = app.backend.move_rule(&id, up) {
            app.async_rt.toast("无法调整规则顺序", err, ToastTone::Warning);
        }
    }
    if let Some(rule) = duplicate_rule {
        let mut draft = RuleDraft::from_rule(&rule);
        let name: String = draft.name.chars().take(55).collect();
        draft.name = format!("{name} 副本");
        draft.enabled = false;
        app.automation.draft = draft;
        app.automation.editing_id = None;
        app.automation.simulation = Default::default();
        ui.open_dialog("rule.edit");
    }
    if let Some((id, enabled)) = toggle_rule {
        if let Err(err) = app.backend.set_rule_enabled(&id, enabled) {
            app.async_rt.toast("更新规则状态失败", err, ToastTone::Danger);
        }
    }
    if let Some(id) = delete_rule {
        app.confirm_rule_delete = Some(id);
    }
    if let Some(rule) = edit_rule {
        app.automation.draft = RuleDraft::from_rule(&rule);
        app.automation.editing_id = Some(rule.id.clone());
        app.automation.simulation = Default::default();
        ui.open_dialog("rule.edit");
    }
    if new_rule {
        app.automation.draft = RuleDraft::new(&app.snapshot.settings);
        if app.automation.draft.upload_account.trim().is_empty() {
            app.automation.draft.upload_account = accounts
                .iter()
                .find(|account| account.is_usable())
                .map(|account| account.id.clone())
                .unwrap_or_default();
        }
        app.automation.editing_id = None;
        app.automation.simulation = Default::default();
        ui.open_dialog("rule.edit");
    }
    if hook_start {
        match app.backend.start_webhook() {
            Ok(_) => app.async_rt.toast("WebHook 接收器已启动", "", ToastTone::Success),
            Err(err) => app.async_rt.toast("无法启动 WebHook 接收器", err, ToastTone::Danger),
        }
    }
    if hook_stop {
        app.backend.stop_webhook();
        app.async_rt.toast("WebHook 接收器已停止", "", ToastTone::Info);
    }
    if save_hook_settings {
        let mut settings = app.snapshot.settings.clone();
        settings.webhook_port = app.settings.draft.webhook_port;
        settings.webhook_blacklist = app.settings.draft.webhook_blacklist.clone();
        settings.break_merge_minutes = app.settings.draft.break_merge_minutes;
        settings.auto_start_webhook = app.settings.draft.auto_start_webhook;
        settings.webhook_allow_external_files = app.settings.draft.webhook_allow_external_files;
        match app.backend.save_settings(settings) {
            Ok(()) => app.async_rt.toast("WebHook 设置已保存", "", ToastTone::Success),
            Err(err) => app.async_rt.toast("保存 WebHook 设置失败", err, ToastTone::Danger),
        }
    }
    if mark_read { app.backend.mark_notifications_read(); }
    if clear_read { app.backend.clear_read_notifications(); }
    if clear_runs { app.backend.clear_automation_runs(); }
    if let Some(id) = retry_run {
        app.retry_rule_run(&id);
    }
    if let Some(id) = view_inbox {
        app.automation.inbox_notification_filter = Some(id);
        app.automation.tab = AutomationTab::Inbox;
    }
    if let Some(id) = open_upload {
        app.publish.upload_record_task_filter = Some(id);
        app.publish.tab = crate::forms::PublishTab::Records;
        app.navigate(Page::Publish);
    }
    if let Some(id) = open_tasks {
        app.tasks.group = crate::forms::TaskGroup::All;
        app.tasks.kind_filter = None;
        app.tasks.source_filter = 0;
        app.tasks.search.clear();
        app.tasks.selected_id = Some(id);
        app.navigate(Page::Tasks);
    }

    rule_sheet(app, ui);
}

fn tone_color(t: &cpui::Theme, tone: &str) -> cpui::Color {
    match tone {
        "success" => t.success,
        "warning" => t.warning,
        "danger" => t.danger,
        _ => t.accent,
    }
}

fn rule_sheet(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let title = if app.automation.editing_id.is_some() { "编辑自动化规则" } else { "新建自动化规则" };
    let accounts = app.snapshot.accounts.accounts.clone();
    let break_merge_minutes = app.snapshot.settings.break_merge_minutes;
    app.automation.draft.upload_account =
        widgets::account_choice_id(&accounts, &app.automation.draft.upload_account);
    let mut save = false;
    let mut cancel = false;
    let mut test_rule = None;
    ui.sheet("rule.edit")
        .title(title)
        .description("规则响应外部录播姬、blrec、DDTV、oneLiveRec 与 FFmpeg 内部 WebHook 事件；不会扫描已存在的文件。")
        .size(560.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    let draft: &mut RuleDraft = &mut app.automation.draft;
                    ui.field("规则名称").children(|ui| {
                        ui.text_input(&mut draft.name).w_fill().placeholder("例如：完成后转码并同步").max_length(60);
                    });
                    ui.switch(&mut draft.enabled, "启用这条规则");
                    let event_value = draft.event_type.clone();
                    ui.field("触发事件").children(|ui| {
                        let options: Vec<(String, &str)> = vec![
                            ("FileClosed".into(), "录制文件完成（FileClosed）"),
                            ("StreamEnded".into(), "直播结束（StreamEnded）"),
                            (String::new(), "任意 WebHook 事件（谨慎使用）"),
                        ];
                        let mut value = draft.event_type.clone();
                        if ui.select(&mut value, &options).w_fill().changed() {
                            draft.event_type = value;
                        }
                    });
                    let _ = event_value;
                    ui.grid(200.0).w_fill().gap(10).children(|ui| {
                        ui.field("限定直播间号（留空 = 全部）").children(|ui| {
                            ui.text_input(&mut draft.room_id).w_fill().placeholder("例如 5440");
                        });
                        ui.field("标题包含（留空 = 不限）").children(|ui| {
                            ui.text_input(&mut draft.title_contains).w_fill().placeholder("按事件里的直播标题过滤");
                        });
                    });
                    ui.field("动作").children(|ui| {
                        ui.select(&mut draft.action_kind, &RuleActionKind::ALL).w_fill();
                    });
                    match draft.action_kind {
                        RuleActionKind::Transcode => {
                            widgets::encode_fields(ui, &mut draft.encode, true);
                        }
                        RuleActionKind::Burn => {
                            if draft.burn_encode.encoder.is_copy() {
                                draft.burn_encode = EncodeOptions::default();
                            }
                            widgets::encode_fields(ui, &mut draft.burn_encode, false);
                        }
                        RuleActionKind::Sync => {
                            ui.field("同步目标目录").children(|ui| {
                                widgets::path_picker(
                                    ui,
                                    &mut draft.sync_destination,
                                    "选择接收目录",
                                    "automation.sync.destination",
                                    FileDialog::open_folder().title("选择同步目标目录"),
                                    "选择目录",
                                );
                            });
                            ui.grid(200.0).w_fill().gap(10).children(|ui| {
                                ui.field("范围").children(|ui| {
                                    ui.switch(&mut draft.sync_recursive, "包含子目录");
                                });
                                ui.field("冲突策略").children(|ui| {
                                    ui.select(&mut draft.sync_conflict, &SyncConflict::ALL).w_fill();
                                });
                            });
                        }
                        RuleActionKind::Upload => {
                            ui.field("标题模板").children(|ui| {
                                ui.text_input(&mut draft.upload_title_template).w_fill().placeholder("{title}");
                            });
                            ui.grid(200.0).w_fill().gap(10).children(|ui| {
                                ui.field("投稿分区 tid").children(|ui| {
                                    ui.number_input(&mut draft.upload_tid, 1_u32..=99999).w_fill();
                                });
                                ui.field("投稿类型").children(|ui| {
                                    ui.select(&mut draft.upload_copyright, &[(1_u8, "自制"), (2_u8, "转载")]).w_fill();
                                });
                                ui.field("标签（逗号分隔）").children(|ui| {
                                    ui.text_input(&mut draft.upload_tags).w_fill();
                                });
                                ui.field("上传账户").children(|ui| {
                                    widgets::account_select(
                                        ui,
                                        &mut draft.upload_account,
                                        &accounts,
                                        None,
                                    );
                                });
                            });
                            if draft.upload_copyright == 2 {
                                ui.field("转载来源（必填）").children(|ui| {
                                    ui.text_input(&mut draft.upload_source).w_fill();
                                });
                            }
                            if break_merge_minutes > 0 {
                                widgets::hint(
                                    ui,
                                    format!("断播归并已开启（{break_merge_minutes} 分钟）：同一房间断播后再次录制，在上一场已提交、同一规则且同一账户时自动追加为上一稿件的分 P。"),
                                );
                            } else {
                                widgets::hint(ui, "断播归并当前关闭：每次录制完成都创建新投稿。可在“事件与 WebHook”页开启断播归并窗口。");
                            }
                        }
                        RuleActionKind::Notify => {
                            ui.field("通知标题模板").children(|ui| {
                                ui.text_input(&mut draft.notify_title_template).w_fill();
                            });
                            ui.field("通知正文模板").children(|ui| {
                                ui.textarea(&mut draft.notify_body_template).multiline(3).max_rows(6).w_fill();
                            });
                        }
                    }
                    let rule_account_ok = draft.action_kind != RuleActionKind::Upload
                        || accounts.iter().any(|account| {
                            account.id == draft.upload_account && account.is_usable()
                        });
                    if !rule_account_ok {
                        widgets::inline_error(
                            ui,
                            "上传规则需要可用的 B 站账户；请到账户页刷新或重新登录，然后重新选择。",
                        );
                    }
                    let preview = draft.to_rule(app.automation.editing_id.clone().unwrap_or_default());
                    match &preview {
                        Ok(rule) => {
                            let ok = bililiveloom_core::backend::validate_rule(rule);
                            widgets::validation_message(ui, &ok);
                        }
                        Err(err) => widgets::inline_error(ui, err),
                    }
                    ui.separator();
                    let simulation = &mut app.automation.simulation;
                    widgets::section_header(ui, "模拟触发", "使用一条示例事件，预览规则的匹配和计划动作。");
                    ui.select(&mut simulation.stream_ended, &[(false, "录制文件完成"), (true, "直播结束")]).w_fill();
                    ui.text_input(&mut simulation.room).placeholder("直播间号（可选）").w_fill();
                    ui.text_input(&mut simulation.title).placeholder("示例直播标题").w_fill();
                    ui.text_input(&mut simulation.relative_path).placeholder("录制目录内的文件相对路径").w_fill();
                    if ui.button("模拟规则").outline().small()
                        .disabled(preview.is_err() || app.async_rt.is_pending("automation.simulate"))
                        .clicked()
                    {
                        test_rule = preview.ok();
                    }
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").outline().clicked() {
                    cancel = true;
                }
                let rule_account_ok = app.automation.draft.action_kind != RuleActionKind::Upload
                    || accounts.iter().any(|account| {
                        account.id == app.automation.draft.upload_account && account.is_usable()
                    });
                if ui.button("保存规则").icon(IconName::Save).primary().disabled(!rule_account_ok).clicked() {
                    save = true;
                }
            });
        });
    if let Some(rule) = test_rule {
        run_rule_simulation(app, rule);
    }
    if cancel {
        ui.close_dialog("rule.edit");
    }
    if save {
        let editing = app.automation.editing_id.clone().unwrap_or_default();
        match app.automation.draft.to_rule(editing) {
            Ok(rule) => match app.backend.save_rule(rule) {
                Ok(saved) => {
                    app.automation.editing_id = Some(saved.id);
                    app.async_rt.toast("自动化规则已保存", "", ToastTone::Success);
                    ui.close_dialog("rule.edit");
                }
                Err(err) => app.async_rt.toast("保存自动化规则失败", err, ToastTone::Danger),
            },
            Err(err) => app.async_rt.toast("规则还不完整", err, ToastTone::Warning),
        }
    }
}

fn run_rule_simulation(app: &mut DesktopApp, rule: AutomationRule) {
    use bililiveloom_core::automation::{RuleEffect, plan_action, rule_matches};
    let simulation = &app.automation.simulation;
    let room = simulation.room.trim();
    let room_id = if room.is_empty() {
        None
    } else if let Ok(id) = room.parse::<u32>() && id > 0 {
        Some(id)
    } else {
        app.async_rt.toast("模拟输入有误", "请填写大于 0 的直播间号。", ToastTone::Warning);
        return;
    };
    let event_type = if simulation.stream_ended { "StreamEnded" } else { "FileClosed" };
    let path = simulation.relative_path.trim();
    let event = WebhookEvent {
        id: "simulation".into(),
        event_type: event_type.into(),
        raw_type: event_type.into(),
        occurred_at: None,
        received_at: chrono::Utc::now(),
        room_id,
        room_name: String::new(),
        title: simulation.title.trim().into(),
        session_id: None,
        relative_path: (!path.is_empty()).then(|| path.to_owned()),
        records_root: None,
        absolute_path: None,
        file_size: None,
        duration_seconds: None,
        raw: serde_json::Value::Null,
    };
    let settings = app.snapshot.settings.clone();
    app.async_rt.spawn(app.backend.clone(), "automation.simulate", false, None, move |_| {
        bililiveloom_core::backend::validate_rule(&rule)?;
        if !rule_matches(&rule, &event) {
            return Ok(Payload::Text("规则未匹配。请检查启用状态、触发事件、房间号和标题条件。".into()));
        }
        let effect = plan_action(&rule, &event, &settings, std::path::Path::new(&settings.records_dir))?;
        let result = match effect {
            RuleEffect::Task(spec) => {
                validate_spec(&spec)?;
                let output = spec.output_path().filter(|path| !path.is_empty());
                match output {
                    Some(path) => format!("已匹配 · {} · 输出至 {path}", spec.kind().label()),
                    None => format!("已匹配 · {}", spec.kind().label()),
                }
            }
            RuleEffect::Notify { title, body } => format!("已匹配 · 通知预览\n{title}\n{body}"),
        };
        Ok(Payload::Text(result))
    });
}
