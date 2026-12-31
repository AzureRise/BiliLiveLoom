use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::widgets;
use bililiveloom_core::models::human_size;
use cpui::{IconName, Ui};

pub(super) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let pending = app.async_rt.is_pending("library.restore");
    let entries = app.recovery.entries.get_or_insert_with(|| app.backend.list_library_trash());
    let mut refresh = false;
    let mut open_folder = false;
    let mut restore = None;
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "应用回收站", "");
        ui.flow().gap(8).children(|ui| {
            if ui.button("刷新").icon(IconName::Refresh).outline().small().disabled(pending).clicked() {
                refresh = true;
            }
            if ui.button("打开回收目录").icon(IconName::FolderOpen).outline().small().clicked() {
                open_folder = true;
            }
        });
        if let Some(error) = &app.recovery.error {
            widgets::inline_error(ui, error);
        }
        if entries.is_empty() {
            widgets::hint(ui, "回收站为空");
        }
        for entry in entries.iter().take(30) {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(&entry.name).text_sm().w_fill().truncate();
                    ui.text(human_size(entry.size_bytes)).text_sm().muted();
                    if let Some(original) = &entry.original_path {
                        if std::path::Path::new(original).is_absolute()
                            && ui.button("还原").outline().small().disabled(pending)
                                .aria_label(format!("还原 {}", entry.name)).clicked()
                        {
                            restore = Some((original.clone(), entry.trashed_path.clone()));
                        }
                    }
                });
                if let Some(original) = entry.original_path.as_ref()
                    .filter(|path| std::path::Path::new(path).is_absolute())
                {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(original).text_sm().muted().w_fill().truncate();
                        if ui.button("复制原路径").icon(IconName::Copy).icon_only().ghost().small()
                            .tooltip("复制原路径").aria_label(format!("复制 {} 的原路径", entry.name)).clicked()
                        {
                            ui.copy_text(original);
                        }
                    });
                } else {
                    widgets::hint(ui, "旧记录缺少完整原路径，可从回收目录手动恢复。");
                }
            });
        }
        if entries.len() > 30 {
            widgets::hint(ui, format!("显示最新 30 项，共 {} 项。可打开目录查看其余文件。", entries.len()));
        }
    });
    if refresh {
        app.recovery.entries = None;
        app.recovery.error = None;
    }
    if open_folder {
        let dir = std::path::Path::new(&app.snapshot.data_dir).join("library-trash");
        let result = std::fs::create_dir_all(&dir).map_err(|error| error.to_string())
            .and_then(|()| bililiveloom_core::fsutil::reveal_path(&dir));
        if let Err(error) = result {
            app.async_rt.toast("无法打开回收目录", error, ToastTone::Danger);
        }
    }
    if let Some((original, trashed)) = restore {
        app.recovery.error = None;
        app.async_rt.spawn(app.backend.clone(), "library.restore", false, None, move |backend| {
            backend.restore_library_file(&trashed, &original)?;
            Ok(Payload::LibraryRestore { original })
        });
    }
}
