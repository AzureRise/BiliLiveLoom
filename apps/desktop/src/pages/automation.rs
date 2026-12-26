use crate::app::{DesktopApp, Page};
use crate::async_rt::ToastTone;
use crate::forms::{AutomationTab, RuleActionKind, RuleDraft};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Style, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    if app.sheet_rule_open {
        app.sheet_rule_open = false;
        ui.open_dialog("rule.edit");
    }
    // Keep selection valid for event details.
    let events = {
        let mut e = app.snapshot.live.events.clone();
        e.sort_by(|a, b| b.received_at.cmp(&a.received_at));
        e
    };
    if app.automation.selected_event.is_none()
        || !events.iter().any(|e| Some(&e.id) == app.automation.selected_event.as_ref())
    {
        app.automation.selected_event = events.first().map(|e| e.id.clone());
    }
    let selected_event = events
        .iter()
        .find(|e| Some(&e.id) == app.automation.selected_event.as_ref())
        .cloned();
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
    let mut open_tasks: Option<String> = None;
    let mut hook_start = false;
    let mut hook_stop = false;
    let mut new_rule = false;
    let mut edit_rule: Option<AutomationRule> = None;
    let mut delete_rule: Option<String> = None;
    let mut toggle_rule: Option<(String, bool)> = None;
    let mut mark_read = false;
    let mut clear_read = false;
    let mut clear_runs = false;
    let mut selected_event_click: Option<String> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "自动化", app.page.subtitle(), |ui| {
            if app.automation.tab == AutomationTab::Rules
                && ui.button("新建规则").icon(IconName::Plus).primary().clicked()
            {
                new_rule = true;
            }
            if ui.button("任务队列").icon(IconName::Layers).outline().clicked() {
                app.tasks.selected_id = None;
                open_tasks = Some(String::new());
            }
        });
        ui.tabs(&mut app.automation.tab, &AutomationTab::ALL);

        match app.automation.tab {
            AutomationTab::Rules => {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let t = ui.theme();
                        widgets::dot(ui, if webhook.running { t.success } else { t.warning }, 8.0);
                        ui.text(if webhook.running { format!("WebHook 正在监听 {} · 已接收 {} 个事件", webhook.address, webhook.received) } else { "WebHook 接收器未监听：真实录播姬事件不会进入规则".into() }).text_sm();
                        ui.spacer();
                        if ui.button("查看事件").ghost().small().clicked() {
                            app.automation.tab = AutomationTab::Events;
                        }
                    });
                    widgets::hint(ui, "规则只由新到的 WebHook 事件触发，不会回扫已有文件；同一条规则对同一个事件只处理一次。可监听文件完成、直播结束或任意事件。");
                });
                if rules.is_empty() {
                    widgets::inset(ui, |ui| {
                        if widgets::empty_block(
                            ui,
                            IconName::Zap,
                            "还没有自动化规则",
                            "例如：录播姬 FileClosed 后，把录播转成 MP4；或者把带 XML 的录播压制后自动投稿。先建立一条“完成后转码”的规则即可开始。",
                            Some("新建规则"),
                        ) {
                            new_rule = true;
                        }
                    });
                } else {
                    for rule in &rules {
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
                                        "" => "任意录播姬事件",
                                        "FileClosed" => "录制文件完成（FileClosed）",
                                        "StreamEnded" => "直播结束（StreamEnded）",
                                        other => other,
                                    };
                                    let room = rule.room_id.map(|r| format!("直播间 {r}")).unwrap_or_else(|| "全部直播间".into());
                                    let title = if rule.title_contains.trim().is_empty() { "任意标题".into() } else { format!("标题含“{}”", rule.title_contains) };
                                    ui.text(format!("触发：{event} · 范围：{room} · {title}")).text_sm().muted();
                                });
                                ui.row().gap(4).children(|ui| {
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
                    widgets::hint(ui, "接收器只在本机监听，自动兼容录播姬新旧事件格式并按事件 ID 去重。启动录播姬时会把地址写入它的 WebHook 设置，同时保留其他工具的端点。");
                    let custom_endpoint = webhook.address.replace("/webhook/biloliverecorder", "/webhook/custom");
                    let blrec_endpoint = webhook.address.replace("/webhook/biloliverecorder", "/webhook/blrec");
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("custom").text_sm().muted();
                        ui.text(custom_endpoint.clone()).text_sm().mono().w_fill().truncate();
                        if ui.button("复制 custom").small().ghost().clicked() { ui.copy_text(&custom_endpoint); }
                    });
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("blrec").text_sm().muted();
                        ui.text(blrec_endpoint.clone()).text_sm().mono().w_fill().truncate();
                        if ui.button("复制 blrec").small().ghost().clicked() { ui.copy_text(&blrec_endpoint); }
                    });
                    widgets::hint(ui, "custom：FileOpening / FileClosed / FileError，filePath、roomId；开始/结束另需 time、title、username。blrec：VideoFileCreatedEvent / VideoFileCompletedEvent，data.path、data.room_id、date；可选 title/uname。");
                    widgets::hint(ui, format!("默认仅接受录制工作目录内文件；外部绝对路径当前{}（设置 → 录制、自动化与投稿 → 允许 custom/blrec 引用外部绝对路径，高风险）。", if app.settings.draft.webhook_allow_external_files { "已允许" } else { "未允许" }));
                });
                if events.is_empty() {
                    widgets::inset(ui, |ui| {
                        widgets::empty_block(ui, IconName::Inbox, "还没有收到事件", "保持接收器运行，然后在录播姬中开始录制或完成一次录制。也可以从外部向上面的 WebHook 地址 POST 一个测试 JSON。", None);
                    });
                } else {
                    ui.row().w_fill().gap(16).items_start().children(|ui| {
                        ui.column().w(390.0).gap(8).children(|ui| {
                            widgets::section_header(ui, "最近事件", &format!("显示最近 {} / {} 条", events.len().min(100), events.len()));
                            for event in events.iter().take(100) {
                                let selected = app.automation.selected_event.as_deref() == Some(event.id.as_str());
                                let _ = widgets::action_card(ui, selected, |ui| {
                                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                                        widgets::badge(ui, event.label(), event_tone(event));
                                        ui.text(&event.room_name).text_sm().muted().w_fill().truncate();
                                        ui.text(widgets::ago(event.received_at)).text_sm().muted();
                                        if ui.button(if selected { "当前" } else { "查看" }).small().ghost().clicked() {
                                            selected_event_click = Some(event.id.clone());
                                        }
                                    });
                                    ui.text(if event.title.trim().is_empty() { "(无标题)" } else { &event.title }).font_medium().truncate();
                                    if let Some(rel) = &event.relative_path {
                                        ui.text(rel).text_sm().muted().truncate();
                                    }
                                });
                            }
                        });
                        ui.column().w_fill().gap(12).children(|ui| {
                            widgets::card(ui, |ui| {
                                match &selected_event {
                                    None => widgets::hint(ui, "选择左侧事件查看详情。"),
                                    Some(ev) => {
                                        ui.row().w_fill().items_start().gap(10).children(|ui| {
                                            ui.column().w_fill().gap(3).children(|ui| {
                                                ui.heading(format!("{} · {}", ev.label(), ev.raw_type));
                                                ui.text(format!("{} · 直播间 {} · {}", ev.room_name, ev.room_id.map(|r| r.to_string()).unwrap_or_else(|| "—".into()), widgets::full_time(ev.received_at))).text_sm().muted();
                                            });
                                            if ui.button("复制原始 JSON").icon(IconName::Copy).outline().small().clicked() {
                                                if let Ok(text) = serde_json::to_string_pretty(&ev.raw) {
                                                    ui.copy_text(text);
                                                }
                                            }
                                        });
                                        if let Some(rel) = &ev.relative_path {
                                            widgets::summary_row(ui, "相对路径", rel);
                                        }
                                        if let Some(size) = ev.file_size {
                                            widgets::summary_row(ui, "文件大小", human_size(size));
                                        }
                                        if let Some(dur) = ev.duration_seconds {
                                            widgets::summary_row(ui, "媒体时长", human_duration(dur));
                                        }
                                        if let Some(session) = &ev.session_id {
                                            widgets::summary_row(ui, "SessionId", session);
                                        }
                                        ui.separator();
                                        let raw_text = serde_json::to_string_pretty(&ev.raw).unwrap_or_default();
                                        let lines: Vec<String> = raw_text.lines().take(220).map(|l| l.chars().take(500).collect()).collect();
                                        ui.container(Style::column().w_fill().h(300.0).p(12).bg(ui.theme().muted).rounded(ui.theme().radius)).children(|ui| {
                                            ui.scroll().fill().children(|ui| {
                                                ui.column().w_fill().gap(2).children(|ui| {
                                                    for line in &lines {
                                                        ui.text(line.clone()).text_sm().mono();
                                                    }
                                                });
                                            });
                                        });
                                    }
                                }
                            });
                        });
                    });
                }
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
                                    });
                                    ui.text(&run.message).text_sm().muted().w_fill();
                                });
                                if let Some(task_id) = &run.task_id {
                                    if ui.button("打开任务").icon(IconName::ArrowRight).outline().small().clicked() {
                                        open_tasks = Some(task_id.clone());
                                    }
                                }
                            });
                        });
                    }
                }
            }
            AutomationTab::Inbox => {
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

    if let Some(id) = selected_event_click {
        app.automation.selected_event = Some(id);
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
        ui.open_dialog("rule.edit");
    }
    if new_rule {
        app.automation.draft = RuleDraft::new(&app.snapshot.settings);
        app.automation.editing_id = None;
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
    if mark_read { app.backend.mark_notifications_read(); }
    if clear_read { app.backend.clear_read_notifications(); }
    if clear_runs { app.backend.clear_automation_runs(); }
    if let Some(id) = open_tasks {
        if !id.is_empty() {
            app.tasks.selected_id = Some(id);
        }
        app.navigate(Page::Tasks);
    }

    rule_sheet(app, ui);
}

fn event_tone(event: &WebhookEvent) -> widgets::Tone {
    match event.event_type.as_str() {
        "FileClosed" | "FileOpening" | "SessionStarted" => widgets::Tone::Success,
        "StreamEnded" | "SessionEnded" => widgets::Tone::Neutral,
        _ if event.event_type.contains("fail") || event.event_type.contains("stall") => widgets::Tone::Danger,
        _ => widgets::Tone::Accent,
    }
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
    let mut save = false;
    let mut cancel = false;
    ui.sheet("rule.edit")
        .title(title)
        .description("规则只响应录播姬 WebHook；不会扫描已存在的文件。")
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
                            (String::new(), "任意录播姬事件（谨慎使用）"),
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
                            widgets::hint(ui, "录制文件完成后，转码为 H.264/AAC MP4，输出到已配置的输出目录，文件名加“-转码”并自动避重。");
                            widgets::encode_fields(ui, &mut draft.encode, true);
                        }
                        RuleActionKind::Burn => {
                            widgets::hint(ui, "自动查找与录制文件同名的 XML / ASS / SSA / SRT 弹幕或字幕；XML 使用默认弹幕样式。找不到字幕时规则运行记录会明确失败。");
                            if draft.burn_encode.encoder.is_copy() {
                                draft.burn_encode = EncodeOptions::default();
                            }
                            widgets::encode_fields(ui, &mut draft.burn_encode, false);
                        }
                        RuleActionKind::Sync => {
                            widgets::hint(ui, "把录制文件所在的整个目录增量同步到目标；目标里已有的额外文件不会被删除。");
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
                            widgets::hint(ui, "自动投稿使用 biliup，需要可用的登录凭据。标题模板变量：单花括号取事件字段 {title}/{room_id}/{room_name}/{file}/{file_name}/{stem}/{relative_path}/{time}（当前 UTC RFC3339）；兼容上游双花括号 {{title}}、{{user}}=主播名、{{roomId}}、{{filename}}，以及事件发生时间的本地日期 {{now}}=YYYY.MM.DD、{{yyyy}}/{{MM}}/{{dd}}/{{HH}}/{{mm}}/{{ss}}。未知变量原样保留；标题超过 80 字截断，空则回退事件标题。");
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
                                ui.field("biliup 账号（留空 = 默认）").children(|ui| {
                                    ui.text_input(&mut draft.upload_account).w_fill();
                                });
                            });
                            if draft.upload_copyright == 2 {
                                ui.field("转载来源（必填）").children(|ui| {
                                    ui.text_input(&mut draft.upload_source).w_fill();
                                });
                            }
                        }
                        RuleActionKind::Notify => {
                            widgets::hint(ui, "通知会写入应用内收件箱，并发送给设置→通知渠道里所有启用的渠道（Telegram、Server 酱、ntfy、企业微信、钉钉、Bark、邮件 SMTP、通用 WebHook），以及旧版出站 WebHook（如已填写）。此动作不受“任务结束时发送”开关影响；失败会在运行记录里注明。支持 {title}、{room_name}、{file_name} 等占位符。");
                            ui.field("通知标题模板").children(|ui| {
                                ui.text_input(&mut draft.notify_title_template).w_fill();
                            });
                            ui.field("通知正文模板").children(|ui| {
                                ui.textarea(&mut draft.notify_body_template).multiline(3).max_rows(6).w_fill();
                            });
                        }
                    }
                    let preview = draft.to_rule(app.automation.editing_id.clone().unwrap_or_default());
                    match &preview {
                        Ok(rule) => {
                            let ok = bililiveloom_core::backend::validate_rule(rule);
                            widgets::validation_message(ui, &ok);
                        }
                        Err(err) => widgets::inline_error(ui, err),
                    }
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").outline().clicked() {
                    cancel = true;
                }
                if ui.button("保存规则").icon(IconName::Save).primary().clicked() {
                    save = true;
                }
            });
        });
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
