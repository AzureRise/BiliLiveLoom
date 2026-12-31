pub mod accounts;
pub mod about;
pub mod inbox;
pub mod create;
pub mod dashboard;
pub mod flows;
mod recovery;
pub mod live;
pub mod media_batch;
pub mod publish;
pub mod settings;
pub mod tasks;
pub mod tools;

use crate::widgets;
use cpui::{Style, Ui};

pub fn page_scroll(
    ui: &mut Ui<'_>,
    f: impl FnOnce(&mut Ui<'_>),
) {
    ui.scroll().fill().children(|ui| {
        ui.container(Style::column().w_fill().px(20).py(10).gap(12)).children(f);
    });
}

pub fn page_header(ui: &mut Ui<'_>, app_title: &str, subtitle: &str, f: impl FnOnce(&mut Ui<'_>)) {
    widgets::page_header(ui, app_title, subtitle, f);
}
