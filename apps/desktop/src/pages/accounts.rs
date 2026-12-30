use crate::app::DesktopApp;
use crate::pages;
use crate::widgets;
use crate::widgets::Tone;
use bililiveloom_core::models::Account;
use cpui::{IconName, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let accounts = app.snapshot.accounts.accounts.clone();
    let danmaku_account_id = app.snapshot.settings.recorder_danmaku_account_id.clone();
    let legacy_default = app.snapshot.accounts.legacy_default_cookie;
    let biliup_ready = app.snapshot.tools.available("biliup");
    let refreshing = app.async_rt.is_pending("accounts.refresh");
    let deleting = app.async_rt.is_pending("accounts.delete");
    let mut refresh = false;
    let mut login = false;
    let mut delete_account: Option<String> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "账户", app.page.subtitle(), |ui| {
            if ui
                .button(if refreshing { "刷新中…" } else { "刷新账户" })
                .icon(IconName::Refresh)
                .outline()
                .disabled(refreshing || !biliup_ready)
                .clicked()
            {
                refresh = true;
            }
        });

        if !biliup_ready {
            ui.alert("biliup CLI 不可用。账户登录、状态检查和删除暂时无法使用；请先在设置中配置 biliup.exe。")
                .title("缺少账户引擎")
                .warning();
        }
        if legacy_default {
            ui.alert("检测到 biliup 使用旧版的默认 cookies.json。该登录不属于命名账户，本应用的录制、下载和上传不会隐式使用它；请在下方用命名的账户重新登录。")
                .title("存在未迁移的默认登录")
                .warning();
        }

        widgets::card(ui, |ui| {
            widgets::section_header(
                ui,
                "添加 B 站账户",
                "账户登录与凭据由 biliup 独立管理；本应用不保存或显示 Cookie，只保存账号的显示信息与稳定引用。",
            );
            ui.field("账户别名（ASCII：字母、数字、-、_、.）").children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut app.accounts.new_name)
                        .w(240.0)
                        .max_length(64)
                        .placeholder("例如 main 或 bili-main")
                        .icon(IconName::User);
                    if ui
                        .button("打开登录终端")
                        .icon(IconName::LogIn)
                        .primary()
                        .disabled(!biliup_ready || app.accounts.new_name.trim().is_empty())
                        .clicked()
                    {
                        login = true;
                    }
                    ui.spacer();
                    widgets::hint(ui, "登录完成后点击右上角“刷新账户”");
                });
            });
            if let Some(err) = &app.accounts.validation_error {
                widgets::inline_error(ui, err);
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
                    "先填写一个账户别名，再打开 biliup 登录终端完成扫码。登录完成后回到这里刷新，账户即可用于录制、下载与上传。",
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
                        &danmaku_account_id,
                        posting,
                        downloading,
                        &mut delete_account,
                        deleting,
                    );
                }
            });
        }
    });

    if refresh {
        app.refresh_accounts(false);
    }
    if login {
        app.launch_account_login();
    }
    if let Some(id) = delete_account {
        app.confirm_account_delete = Some(id);
    }
}

fn account_card(
    ui: &mut Ui<'_>,
    account: &Account,
    danmaku_account_id: &str,
    posting: bool,
    downloading: bool,
    delete: &mut Option<String>,
    deleting: bool,
) {
    widgets::card(ui, |ui| {
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.avatar(account.display_name()).size(38.0);
            ui.column().w_fill().gap(2).children(|ui| {
                let danmaku_selected =
                    !danmaku_account_id.trim().is_empty()
                        && danmaku_account_id.trim() == account.id;
                if danmaku_selected {
                    widgets::badge(ui, "直播录制账户", Tone::Accent);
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
            widgets::hint(ui, "凭据由 biliup 管理");
            ui.spacer();
            if ui
                .button(if deleting { "删除中…" } else { "删除" })
                .icon(IconName::Trash)
                .ghost()
                .small()
                .disabled(deleting)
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
