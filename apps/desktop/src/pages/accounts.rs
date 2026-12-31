use crate::app::{DesktopApp, Page};
use crate::forms::SettingsTab;
use bililiveloom_core::{backend::LoginPhase, recording::RecordingAccountSelection, flows::Action, TaskSpec};
use crate::pages;
use crate::widgets;
use crate::widgets::Tone;
use bililiveloom_core::models::Account;
use cpui::{IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let accounts = app.snapshot.accounts.accounts.clone();
    let recording_account_id = app.snapshot.settings.recording_account_id.clone();
    let legacy_default = app.snapshot.accounts.legacy_default_cookie;
    let biliup_ready = app.snapshot.tools.available("biliup");
    let refreshing = app.async_rt.is_pending("accounts.refresh");
    let deleting = app.async_rt.is_pending("accounts.delete");
    let mut refresh = false;
    let operations = app.backend.account_logins();
    let mut login = None;
    let mut check = None;
    let mut choose_tool = false;
    let mut delete_account: Option<String> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "账户", app.page.subtitle(), |ui| {
            if ui
                .button(if refreshing { "刷新中…" } else { "刷新" })
                .icon(IconName::Refresh)
                .outline()
                .disabled(refreshing || deleting || !biliup_ready || operations.iter().any(|op| op.phase.pending()))
                .clicked()
            {
                refresh = true;
            }
        });

        if !biliup_ready {
            ui.alert("biliup CLI 不可用。账户登录、状态检查和删除暂时无法使用；请先在设置中配置 biliup.exe。")
                .title("缺少账户引擎")
                .warning();
            choose_tool = ui.button("选择 biliup").outline().clicked();
        }
        if legacy_default {
            ui.alert("请在下方添加命名账户，用于录制、下载和投稿。")
                .title("检测到 biliup 默认登录")
                .warning();
        }

        widgets::card(ui, |ui| {
            widgets::section_header(
                ui,
                "添加 B 站账户",
                "在 biliup 窗口扫码后自动验证。",
            );
            ui.field("账户别名").children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut app.accounts.new_name)
                        .w(240.0)
                        .max_length(64)
                        .placeholder("例如 main 或 bili-main")
                        .icon(IconName::User);
                    if ui
                        .button("添加账户")
                        .icon(IconName::LogIn)
                        .primary()
                        .disabled(!biliup_ready || deleting || refreshing || app.backend.account_login_pending(app.accounts.new_name.trim()))
                        .clicked()
                    {
                        let alias = app.accounts.new_name.trim();
                        if accounts.iter().any(|a| a.backend_key.eq_ignore_ascii_case(alias)) {
                            app.accounts.validation_error = Some("别名已存在，请在对应账户中选择“重新登录”。".into());
                        } else {
                            login = Some(alias.to_string());
                        }
                    }
                });
            });
            if let Some(err) = &app.accounts.validation_error {
                widgets::inline_error(ui, err);
            }
            for op in &operations {
                ui.key(op.request_id.clone(), |ui| {
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        let text = format!("{} · {}", op.alias, op.phase.label());
                        if op.phase.pending() {
                            widgets::hint(ui, text);
                            if ui.button("取消").small().outline().clicked() {
                                app.backend.cancel_account_login(&op.request_id);
                            }
                        } else {
                            if op.phase == LoginPhase::SignedIn {
                                widgets::badge(ui, &text, Tone::Success);
                            } else {
                                widgets::inline_error(ui, &text);
                                if !op.tool_version.is_empty() {
                                    widgets::hint(ui, &op.tool_version);
                                }
                                if let Some(code) = op.exit_code.filter(|code| *code != 0) {
                                    widgets::hint(ui, format!("退出码 {code}"));
                                }
                                if biliup_ready && !deleting && !refreshing {
                                    if ui.button("重新检查").small().outline().clicked() {
                                        check = Some(op.alias.clone());
                                    }
                                    if ui.button("重试").small().outline().clicked() {
                                        login = Some(op.alias.clone());
                                    }
                                }
                            }
                            if ui.button("关闭").small().ghost().clicked() {
                                app.backend.dismiss_account_login(&op.alias);
                            }
                        }
                    });
                });
            }
        });

        ui.row().w_fill().items_center().children(|ui| {
            widgets::section_header(ui, "B 站账户", "");
            ui.spacer();
            widgets::hint(ui, format!("已登记 {} 个账户", accounts.len()));
        });

        if accounts.is_empty() {
            widgets::card(ui, |ui| {
                widgets::empty_block(
                    ui,
                    IconName::User,
                    "还没有 B 站账户",
                    "填写账户别名，点击“添加账户”，然后在终端中扫码。",
                    None,
                );
            });
        } else {
            ui.grid(340.0).w_fill().gap(12).children(|ui| {
                for account in &accounts {
                    let posting = app.publish.upload_account == account.id
                        || app.snapshot.upload_records.iter().any(|record| record.account_id == account.id);
                    let downloading = app.publish.download_account == account.id
                        || app.snapshot.subscriptions.iter().any(|sub| sub.account_id == account.id);
                    account_card(
                        ui,
                        account,
                        &recording_account_id,
                        posting,
                        downloading,
                        &mut delete_account,
                        deleting,
                        !biliup_ready || deleting || refreshing || app.backend.account_login_pending(&account.backend_key),
                        &mut login,
                        &mut check,
                    );
                }
            });
        }
    });

    if refresh {
        app.refresh_accounts(false);
    }
    if let Some(alias) = login {
        app.login_alias(&alias);
    }
    if let Some(alias) = check {
        app.accounts.validation_error = app.backend.recheck_account(&alias).err();
    }
    if choose_tool {
        app.settings.tab = SettingsTab::Tools;
        app.settings_search = "biliup".into();
        app.navigate(Page::Settings);
    }
    if let Some(id) = delete_account {
        app.confirm_account_delete = Some(id);
    }
}

fn account_card(
    ui: &mut Ui<'_>,
    account: &Account,
    recording_account_id: &str,
    posting: bool,
    downloading: bool,
    delete: &mut Option<String>,
    deleting: bool,
    disabled: bool,
    login: &mut Option<String>,
    check: &mut Option<String>,
) {
    widgets::card(ui, |ui| {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.avatar(account.display_name()).size(38.0);
            ui.column().w_fill().gap(2).children(|ui| {
                let recording_selected =
                    !recording_account_id.trim().is_empty()
                        && recording_account_id.trim() == account.id;
                if recording_selected {
                    widgets::badge(ui, "录制账户", Tone::Accent);
                }
                if posting {
                    widgets::badge(ui, "投稿", Tone::Neutral);
                }
                if downloading {
                    widgets::badge(ui, "下载或订阅", Tone::Neutral);
                }
                ui.text(account.display_name()).font_semibold().truncate();
                ui.text(format!(
                    "{} · {} · biliup:{}",
                    account.platform.label(),
                    account
                        .uid
                        .map(|uid| format!("UID {uid}"))
                        .unwrap_or_else(|| "UID 未知".into()),
                    account.backend_key
                ))
                .text_sm()
                .muted()
                .truncate();
            });
            let (label, tone) = status_style(&account.status);
            widgets::badge(ui, label, tone);
        });
        let expiry = account
            .expires_at_iso
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "有效期未知".into());
        ui.text(format!("有效期：{expiry}")).text_sm().muted();
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            if ui.button("重新登录").outline().small().disabled(disabled).clicked() {
                *login = Some(account.backend_key.clone());
            }
            if ui.button("检查状态").ghost().small().disabled(disabled).clicked() {
                *check = Some(account.backend_key.clone());
            }
            ui.spacer();
            if ui
                .button(if deleting { "删除中…" } else { "删除" })
                .icon(IconName::Trash)
                .ghost()
                .small()
                .disabled(disabled)
                .clicked()
            {
                *delete = Some(account.id.clone());
            }
        });
    });
}

fn status_style(status: &str) -> (&'static str, Tone) {
    match status {
        "valid" => ("登录有效", Tone::Success),
        "expiring_soon" => ("即将过期", Tone::Warning),
        "expired" => ("已过期", Tone::Danger),
        "missing_file" => ("凭据缺失", Tone::Danger),
        "invalid" => ("凭据无效", Tone::Danger),
        "unverified" => ("UID 未验证", Tone::Warning),
        _ => ("状态未知", Tone::Neutral),
    }
}

pub(crate) fn deletion_impact(app: &DesktopApp, account: &Account) -> String {
    let id = account.id.as_str();
    let snapshot = &app.snapshot;
    let mut uses = vec![];
    if snapshot.settings.recording_account_id.trim() == id {
        uses.push("全局录制账户".into());
    }
    if [id, &account.backend_key].contains(&snapshot.settings.biliup_account.trim()) {
        uses.push("默认投稿账户".into());
    }
    let room_ids = snapshot.recording.rooms.iter().filter(|room| {
        matches!(&room.overrides.recording_account, Some(RecordingAccountSelection::Account(key)) if key == id)
    }).map(|room| room.room_id.to_string()).collect::<Vec<_>>();
    if !room_ids.is_empty() { uses.push(format!("房间 {}", room_ids.join("、"))); }
    let references = |spec: &TaskSpec| match spec {
        TaskSpec::Upload(u) => u.account_id == id,
        TaskSpec::Download(d) => d.account_id == id,
        _ => false,
    };
    let tasks = snapshot.tasks.iter().filter(|t| references(&t.spec) || t.follow_up.as_deref().is_some_and(references)).count();
    if tasks > 0 { uses.push(format!("下载或投稿任务 {tasks} 项")); }
    let uploads = snapshot.upload_records.iter().filter(|r| r.account_id == id).count();
    if uploads > 0 { uses.push(format!("投稿记录 {uploads} 条")); }
    for sub in snapshot.subscriptions.iter().filter(|s| s.account_id == id) {
        uses.push(format!("订阅「{}」", sub.name));
    }
    for flow in app.backend.flows().definitions.iter().filter_map(|d| d.published.as_ref()) {
        if flow.steps.iter().any(|step| matches!(&step.action, Action::Task(task) if references(task))) {
            uses.push(format!("已发布流程「{}」", flow.name));
        }
    }
    if uses.is_empty() { return String::new(); }
    format!("引用位置为{}。删除后须重新选择账户，录制会尝试匿名取流，其他任务不会切换到别的账户。", uses.join("、"))
}
