pub(crate) mod save;
mod preferences;
mod recorder;
pub(crate) use preferences::QueueTotalEditor;

use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::forms::SettingsTab;
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Style, Ui};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotificationGroup {
    Recording,
    Tasks,
    Channels,
}

impl NotificationGroup {
    const ALL: [Self; 3] = [Self::Recording, Self::Tasks, Self::Channels];

    fn label(self) -> &'static str {
        match self {
            Self::Recording => "录制与磁盘",
            Self::Tasks => "任务与模板",
            Self::Channels => "发送渠道",
        }
    }

    fn matches(self, query: &str) -> bool {
        let terms = match self {
            Self::Recording => "磁盘空间提醒 硬盘 剩余空间 阈值 通知 录制通知 开播 开始录制 录制开始 录制文件完成",
            Self::Tasks => "通知模板 任务模板 变量 标题模板 任务通知标题模板 任务通知正文模板 任务通知 成功 失败 取消",
            Self::Channels => "通知渠道 邮件 webhook 成员 发送 测试 telegram ntfy bark 钉钉 企业微信",
        };
        self.label().contains(query) || terms.contains(query)
    }
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    app.settings.save.editing = None;
    let previous_tab = (app.settings.tab, app.settings.recorder_tab);
    let busy = app.settings.save.has_changes();
    let probe_pending = app.async_rt.is_pending("settings.probe");
    let mut probe = false;
    let mut test_notify = false;
    let mut webhook_toggle = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "设置", "", |ui| {
            ui.text(app.settings.save.status()).text_sm().muted();
        });
        app.settings_feedback(ui);
        ui.row().w_fill().gap(20).items_start().children(|ui| {
            ui.column().w(156.0).gap(5).children(|ui| {
                ui.text_input(&mut app.settings_search).w_fill().placeholder("搜索设置").clearable();
                let query = app.settings_search.trim().to_lowercase();
                let mut matched = false;
                if !query.is_empty() {
                    for group in NotificationGroup::ALL {
                        if !group.matches(&query) { continue; }
                        matched = true;
                        if ui.button(group.label()).w_fill().ghost().clicked() {
                            app.settings.tab = SettingsTab::Notifications;
                            app.settings.notify_tasks_open = group == NotificationGroup::Tasks;
                            app.settings.notify_channels_open = group == NotificationGroup::Channels;
                            app.settings_search.clear();
                        }
                    }
                    for (label, terms, tab) in [
                        ("队列总并发", "并发 性能 队列", SettingsTab::Performance),
                        ("复制脱敏环境诊断", "诊断 环境 脱敏", SettingsTab::Backup),
                    ] {
                        if (label.contains(&query) || terms.contains(&query)) && ui.button(label).w_fill().ghost().clicked() {
                            app.settings.tab = tab;
                            app.settings_search.clear();
                            if tab == SettingsTab::Backup {
                                app.settings_search = label.to_owned();
                            }
                        }
                        matched |= label.contains(&query) || terms.contains(&query);
                    }
                    for (index, label, terms) in [
                        (0, "录制 · 基础设置", "目录 保存文件夹 文件命名 封面 默认引擎 分段 时长 大小 输出容器 重试 监控时段 关键词 过滤 仅音频 间隔 并发 等待"),
                        (0, "录制 · 弹幕", "录制弹幕 普通弹幕 弹幕录制 采集 礼物 聊天 醒目留言 superchat 舰长 提督 总督 原始消息 时间戳 房间变化 房间标题 分区变化"),
                        (1, "录制 · B站", "b站 哔哩哔哩 bilibili 画质 原画 流格式 流编码 直播录制账户 账号 匿名 自定义host cdn 检查间隔 并发 等待"),
                    ] {
                        if !terms.contains(&query) { continue; }
                        matched = true;
                        if ui.button(label).w_fill().ghost().clicked() {
                            app.settings.tab = SettingsTab::Recorder;
                            app.settings.recorder_tab = index;
                            if label == "录制 · 弹幕" {
                                app.settings_search = "弹幕".into();
                            } else {
                                app.settings_search.clear();
                            }
                        }
                    }
                }
                for (tab, label, icon, keywords) in [
                    (SettingsTab::General, "常规", IconName::Settings, "启动 后台 托盘 文件目录"),
                    (SettingsTab::Appearance, "个性化", IconName::Palette, "外观 主题 颜色 字号 字体 密度 封面 卡片 对比度 动效"),
                    (SettingsTab::Performance, "性能", IconName::Zap, "并发 任务 队列 压制 编码 上传 下载 同步 上限"),
                    (SettingsTab::Recorder, "直播录制", IconName::Video, "基础设置 录制目录 检查"),
                    (SettingsTab::Tools, "工具与引擎", IconName::FileBinary, "二进制 ffmpeg ffprobe danmakufactory mesio biliup 录播姬"),
                    (SettingsTab::Webhook, "Webhook", IconName::Zap, "接收端口 自动启动 黑名单"),
                    (SettingsTab::Notifications, "通知", IconName::Bell, "消息 订阅 提醒"),
                    (SettingsTab::Backup, "数据与恢复", IconName::Download, "配置 导入 导出 诊断 应用回收站 还原"),
                ] {
                    if !label.contains(&query) && !keywords.to_lowercase().contains(&query) {
                        continue;
                    }
                    matched = true;
                    if settings_nav_item(ui, icon, label, app.settings.tab == tab) {
                        app.settings.tab = tab;
                    }
                }
                if !matched {
                    widgets::hint(ui, "没有匹配的分类");
                }
            });
            ui.column().w_fill().gap(16).children(|ui| {
        show_focused_setting(app, ui);
        match app.settings.tab {
            SettingsTab::General => {
                ui.column().w_fill().gap(10).children(|ui| {
                    ui.text("常规").text_size(17.0).font_semibold();
                    let mut enabled = app.settings.autostart_enabled;
                    let mut silent = app.settings.draft.autostart_silent;
                    switch_row(ui, IconName::Power, "开机自动启动", &mut enabled);
                    switch_row(ui, IconName::Power, "静默自启", &mut silent);
                    let changed_enabled = enabled != app.settings.autostart_enabled;
                    app.settings.draft.autostart_silent = silent;
                    if changed_enabled {
                        match bililiveloom_core::autostart::set_enabled_with_silent(enabled, silent) {
                            Ok(()) => {
                                app.settings.autostart_enabled = enabled;
                                app.settings.autostart_notice = None;
                            }
                            Err(err) => {
                                app.settings.autostart_notice = Some(format!("操作失败：{err}"));
                                app.settings.autostart_enabled = bililiveloom_core::autostart::enabled();
                            }
                        }
                    }
                    argus_row(ui, IconName::Monitor, "关闭主窗口时", "", |ui| {
                        ui.select(&mut app.settings.draft.close_behavior, &bililiveloom_core::models::CloseBehavior::ALL).w(300);
                    });
                    argus_row(ui, IconName::Monitor, "最小化时", "", |ui| {
                        ui.select(&mut app.settings.draft.minimize_behavior, &bililiveloom_core::models::MinimizeBehavior::ALL).w(240);
                    });
                    argus_row(ui, IconName::Folder, "成片输出目录", "", |ui| {
                        ui.container(Style::row().w(360.0)).children(|ui| {
                            if widgets::path_editor(ui, &mut app.settings.draft.output_dir, "选择默认输出目录", "settings.output_dir", FileDialog::open_folder().title("选择默认输出目录"), "选择输出目录") {
                                app.settings.save.editing = Some("output_dir".into());
                            }
                        });
                    });
                    argus_row(ui, IconName::Folder, "下载保存目录", "", |ui| {
                        ui.container(Style::row().w(360.0)).children(|ui| {
                            if widgets::path_editor(ui, &mut app.settings.draft.downloads_dir, "选择下载保存目录", "settings.downloads_dir", FileDialog::open_folder().title("选择下载目录"), "选择下载目录") {
                                app.settings.save.editing = Some("downloads_dir".into());
                            }
                        });
                    });
                    if let Some(notice) = app.settings.autostart_notice.clone() {
                        if notice.starts_with("操作失败") {
                            widgets::inline_error(ui, &notice);
                        } else {
                            widgets::hint(ui, &notice);
                        }
                    }
                });
            }
            SettingsTab::Appearance => preferences::appearance(&mut app.settings.draft, ui),
            SettingsTab::Performance => preferences::performance(app, ui),
            SettingsTab::Recorder => recorder::show(app, ui),
            SettingsTab::Tools => {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let tools = &app.snapshot.tools;
                        let available = tools.tools.iter().filter(|t| t.available).count();
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.heading("工具与引擎");
                            ui.text(format!("{available} / {} 个引擎可启动 · 当前探测时间 {}", tools.tools.len(), tools.probed_at.map(widgets::full_time).unwrap_or_else(|| "未探测".into()))).text_sm().muted();
                        });
                        if ui.button(if probe_pending { "探测中…" } else { "重新探测" }).icon(IconName::Refresh).outline().disabled(probe_pending).clicked() {
                            probe = true;
                        }
                    });
                    if !app.snapshot.tools.ffmpeg_encoders.is_empty() {
                        ui.collapsible("FFmpeg 编码器与滤镜").children(|ui| {
                            ui.text(app.snapshot.tools.ffmpeg_encoders.join(" · ")).text_sm().muted().w_fill();
                        });
                    }
                });
                let tool_keys = [
                    ("ffmpeg", "FFmpeg", "settings.ffmpeg"),
                    ("ffprobe", "FFprobe", "settings.ffprobe"),
                    ("danmaku", "DanmakuFactory", "settings.danmaku"),
                    ("mesio", "mesio CLI 0.9.x（实验性）", "settings.mesio"),
                    ("bililive_engine", "内嵌录播姬引擎", "settings.bililive_engine"),
                    ("biliup", "biliup CLI", "settings.biliup"),
                ];
                let filter = app.settings_search.trim().to_lowercase();
                let filter_tools = !filter.is_empty() && tool_keys.iter()
                    .any(|(_, label, _)| label.to_lowercase().contains(&filter));
                for (key, label, dialog_key) in tool_keys {
                    if filter_tools && !label.to_lowercase().contains(&filter) {
                        continue;
                    }
                    let info = app.snapshot.tools.get(key).cloned().unwrap_or_default();
                    let embedded = key == "bililive_engine";
                    widgets::card(ui, |ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(label).font_medium();
                            widgets::badge(ui, if info.available { "可用" } else { "缺失" }, if info.available { widgets::Tone::Success } else { widgets::Tone::Warning });
                            if !info.version.is_empty() {
                                ui.text(info.version.clone()).text_sm().muted().truncate();
                            }
                        });
                        if embedded {
                            // The embedded engine directory is resolved by
                            // packaging/dev tooling (or the CI/dev env override),
                            // not edited here: show the actual resolution
                            // read-only instead of a file-replacement picker.
                            if info.available {
                                ui.text(format!("当前使用：{}", info.path)).text_sm().mono().muted().w_fill().truncate();
                            } else {
                                widgets::inline_error(ui, &format!("{}：{}", label, info.detail));
                            }
                        } else {
                            let draft_path = match key {
                                "ffmpeg" => &mut app.settings.draft.ffmpeg_path,
                                "ffprobe" => &mut app.settings.draft.ffprobe_path,
                                "danmaku" => &mut app.settings.draft.danmaku_factory_path,
                                "mesio" => &mut app.settings.draft.mesio_path,
                                _ => &mut app.settings.draft.biliup_path,
                            };
                            if widgets::path_editor(
                                ui,
                                draft_path,
                                "留空自动查找",
                                dialog_key,
                                FileDialog::open_file().title(format!("选择 {label}")).filter("可执行文件", &["exe"]),
                                "选择可执行文件",
                            ) {
                                app.settings.save.editing = Some(if key == "danmaku" {
                                    "danmaku_factory_path".to_owned()
                                } else { format!("{key}_path") });
                            }
                            if !info.available {
                                widgets::inline_error(ui, &format!("{}：{}", label, info.detail));
                            } else if !info.path.is_empty() {
                                ui.text(format!("当前使用：{}", info.path)).text_sm().mono().muted().w_fill().truncate();
                            }
                        }
                    });
                }
            }
            SettingsTab::Webhook => {
                let webhook = &app.snapshot.webhook;
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "接收状态", "");
                    widgets::summary_row(ui, "状态", if webhook.running { "正在接收" } else { "已停止" });
                    if !webhook.address.is_empty() {
                        widgets::summary_row(ui, "接收地址", &webhook.address);
                    }
                    if ui.button(if webhook.running { "停止接收器" } else { "启动接收器" }).outline().clicked() {
                        webhook_toggle = Some(!webhook.running);
                    }
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "WebHook 设置", "");
                    ui.grid(260.0).w_fill().gap(12).children(|ui| {
                        ui.field("接收端口").children(|ui| {
                            let r = ui.number_input(&mut app.settings.draft.webhook_port, 1024_u16..=65535).w_fill().response();
                            if r.focused() && !r.submitted() { app.settings.save.editing = Some("webhook_port".into()); }
                        });
                        ui.field("黑名单（直播间号，逗号分隔）").children(|ui| {
                            ui.text_input(&mut app.settings.draft.webhook_blacklist).w_fill().placeholder("* 忽略全部事件");
                        });
                    });
                });
                switch_row(ui, IconName::Power, "随应用启动接收器", &mut app.settings.draft.auto_start_webhook);
                if ui.button("打开通知设置").outline().small().clicked() {
                    app.settings.tab = SettingsTab::Notifications;
                    app.settings.notify_channels_open = true;
                    app.settings_search.clear();
                }
            }
            SettingsTab::Notifications => {
                notification_settings(app, ui, &mut test_notify);
            }
            SettingsTab::Backup => {
                super::recovery::show(app, ui);
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "设置备份与恢复", "");
                    widgets::hint(ui, "备份不含通知渠道和登录凭据。导入前可预览变更。");
                    ui.flow().gap(8).children(|ui| {
                        if ui.button("导出设置备份…").icon(IconName::Download).outline().disabled(busy).clicked() {
                            ui.show_file_dialog(
                                "settings.backup_export",
                                FileDialog::save_file().title("导出设置备份").file_name("bili-live-tools-settings.json").filter("JSON 备份", &["json"]),
                            );
                        }
                        if ui.button("导入设置备份…").icon(IconName::Upload).outline().disabled(busy).clicked() {
                            ui.show_file_dialog(
                                "settings.backup_import",
                                FileDialog::open_file().title("导入设置备份").filter("JSON 备份", &["json"]),
                            );
                        }
                    });
                    if app.settings.save.import.is_some() {
                        ui.alert(app.settings.backup_message.clone()).title("导入预览").warning();
                        ui.row().gap(8).children(|ui| {
                            if ui.button("应用备份").primary().disabled(busy).clicked() {
                                app.apply_import();
                            }
                            if ui.button("取消").ghost().clicked() {
                                app.settings.save.import = None;
                                app.settings.backup_message.clear();
                            }
                        });
                    } else if !app.settings.backup_message.is_empty() {
                        ui.alert(app.settings.backup_message.clone()).title("备份状态").success();
                    }
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "本机数据", "");
                    if ui.button("复制脱敏环境诊断").icon(IconName::Copy).outline().small().clicked() {
                        ui.copy_text(environment_diagnostics(&app.snapshot));
                    }
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(app.snapshot.data_dir.clone()).text_sm().mono().w_fill();
                        if ui.button("打开数据目录").icon(IconName::FolderOpen).outline().small().clicked() {
                            let _ = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&app.snapshot.data_dir));
                        }
                        if ui.button("复制路径").icon(IconName::Copy).ghost().small().clicked() {
                            ui.copy_text(app.snapshot.data_dir.clone());
                        }
                    });
                });
            }
        }
            });
        });

    });

    if let Some(enable) = webhook_toggle {
        if enable {
            match app.backend.start_webhook() {
                Ok(_) => app.async_rt.toast("Webhook 接收器已启动", "", ToastTone::Success),
                Err(error) => app.async_rt.toast("无法启动 Webhook 接收器", error, ToastTone::Danger),
            }
        } else {
            app.backend.stop_webhook();
            app.async_rt.toast("Webhook 接收器已停止", "", ToastTone::Info);
        }
    }
    if probe {
        app.async_rt.spawn(app.backend.clone(), "settings.probe", false, Some("工具探测完成"), |b| {
            b.refresh_tools();
            Ok(Payload::None)
        });
    }
    if test_notify {
        let legacy = app.settings.draft.notify_webhook_url.clone();
        let channels = app.settings.draft.notification_channels.clone();
        app.async_rt.spawn(app.backend.clone(), "settings.notify_test", false, None, move |b| {
            b.test_notifications(&legacy, &channels).map(|count| Payload::Text(count.to_string()))
        });
    }
    if previous_tab != (app.settings.tab, app.settings.recorder_tab) {
        app.pump_settings(true);
    }
}

fn display_host(url: &str) -> String {
    let trimmed = url.trim();
    match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{host}")
        }
        None => String::new(),
    }
}

fn channel_summary(channel: &NotificationChannel) -> String {
    match channel.kind {
        NotificationChannelKind::Webhook => format!("JSON POST → {}", display_host(&channel.url)),
        NotificationChannelKind::Telegram => format!("Chat ID {}", channel.target),
        NotificationChannelKind::ServerChan => "SendKey 已填写".into(),
        NotificationChannelKind::Ntfy => format!("{} · topic {}", display_host(&channel.url), channel.target),
        NotificationChannelKind::Wecom => format!("群机器人 → {}", display_host(&channel.url)),
        NotificationChannelKind::Dingtalk => format!("钉钉机器人 → {}{}", display_host(&channel.url), if channel.token.trim().is_empty() { "" } else { " · 已配置加签" }),
        NotificationChannelKind::Bark => format!("Bark → {}", if channel.url.trim().is_empty() { "https://api.day.app".into() } else { display_host(&channel.url) }),
        NotificationChannelKind::Email => format!("SMTP {} → {}", display_host(&channel.url), channel.target),
    }
}

fn notify_url_label(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Webhook => "Webhook 地址（必填）",
        NotificationChannelKind::Telegram => "API 地址（可留空使用官方地址）",
        NotificationChannelKind::ServerChan => "发送地址（可留空使用 Server 酱官方地址）",
        NotificationChannelKind::Ntfy => "服务器地址（必填）",
        NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk => "群机器人 Webhook 地址（必填）",
        NotificationChannelKind::Bark => "Bark 服务器地址（可留空使用官方地址）",
        NotificationChannelKind::Email => "SMTP 服务器（必填；smtps://隐式 TLS 或 smtp://STARTTLS）",
    }
}

fn notify_url_placeholder(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Webhook => "https://example.com/hooks/blt",
        NotificationChannelKind::Telegram => "留空使用官方 https://api.telegram.org",
        NotificationChannelKind::ServerChan => "留空使用官方地址；也可填写含 {token} 的自建地址",
        NotificationChannelKind::Ntfy => "https://ntfy.sh",
        NotificationChannelKind::Wecom => "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=…",
        NotificationChannelKind::Dingtalk => "https://oapi.dingtalk.com/robot/send?access_token=…",
        NotificationChannelKind::Bark => "留空使用官方 https://api.day.app",
        NotificationChannelKind::Email => "smtps://smtp.qq.com:465 或 smtp://smtp.example.com:587",
    }
}

fn notify_token_label(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Webhook => "密钥 / Token（通常不需要）",
        NotificationChannelKind::Telegram => "Bot Token（必填）",
        NotificationChannelKind::ServerChan => "SendKey（必填）",
        NotificationChannelKind::Ntfy => "访问 Token（可留空）",
        NotificationChannelKind::Wecom => "密钥 / Token（不需要，key 在地址里）",
        NotificationChannelKind::Dingtalk => "加签密钥（可选，SEC…；白名单机器人留空）",
        NotificationChannelKind::Bark => "设备 key（必填）",
        NotificationChannelKind::Email => "SMTP 密码 / 授权码（必填）",
    }
}

fn notify_token_placeholder(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Telegram => "例如：123456:ABC-DEF…",
        NotificationChannelKind::ServerChan => "例如：SCTxxxxx…",
        NotificationChannelKind::Ntfy => "可留空；需要鉴权时填写",
        NotificationChannelKind::Bark => "例如：AbCdEf123456",
        NotificationChannelKind::Dingtalk => "可选：SECxxxx…；仅“加签”安全设置机器人填写",
        NotificationChannelKind::Email => "QQ/163 邮箱通常填写授权码，而非登录密码",
        _ => "",
    }
}

fn notify_target_label(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Telegram => "Chat ID（必填）",
        NotificationChannelKind::Ntfy => "Topic（必填）",
        NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk => "提醒成员手机号（可选，逗号分隔）",
        NotificationChannelKind::Email => "收件邮箱（必填，多个用逗号分隔，最多 16 个）",
        _ => "目标 / Chat ID / Topic",
    }
}

fn show_focused_setting(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    if app.settings.tab == SettingsTab::Backup && app.settings_search == "复制脱敏环境诊断"
        && ui.button("复制脱敏环境诊断").icon(IconName::Copy).outline().clicked()
    {
        ui.copy_text(environment_diagnostics(&app.snapshot));
    }
}

fn environment_diagnostics(snapshot: &AppSnapshot) -> String {
    let tools = snapshot.tools.tools.iter().map(|tool| {
        serde_json::json!({"key": tool.key, "available": tool.available})
    }).collect::<Vec<_>>();
    serde_json::json!({
        "schema": "bililiveloom/environment",
        "version": env!("CARGO_PKG_VERSION"),
        "platform": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "tools": tools,
        "encoders_detected": snapshot.tools.ffmpeg_encoders.len(),
        "tasks": {
            "queued": snapshot.stats.queued,
            "running": snapshot.stats.running,
            "failed": snapshot.stats.failed,
        },
        "recorder_running": snapshot.recorder.running
    }).to_string()
}

fn notification_settings(app: &mut DesktopApp, ui: &mut Ui<'_>, test_notify: &mut bool) {
    let checked = app.recording_space_checked();
    let current = app.settings.draft.records_dir == app.snapshot.settings.records_dir;
    ui.column().w_fill().gap(10).children(|ui| {
        let draft = &mut app.settings.draft;
        ui.text(NotificationGroup::Recording.label()).text_size(17.0).font_semibold();
        switch_row(ui, IconName::Bell, "直播间开播", &mut draft.notify_live_start);
        switch_row(ui, IconName::Video, "开始录制", &mut draft.recorder_notify_start);
        switch_row(ui, IconName::Video, "录制文件完成", &mut draft.recorder_notify_end);

        let threshold = &mut draft.recording_space_threshold_gib;
        let mut enabled = *threshold > 0;
        if switch_row(ui, IconName::HardDrive, "磁盘空间提醒", &mut enabled) {
            if enabled {
                *threshold = app.settings.last_space_threshold_gib;
            } else {
                app.settings.last_space_threshold_gib = *threshold;
                *threshold = 0;
            }
        }
        if enabled {
            argus_row(ui, IconName::HardDrive, "剩余空间低于", "", |ui| {
                if current && checked {
                    if let Some(bytes) = app.recording_space {
                        ui.text(format!("当前可用 {}", human_size(bytes))).text_sm().muted();
                    }
                } else {
                    ui.text(if current { "查询中…" } else { "目录尚未保存" }).text_sm().muted();
                }
                ui.number_input(threshold, 1_u32..=1_048_576).aria_label("磁盘空间阈值 GiB").w(140);
                ui.text("GiB").text_sm().muted();
            });
            if current && checked {
                match app.recording_space {
                    Some(bytes) if bytes < u64::from(*threshold) << 30 => {
                        widgets::inline_error(ui, "空间不足，已暂停新开录");
                    }
                    None => widgets::inline_error(ui, "无法查询可用空间，已暂停新开录"),
                    _ => {}
                }
            }
        }
    });

    switch_row(ui, IconName::Bell, "订阅发现新稿", &mut app.settings.draft.notify_subscription_new);
    ui.collapsible(NotificationGroup::Tasks.label()).open(&mut app.settings.notify_tasks_open).children(|ui| {
        task_notifications(&mut app.settings.draft, ui);
    });
    let mut open = app.settings.notify_channels_open;
    ui.collapsible(NotificationGroup::Channels.label()).open(&mut open).children(|ui| {
        notification_channels(app, ui, test_notify);
    });
    app.settings.notify_channels_open = open;
}

fn task_notifications(draft: &mut Settings, ui: &mut Ui<'_>) {
    ui.column().w_fill().gap(10).children(|ui| {
        switch_row(ui, IconName::Bell, "任务结束", &mut draft.notify_task_finished);
        if draft.notify_task_finished {
            switch_row(ui, IconName::Bell, "任务成功", &mut draft.notify_task_success);
            switch_row(ui, IconName::Bell, "任务失败", &mut draft.notify_task_failure);
            switch_row(ui, IconName::Bell, "任务取消", &mut draft.notify_task_cancelled);
            ui.column().w_fill().gap(6).children(|ui| {
                let selected_kinds = draft.notify_task_kinds.len();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(format!("任务类型（{selected_kinds}/{}）", TaskKind::ALL.len())).text_sm().muted().w_fill();
                    if ui.button("全选").small().ghost().clicked() {
                        draft.notify_task_kinds = TaskKind::ALL.to_vec();
                    }
                    if ui.button("清空").small().ghost().clicked() {
                        draft.notify_task_kinds.clear();
                    }
                });
                ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    for kind in TaskKind::ALL {
                        let on = draft.notify_task_kinds.contains(&kind);
                        let button = ui.button(if on { format!("✓ {}", kind.label()) } else { kind.label().to_string() }).small();
                        let button = if on { button.primary() } else { button.outline() };
                        let button = button.aria_label(format!("任务类型：{}（{}）", kind.label(), if on { "已选" } else { "未选" }));
                        if button.clicked() {
                            let kinds = &mut draft.notify_task_kinds;
                            if let Some(pos) = kinds.iter().position(|k| *k == kind) {
                                kinds.remove(pos);
                            } else {
                                kinds.push(kind);
                            }
                        }
                    }
                });
            });
            if draft.notify_task_kinds.is_empty() {
                widgets::hint(ui, "未选择任务类型，不会发送任务通知。");
            } else if !draft.notify_task_success && !draft.notify_task_failure && !draft.notify_task_cancelled {
                widgets::hint(ui, "未选择任务结果，不会发送任务通知。");
            }
        }
        widgets::card(ui, |ui| {
            ui.field("任务通知标题模板").children(|ui| {
                ui.text_input(&mut draft.notify_task_title_template).w_fill()
                    .placeholder("留空使用任务结果").max_length(100);
            });
            ui.field("任务通知正文模板").children(|ui| {
                ui.textarea(&mut draft.notify_task_body_template).w_fill().multiline(2)
                    .placeholder("留空使用任务标题与错误摘要");
            });
            let vars = bililiveloom_core::notifications::TASK_TEMPLATE_VARIABLES;
            let meanings = ["任务结果", "任务标题", "任务类型", "任务编号", "失败时的错误摘要"];
            widgets::template_variables(ui, vars.iter().copied().zip(meanings));
            if !draft.notify_task_title_template.is_empty() || !draft.notify_task_body_template.is_empty() {
                let values = ["任务完成", "直播回放", "转码", "示例任务", ""];
                let render = bililiveloom_core::notifications::render_task_template;
                ui.text(render(&draft.notify_task_title_template, values)).text_sm().muted();
                ui.text(render(&draft.notify_task_body_template, values)).text_sm().muted();
            }
        });
    });
}

fn notification_channels(app: &mut DesktopApp, ui: &mut Ui<'_>, test_notify: &mut bool) {
    let pending = app.async_rt.is_pending("settings.notify_test");
    let mut remove = None;
    for (i, channel) in app.settings.draft.notification_channels.iter_mut().enumerate() {
        let title = format!("{} · {}", channel.kind.label(), channel.name);
        switch_row(ui, IconName::Send, &title, &mut channel.enabled);
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text(channel_summary(channel)).text_sm().muted().w_fill().truncate();
            if ui.button("移除渠道").icon(IconName::Trash).ghost().small()
                .aria_label(format!("移除通知渠道：{}", channel.name)).clicked()
            {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        app.settings.draft.notification_channels.remove(i);
    }
    widgets::card(ui, |ui| {
        ui.grid(240.0).w_fill().gap(10).children(|ui| {
            ui.field("渠道类型").children(|ui| {
                if ui.select(&mut app.settings.notify_new_kind, &NotificationChannelKind::ALL).w_fill().changed() {
                    // URL, tokens and recipient IDs belong to the previous kind.
                    // Never carry an old Bot Token into an SMTP password or an
                    // old Chat ID into email recipients.
                    app.settings.notify_new_url.clear();
                    app.settings.notify_new_token.clear();
                    app.settings.notify_new_target.clear();
                    app.settings.notify_new_username.clear();
                }
            });
            ui.field("显示名称（必填）").children(|ui| {
                ui.text_input(&mut app.settings.notify_new_name).w_fill();
            });
        });
        let kind = app.settings.notify_new_kind;
        let uses_token = matches!(kind, NotificationChannelKind::Telegram | NotificationChannelKind::ServerChan | NotificationChannelKind::Ntfy | NotificationChannelKind::Bark | NotificationChannelKind::Dingtalk | NotificationChannelKind::Email);
        let uses_target = matches!(kind, NotificationChannelKind::Telegram | NotificationChannelKind::Ntfy | NotificationChannelKind::Email | NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk);
        if !uses_token {
            app.settings.notify_new_token.clear();
        }
        if !uses_target {
            app.settings.notify_new_target.clear();
        }
        if kind != NotificationChannelKind::Email {
            app.settings.notify_new_username.clear();
        }
        ui.field(notify_url_label(kind)).children(|ui| {
            ui.text_input(&mut app.settings.notify_new_url).w_fill().placeholder(notify_url_placeholder(kind));
        });
        if kind == NotificationChannelKind::Email {
            ui.field("发件邮箱 / SMTP 用户名（必填，需为邮箱地址并作为 From）").children(|ui| {
                ui.text_input(&mut app.settings.notify_new_username).w_fill().placeholder("例如：alerts@example.com");
            });
        }
        if uses_token || uses_target {
            ui.grid(240.0).w_fill().gap(10).children(|ui| {
                if uses_token {
                    ui.field(notify_token_label(kind)).children(|ui| {
                        ui.text_input(&mut app.settings.notify_new_token).password().w_fill().placeholder(notify_token_placeholder(kind));
                    });
                }
                if uses_target {
                    ui.field(notify_target_label(kind)).children(|ui| {
                    ui.text_input(&mut app.settings.notify_new_target).w_fill().placeholder(if matches!(kind, NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk) { "例如 13800000000,13900000000" } else if kind == NotificationChannelKind::Telegram { "例如：123456789" } else if kind == NotificationChannelKind::Email { "例如：you@example.com, friend@example.com" } else { "例如：blt-alerts" });
                    });
                }
            });
        }
        let mut candidate = NotificationChannel::create(
            app.settings.notify_new_kind,
            &app.settings.notify_new_name,
            &app.settings.notify_new_url,
            &app.settings.notify_new_token,
            &app.settings.notify_new_target,
        );
        candidate.username = if kind == NotificationChannelKind::Email { app.settings.notify_new_username.trim().to_string() } else { String::new() };
        let candidate_validation = candidate.validate().and_then(|_| {
            if app.settings.draft.notification_channels.iter().any(|c| c.name.trim().eq_ignore_ascii_case(candidate.name.trim())) {
                Err("已有同名渠道，请更换名称".to_string())
            } else {
                Ok(())
            }
        });
        if let Err(err) = &candidate_validation {
            if !app.settings.notify_new_name.trim().is_empty() || !app.settings.notify_new_url.trim().is_empty() {
                widgets::hint(ui, err);
            }
        }
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if ui.button("添加通知渠道").icon(IconName::Plus).outline().disabled(candidate_validation.is_err()).clicked() {
                app.settings.draft.notification_channels.push(candidate);
                app.settings.notify_new_name.clear();
                app.settings.notify_new_url.clear();
                app.settings.notify_new_token.clear();
                app.settings.notify_new_target.clear();
                app.settings.notify_new_username.clear();
            }
            if ui.button(if pending { "发送中…" } else { "发送测试通知" }).icon(IconName::Send).outline().disabled(pending).clicked() {
                *test_notify = true;
            }
            ui.text("测试将发送到所有已启用的渠道").text_sm().muted().w_fill().truncate();
        });
    });
    ui.field("旧版出站 WebHook URL（可选）").children(|ui| {
        ui.text_input(&mut app.settings.draft.notify_webhook_url).w_fill();
    });
}

fn settings_nav_item(ui: &mut Ui<'_>, icon: IconName, label: &str, active: bool) -> bool {
    let t = ui.theme();
    let accent = t.accent;
    let style = Style::row()
        .w_fill()
        .px(12)
        .py(10)
        .gap(10)
        .items_center()
        .bg(if active { crate::theme::nav_active_bg(&t) } else { t.muted.alpha(0.0) })
        .rounded(t.radius);
    let (_, response) = ui
        .container(style)
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.canvas(3.0, 20.0).paint(move |p| {
                if active {
                    p.rounded(cpui::Rect::new(0.0, 0.0, 3.0, 20.0), 1.5, accent);
                }
            });
            ui.icon(icon).size(18.0).text_color(if active { t.accent } else { t.muted_foreground });
            ui.text(label)
                .text_sm()
                .font_medium()
                .text_color(if active { t.foreground } else { t.muted_foreground });
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response.clicked()
}

fn switch_row(ui: &mut Ui<'_>, icon: IconName, title: &str, value: &mut bool) -> bool {
    let before = *value;
    ui.key(title, |ui| {
        argus_row(ui, icon, title, "", |ui| {
            ui.switch(value, "").aria_label(title);
        });
    });
    *value != before
}

/// Argus-style setting row: icon + label/description on the left, control on the right.
fn argus_row(
    ui: &mut Ui<'_>,
    icon: IconName,
    title: &str,
    description: &str,
    right: impl FnOnce(&mut Ui<'_>),
) {
    let t = ui.theme();
    ui.container(
        Style::row()
            .w_fill()
            .p(11)
            .gap(10)
            .items_center()
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(|ui| {
        ui.icon(icon).size(20.0).text_color(t.muted_foreground);
        ui.column().w_fill().gap(2).children(|ui| {
            ui.text(title).font_medium().w_fill().truncate();
            if !description.is_empty() {
                ui.text(description).text_sm().muted();
            }
        });
        ui.spacer();
        ui.row().gap(8).items_center().children(right);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notification_search_routes_to_the_expected_group() {
        let first = |query: &str| NotificationGroup::ALL.into_iter().find(|g| g.matches(query));
        for query in ["磁盘", "硬盘", "空间", "阈值", "通知", "开始录制", "录制文件完成"] {
            assert_eq!(first(query), Some(NotificationGroup::Recording), "{query}");
        }
        assert_eq!(first("任务通知标题模板"), Some(NotificationGroup::Tasks));
        assert_eq!(first("通知渠道"), Some(NotificationGroup::Channels));
    }
}
