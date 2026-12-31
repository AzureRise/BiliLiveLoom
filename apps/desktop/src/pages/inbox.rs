use crate::{app::DesktopApp, pages, widgets};
use cpui::Ui;

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let items = &app.snapshot.inbox.items;
    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "通知收件箱", app.page.subtitle(), |_| {});
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.switch(&mut app.unread_only, "仅看未读");
            if ui.button("全部标为已读").outline().disabled(items.iter().all(|n| n.read)).clicked() {
                app.backend.mark_notifications_read();
            }
            if ui.button("清除已读通知").ghost().disabled(items.iter().all(|n| !n.read)).clicked() {
                app.backend.clear_read_notifications();
            }
        });
        if items.is_empty() || (app.unread_only && items.iter().all(|n| n.read)) {
            widgets::hint(ui, if app.unread_only { "暂无未读通知" } else { "暂无通知" });
        }
        for item in items.iter().rev().filter(|n| !app.unread_only || !n.read) {
            widgets::card(ui, |ui| {
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.text(&item.title).w_fill();
                    ui.text(widgets::full_time(item.created_at)).text_sm().muted();
                    if !item.read && ui.button("标为已读").small().outline().clicked() {
                        app.backend.mark_notification_read(&item.id);
                    }
                });
                ui.text(&item.body).w_fill().text_sm();
            });
        }
    });
}
