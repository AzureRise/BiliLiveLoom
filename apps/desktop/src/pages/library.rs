use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{LibKindFilter, ToolsTab};
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use bililiveloom_core::MediaInfo;
use cpui::{Align, FileDialog, IconName, TableColumn, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let query = app.library.query.trim().to_lowercase();
    let filter = app.library.filter;
    let filtered: Vec<MediaInfo> = app
        .library
        .files
        .iter()
        .filter(|f| filter.accepts(&f.kind))
        .filter(|f| {
            query.is_empty()
                || f.name.to_lowercase().contains(&query)
                || f.path.to_lowercase().contains(&query)
        })
        .cloned()
        .collect();
    let scanning = app.async_rt.is_pending("library.scan");
    let loaded = app.library.loaded;
    let total = app.library.files.len();
    let notes = app.library.notes.clone();
    let root = app.library.root.clone();
    let mut start_scan = false;
    let mut clear_filters = false;
    let last_trash = app.library.last_trash.clone();
    let mut restore_undo: Option<crate::forms::TrashUndo> = None;
    let mut dismiss_undo = false;
    let mut refresh_trash = false;
    let mut copied_original: Option<String> = None;
    let trash_open = app.library.trash_list_open;
    let trash_entries = app.library.trash_entries.clone();
    let trash_error = app.library.trash_error.clone();

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "素材库", app.page.subtitle(), |ui| {
            if ui.button(if trash_open { "收起回收站" } else { "回收站" }).icon(IconName::Trash).ghost().small().clicked() {
                app.library.trash_list_open = !trash_open;
                if app.library.trash_list_open {
                    app.library.trash_entries = app.backend.list_library_trash();
                }
            }
            if ui.button("打开素材目录").icon(IconName::FolderOpen).ghost().clicked() {
                let _ = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&root));
            }
            let label = if scanning { "扫描中…" } else { "扫描目录" };
            if ui.button(label).icon(IconName::Refresh).primary().disabled(scanning).clicked() {
                start_scan = true;
            }
        });

        if trash_open {
            widgets::card(ui, |ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("应用回收站").font_medium();
                    ui.text(format!("{} 项 · 数据目录 library-trash", trash_entries.len())).text_sm().muted().w_fill();
                    if ui.button("刷新").icon(IconName::Refresh).ghost().small().clicked() {
                        refresh_trash = true;
                    }
                    if ui.button("打开回收目录").ghost().small().clicked() {
                        let dir = std::path::Path::new(&app.snapshot.data_dir).join("library-trash");
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = bililiveloom_core::fsutil::reveal_path(&dir);
                    }
                });
                if trash_entries.is_empty() {
                    widgets::hint(ui, "回收站为空。移到应用回收站的文件会保存在数据目录 library-trash；只有带原始位置记录的条目可在此一键还原。");
                } else {
                    for entry in trash_entries.iter().take(30) {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(&entry.name).text_sm().w(210).truncate();
                            ui.text(human_size(entry.size_bytes)).text_sm().muted().w(72);
                            if let Some(original) = entry.original_path.as_ref().filter(|p| std::path::Path::new(p).is_absolute()) {
                                ui.text(format!("原位置：{original}")).text_sm().muted().w_fill().truncate();
                                if ui.button("复制原位置").icon(IconName::Copy).ghost().small().icon_only().tooltip("复制完整原位置").aria_label(format!("复制原位置：{original}")).clicked() {
                                    ui.copy_text(original);
                                    copied_original = Some(original.clone());
                                }
                                if ui.button("还原").icon(IconName::Refresh).outline().small().disabled(app.library.trash_pending).clicked() {
                                    restore_undo = Some(crate::forms::TrashUndo { original: original.clone(), trashed: entry.trashed_path.clone() });
                                }
                            } else {
                                let reason = if entry.original_path.is_some() { "旧版记录为相对路径，不能一键还原；请打开回收目录手动移回" } else { "无原始位置记录，不能一键还原；请打开回收目录手动移回" };
                                ui.text(reason).text_sm().muted().w_fill().truncate();
                                if ui.button("打开目录").icon(IconName::FolderOpen).ghost().small().clicked() {
                                    let dir = std::path::Path::new(&app.snapshot.data_dir).join("library-trash");
                                    let _ = std::fs::create_dir_all(&dir);
                                    let _ = bililiveloom_core::fsutil::reveal_path(&dir);
                                }
                            }
                        });
                    }
                    if trash_entries.len() > 30 {
                        widgets::hint(ui, format!("仅显示最新 30 项（共 {} 项）；其余请到回收目录手动处理。", trash_entries.len()));
                    }
                }
            });
        }

        if let Some(last) = last_trash.clone() {
            widgets::card(ui, |ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(format!("上次移除：{}", crate::forms::path_file_name(&last.original))).text_sm().font_medium();
                    ui.text(format!("已移到应用回收站 · 原位置 {}", last.original)).text_sm().muted().w_fill().truncate();
                    if ui.button("复制原位置").icon(IconName::Copy).ghost().small().icon_only().tooltip("复制完整原位置").aria_label("复制上次移除的原位置").clicked() {
                        ui.copy_text(&last.original);
                        copied_original = Some(last.original.clone());
                    }
                    if ui.button("还原").icon(IconName::Refresh).outline().small().disabled(app.library.trash_pending).clicked() {
                        restore_undo = Some(last.clone());
                    }
                    if ui.button("打开回收目录").ghost().small().clicked() {
                        let dir = std::path::Path::new(&app.snapshot.data_dir).join("library-trash");
                        let _ = std::fs::create_dir_all(&dir);
                        let _ = bililiveloom_core::fsutil::reveal_path(&dir);
                    }
                    if ui.button("关闭").ghost().small().clicked() {
                        dismiss_undo = true;
                    }
                });
            });
        }
        if let Some(err) = trash_error.clone() {
            widgets::inline_error(ui, &err);
        }

        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.text("目录").text_sm().muted();
                widgets::path_picker(
                    ui,
                    &mut app.library.root,
                    "输入或选择要扫描的目录",
                    "library.dir",
                    FileDialog::open_folder().title("选择素材目录"),
                    "选择素材目录",
                );
                let old_recursive = app.library.recursive;
                if ui.switch(&mut app.library.recursive, "包含子目录").changed() {
                    if app.library.recursive != old_recursive {
                        app.library.loaded = false;
                    }
                    if app.library.loaded == false {
                        start_scan = true;
                    }
                }
            });
            let width = ui.available_width();
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.text_input(&mut app.library.query).placeholder("按文件名或完整路径搜索…").icon(IconName::Search).w(if width > 760.0 { 300.0 } else { 220.0 }).clearable();
                ui.segmented(&mut app.library.filter).small().children(|group| {
                    for (value, label) in LibKindFilter::ALL {
                        group.item(value, label);
                    }
                });
                ui.spacer();
                if scanning {
                    ui.spinner().size(15.0);
                    ui.text("正在读取目录与媒体信息…").text_sm().muted();
                } else if loaded || !app.library.query.trim().is_empty() || filter != LibKindFilter::All {
                    ui.text(format!("显示 {} / {} 个素材", filtered.len(), total)).text_sm().muted();
                }
            });
            if !notes.is_empty() {
                ui.text(notes).text_sm().muted().w_fill();
            }
        });

        ui.row().w_fill().gap(14).items_start().children(|ui| {
            let t = ui.theme();
            ui.container(
                cpui::Style::column()
                    .w_fill()
                    .h_fill()
                    .min_h(360.0)
                    .gap(0)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded(t.radius_lg)
                    .overflow_hidden(),
            )
            .children(|ui| {
                if filtered.is_empty() {
                    ui.container(cpui::Style::column().w_fill().h_fill().items_center().justify_center().p(24)).children(|ui| {
                        if scanning {
                            ui.spinner();
                            ui.text("正在扫描素材…").muted();
                        } else if !loaded {
                            let clicked = widgets::empty_block(
                                ui,
                                IconName::FolderOpen,
                                "还没有扫描素材",
                                "选择一个目录，扫描其中的视频、音频、弹幕、字幕与图片。最多显示 500 个支持文件。",
                                Some("扫描当前目录"),
                            );
                            if clicked {
                                start_scan = true;
                            }
                        } else if !app.library.query.trim().is_empty() || filter != LibKindFilter::All {
                            let clicked = widgets::empty_block(
                                ui,
                                IconName::Search,
                                "没有匹配当前筛选的素材",
                                "换一个关键词，或清除类型筛选再试。",
                                Some("清除筛选"),
                            );
                            if clicked {
                                clear_filters = true;
                            }
                        } else {
                            widgets::empty_block(
                                ui,
                                IconName::Inbox,
                                "目录里没有支持的素材",
                                "支持 mp4/flv/mkv/ts 等视频，mp3/m4a/flac 等音频，xml 弹幕，ass/ssa/srt 字幕与 png/jpg/webp 图片。",
                                None,
                            );
                        }
                    });
                } else {
                    let columns = [
                        TableColumn::new("文件"),
                        TableColumn::new("类型").w(64),
                        TableColumn::new("时长").w(72).align(Align::End),
                        TableColumn::new("大小").w(86).align(Align::End),
                        TableColumn::new("画面 / 编码").w(168),
                        TableColumn::new("状态").w(74),
                    ];
                    let mut sel_idx = filtered
                        .iter()
                        .position(|f| app.library.selected_path.as_deref() == Some(f.path.as_str()));
                    let table = ui.table(&columns, filtered.len()).h_fill().selected(&mut sel_idx).row_height(38.0);
                    table.show(|row, i| {
                        let f = &filtered[i];
                        row.text(&f.name);
                        row.text(bililiveloom_core::media::kind_label(&f.kind)).muted();
                        row.text(f.duration_seconds.map(human_duration).unwrap_or_else(|| "—".into())).muted();
                        row.text(human_size(f.size_bytes)).muted();
                        let brief = match f.kind.as_str() {
                            "video" | "audio" => {
                                if let (Some(w), Some(h)) = (f.width, f.height) {
                                    format!("{w}×{h} · {}", if f.video_codec.is_empty() { "—" } else { &f.video_codec })
                                } else if !f.video_codec.is_empty() || !f.audio_codec.is_empty() {
                                    format!("{} {}", f.video_codec, f.audio_codec).trim().to_string()
                                } else {
                                    "—".into()
                                }
                            }
                            "danmaku" => "B站 XML".into(),
                            "subtitle" => f.extension.to_uppercase(),
                            "image" => "图片".into(),
                            _ => "—".into(),
                        };
                        row.text(brief).muted();
                        if let Some(err) = &f.probe_error {
                            let _ = err;
                            row.text("探测失败").muted();
                        } else {
                            row.text("可读取").muted();
                        }
                    });
                    if sel_idx != None {
                        app.library.selected_path = Some(filtered[sel_idx.unwrap_or(0)].path.clone());
                    }
                }
            });

            let selected: Option<MediaInfo> = app
                .library
                .selected_path
                .as_ref()
                .and_then(|p| app.library.files.iter().find(|f| &f.path == p).cloned());
            if app.library.rename_for != app.library.selected_path {
                app.library.rename_for = app.library.selected_path.clone();
                app.library.rename_to = selected.as_ref().map(|f| f.name.clone()).unwrap_or_default();
                app.library.rename_error = None;
            }
            ui.column().w(336.0).gap(12).children(|ui| {
                widgets::card(ui, |ui| {
                    match &selected {
                        None => {
                            widgets::section_header(ui, "素材详情", "从左侧表格选中一个文件");
                            widgets::hint(ui, "这里会显示时长、分辨率、编码与用于后续处理的快捷操作。双击不参与，选择后可点下方按钮。");
                        }
                        Some(f) => {
                            ui.row().w_fill().items_start().gap(8).children(|ui| {
                                ui.heading(f.name.clone());
                                ui.spacer();
                                widgets::badge(ui, bililiveloom_core::media::kind_label(&f.kind), widgets::Tone::Accent);
                            });
                            ui.text(&f.path).text_sm().mono().muted().w_fill();
                            if let Some(err) = &f.probe_error {
                                ui.alert(err).title("FFprobe 探测失败").warning();
                            }
                            ui.separator();
                            widgets::summary_row(ui, "大小", human_size(f.size_bytes));
                            if let Some(d) = f.duration_seconds { widgets::summary_row(ui, "时长", human_duration(d)); }
                            if let (Some(w), Some(h)) = (f.width, f.height) { widgets::summary_row(ui, "画面", format!("{w} × {h}")); }
                            if let Some(fps) = f.fps { widgets::summary_row(ui, "帧率", format!("{fps:.3} fps")); }
                            if !f.video_codec.is_empty() { widgets::summary_row(ui, "视频编码", &f.video_codec); }
                            if !f.audio_codec.is_empty() { widgets::summary_row(ui, "音频编码", &f.audio_codec); }
                            if let Some(rate) = f.bit_rate { widgets::summary_row(ui, "总码率", format!("{:.0} kbps", rate as f64 / 1000.0)); }
                            if let Some(ms) = f.modified_epoch_ms {
                                if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms as i64) {
                                    widgets::summary_row(ui, "修改时间", widgets::short_time(dt));
                                }
                            }
                            ui.separator();
                            ui.field("重命名当前文件").children(|ui| {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    if ui.text_input(&mut app.library.rename_to).w_fill().placeholder("新文件名（含扩展名）").changed() {
                                        app.library.rename_error = None;
                                    }
                                    let can_rename = !app.library.rename_to.trim().is_empty() && app.library.rename_to.trim() != f.name;
                                    if ui.button("重命名").small().outline().disabled(!can_rename).clicked() {
                                        match app.backend.rename_library_file(&f.path, &app.library.rename_to) {
                                            Ok(new_path) => {
                                                let new_file_name = std::path::Path::new(&new_path)
                                                    .file_name()
                                                    .map(|s| s.to_string_lossy().into_owned())
                                                    .unwrap_or_default();
                                                // Optimistically update the current row so the
                                                // detail pane never flashes empty while the
                                                // asynchronous full rescan is in flight.
                                                if let Some(entry) = app.library.files.iter_mut().find(|item| item.path == f.path) {
                                                    entry.path = new_path.clone();
                                                    entry.name = new_file_name.clone();
                                                    entry.extension = std::path::Path::new(&new_path)
                                                        .extension().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                                                }
                                                app.library.selected_path = Some(new_path.clone());
                                                app.library.rename_for = Some(new_path.clone());
                                                app.library.rename_to = new_file_name;
                                                app.library.rename_error = None;
                                                app.async_rt.toast("素材已重命名", "已刷新目录；仍在运行/排队的任务不会自动改用新路径", ToastTone::Success);
                                                app.scan_library_now();
                                            }
                                            Err(err) => {
                                                app.library.rename_error = Some(err.clone());
                                                app.async_rt.toast("重命名失败", err, ToastTone::Warning);
                                            }
                                        }
                                    }
                                });
                            });
                            if let Some(err) = app.library.rename_error.clone() {
                                widgets::inline_error(ui, &err);
                            }
                            widgets::hint(ui, "仅重命名这一个文件，不移动目录、不覆盖同名文件；需含扩展名。正在被占用时会失败；已加入任务/队列的路径与已打开的输出不会自动更新。");
                            if ui.button("移到应用回收站…").icon(IconName::Trash).danger().ghost().small().disabled(app.library.trash_pending).aria_label(format!("移到应用回收站：{}", f.name)).clicked() {
                                app.confirm_library_trash = Some(f.path.clone());
                            }
                            ui.separator();
                            ui.flow().gap(7).children(|ui| {
                                if ui.button("打开位置").icon(IconName::FolderOpen).outline().small().clicked() {
                                    let _ = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&f.path));
                                }
                                match f.kind.as_str() {
                                    "video" => {
                                        if ui.button("压制弹幕").icon(IconName::Film).primary().small().clicked() {
                                            let sub = [f.path.trim_end_matches(&format!(".{}", f.extension)).to_string() + ".xml"]
                                                .into_iter()
                                                .find(|p| std::path::Path::new(p).is_file())
                                                .or_else(|| {
                                                    ["ass", "ssa", "srt"].iter().find_map(|ext| {
                                                        let p = format!("{}.{}", f.path.trim_end_matches(&format!(".{}", f.extension)), ext);
                                                        std::path::Path::new(&p).is_file().then_some(p)
                                                    })
                                                });
                                            let sub = sub.clone();
                                            app.use_in_create(&f.path, sub.as_deref());
                                        }
                                        if ui.button("转码").icon(IconName::Refresh).outline().small().clicked() {
                                            app.use_in_tools(ToolsTab::Transcode, &f.path);
                                        }
                                        if ui.button("切片").icon(IconName::Scissors).outline().small().clicked() {
                                            app.use_in_tools(ToolsTab::Clip, &f.path);
                                        }
                                        if ui.button("提取音频").icon(IconName::Headphones).outline().small().clicked() {
                                            app.use_in_tools(ToolsTab::Audio, &f.path);
                                        }
                                        if ui.button("加入上传").icon(IconName::Upload).outline().small().clicked() {
                                            let title = std::path::Path::new(&f.path).file_stem().map(|s| s.to_string_lossy().into_owned());
                                            app.use_in_upload(vec![f.path.clone()], title);
                                        }
                                    }
                                    "audio" => {
                                        if ui.button("转码").icon(IconName::Refresh).outline().small().clicked() {
                                            app.use_in_tools(ToolsTab::Transcode, &f.path);
                                        }
                                    }
                                    "danmaku" => {
                                        if f.extension == "xml" {
                                            if ui.button("转成 ASS").icon(IconName::FileText).primary().small().clicked() {
                                                app.use_in_tools(ToolsTab::Danmaku, &f.path);
                                            }
                                            if ui.button("生成高能进度").icon(IconName::Flame).outline().small().clicked() {
                                                app.use_in_tools(ToolsTab::HotProgress, &f.path);
                                            }
                                            if ui.button("压制视频").icon(IconName::Film).outline().small().clicked() {
                                                app.create.subtitle = f.path.clone();
                                                app.create.tab = crate::forms::CreateTab::Danmaku;
                                                app.navigate(crate::app::Page::Create);
                                            }
                                        }
                                    }
                                    "subtitle" => {
                                        if ui.button("压制视频").icon(IconName::Film).primary().small().clicked() {
                                            app.create.subtitle = f.path.clone();
                                            app.navigate(crate::app::Page::Create);
                                        }
                                        if f.extension == "ass" {
                                            if ui.button("生成高能进度").icon(IconName::Flame).outline().small().clicked() {
                                                app.use_in_tools(ToolsTab::HotProgress, &f.path);
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            });
                        }
                    }
                });
            });
        });
    });

    if clear_filters {
        app.library.query.clear();
        app.library.filter = LibKindFilter::All;
    }
    if start_scan {
        app.scan_library_now();
    }
    if dismiss_undo {
        app.library.last_trash = None;
        app.library.trash_error = None;
    }
    if refresh_trash {
        app.library.trash_entries = app.backend.list_library_trash();
    }
    if let Some(path) = copied_original {
        app.async_rt.toast("已复制原位置", path, ToastTone::Success);
    }
    if let Some(undo) = restore_undo {
        if !app.library.trash_pending {
            app.library.trash_pending = true;
            let backend = app.backend.clone();
            app.async_rt.spawn(backend, "library.restore", false, None, move |b| {
                b.restore_library_file(&undo.trashed, &undo.original)?;
                Ok(Payload::LibraryRestore { original: undo.original, trashed: undo.trashed })
            });
        }
    }
}
