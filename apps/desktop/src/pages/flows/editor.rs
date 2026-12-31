//! Step order is presentation order. All producer references use stable IDs.
use super::fields;
use crate::{app::DesktopApp, async_rt::ToastTone, theme, widgets};
use bililiveloom_core::{
    flows::{Flow, Gate, Input, Step, new_id},
    models::{TaskKind, extension_lower},
};
use cpui::{FileDialog, IconName, Key, Style, Ui};
use std::collections::BTreeSet;

struct Drag(String);

enum Edit {
    Move(usize, usize),
    Copy(usize),
    Remove(usize),
}

fn edit(flow: &mut Flow, selected: &mut String, edit: Edit) -> Result<(), String> {
    match edit {
        Edit::Move(from, to) => {
            if from >= flow.steps.len() || to >= flow.steps.len() || from == to {
                return Ok(());
            }
            let step = &flow.steps[from];
            if from > to {
                let dependencies = step.dependencies();
                if let Some(producer) = flow.steps[to..from]
                    .iter()
                    .find(|other| dependencies.contains(other.id.as_str()))
                {
                    return Err(format!(
                        "「{}」依赖「{}」，不能移到它之前。",
                        step.name, producer.name
                    ));
                }
            } else if let Some(consumer) = flow.steps[from + 1..=to]
                .iter()
                .find(|other| other.dependencies().contains(step.id.as_str()))
            {
                return Err(format!(
                    "「{}」依赖此步骤，请先修改它的输入或等待条件。",
                    consumer.name
                ));
            }
            let step = flow.steps.remove(from);
            selected.clone_from(&step.id);
            flow.steps.insert(to, step);
        }
        Edit::Copy(index) => {
            if flow.steps.len() >= 128 {
                return Err("单条流程最多添加 128 个步骤。".into());
            }
            let mut copy = flow.steps[index].clone();
            copy.id = new_id();
            copy.name.push_str(" 副本");
            selected.clone_from(&copy.id);
            flow.steps.insert(index + 1, copy);
        }
        Edit::Remove(index) => {
            let id = &flow.steps[index].id;
            let blocked = flow
                .steps
                .iter()
                .filter(|s| s.dependencies().contains(id.as_str()))
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>();
            if !blocked.is_empty() {
                return Err(format!(
                    "请先修改这些步骤的输入或等待条件：{}",
                    blocked.join("、")
                ));
            }
            flow.steps.remove(index);
            *selected = flow
                .steps
                .get(index.min(flow.steps.len().saturating_sub(1)))
                .map(|s| s.id.clone())
                .unwrap_or_default();
        }
    }
    Ok(())
}

fn picker(ui: &mut Ui<'_>, flow: &mut Flow, selected: &mut String) {
    let key = ("flow.tools", &flow.id);
    if !ui.is_dialog_open(key) {
        return;
    }
    let mut query = ui.local(key, String::new);
    let mut close = false;
    let mut picked = None;
    let t = ui.theme();
    // CPUI's outer dialog also scrolls if it overflows. Reserve the header,
    // search, footer and panel padding before sizing the inner viewport.
    let height = (ui.window_size().1 - 32. - t.spacing * 14. - t.control_height * 3.)
        .clamp(48., 344.);
    if !ui.input().preedit.is_empty() {
        // Let the IME cancel composition before treating Escape as dismissal.
        ui.take_key(Key::Escape);
    }
    #[cfg(test)]
    let mut bounds = [cpui::Rect::default(); 2];
    ui.dialog(key).children(|ui| {
        ui.row().w_fill().items_center().children(|ui| {
            ui.heading("添加步骤");
            ui.spacer();
            let button = ui.button("关闭").icon(IconName::Close).icon_only()
                .aria_label("关闭添加步骤").tooltip("关闭").ghost().response();
            close = button.clicked();
            #[cfg(test)]
            { bounds[0] = button.rect(); }
        });
        ui.text_input(&mut query).w_fill().autofocus().aria_label("搜索工具").placeholder("搜索工具");
        let needle = query.trim().to_lowercase();
        ui.scroll().w_fill().h(height).scrollbar(cpui::Scrollbar::Auto).scrollbar_gutter().children(|ui| {
            ui.column().w_fill().gap(8).children(|ui| {
                use TaskKind::*;
                let mut any = false;
                for (section, kinds) in [
                    ("媒体", &[Some(Repair), Some(Clip), Some(Transcode), Some(Merge), Some(DanmakuConvert), Some(Burn), Some(AudioExtract), Some(HotProgress)][..]),
                    ("投稿与下载", &[Some(Upload), Some(Download)]),
                    ("文件与通知", &[Some(Sync), None]),
                ] {
                    let matching = kinds.iter().copied().filter_map(|kind| {
                        let label = match kind {
                            Some(Sync) => "文件同步",
                            Some(k) => k.label(),
                            None => "发送通知",
                        };
                        let aliases = if kind == Some(Sync) { " 本地同步 webdav 同步 webdav同步" } else { "" };
                        format!("{section}{label}{aliases}").to_lowercase().contains(&needle).then_some((kind,label))
                    }).collect::<Vec<_>>();
                    if matching.is_empty() { continue; }
                    any = true;
                    ui.text(section).text_sm().muted();
                    ui.grid(138.).w_fill().gap(8).children(|ui| {
                        for (kind,label) in matching {
                            ui.key(label, |ui| {
                                if ui.button(label).outline().w_fill().clicked() {
                                    picked = Some(kind);
                                }
                            });
                        }
                    });
                }
                if !any { widgets::hint(ui, "没有匹配的工具。"); }
            });
        });
        ui.separator();
        ui.row().w_fill().justify_end().children(|ui| {
            let cancel = ui.button("取消").icon(IconName::Close).outline().response();
            close |= cancel.clicked();
            #[cfg(test)]
            { bounds[1] = cancel.rect(); }
        });
    });
    #[cfg(test)]
    ui.local_mut("picker.bounds", || bounds, |last| *last = bounds);
    if close || ui.dialog_dismissed(key) {
        picked = None;
    }
    if close || picked.is_some() {
        ui.close_dialog(key);
    }
    if !ui.is_dialog_open(key) { query.clear(); }
    ui.local_mut(key, String::new, |saved| *saved = query);
    if let Some(kind) = picked.filter(|_| flow.steps.len() < 128) {
        *selected = flow.add(kind);
        let (new, previous) = flow.steps.split_last_mut().expect("step added");
        // Do not silently choose one of several possible producers.
        for index in 0..new.inputs.len() {
            let sources = previous
                .iter()
                .filter(|s| new.accepts(index, s.media()))
                .collect::<Vec<_>>();
            if sources.len() > 1 {
                new.inputs[index] = Input::File(String::new());
            } else if let Some(only) = sources.first() {
                new.inputs[index] = Input::Output(only.id.clone());
            } else if matches!(new.inputs[index], Input::Output(_)) {
                new.inputs[index] = Input::Video;
            }
        }
    }
}

fn description(step: &Step, steps: &[Step]) -> String {
    let mut from = step
        .inputs
        .iter()
        .map(|input| match input {
            Input::Video => "录制视频".to_string(),
            Input::Xml => "关联 XML".into(),
            Input::Cover => "直播封面".into(),
            Input::File(name) if name.is_empty() => "待选输入".into(),
            Input::File(_) => "固定路径".into(),
            Input::Output(id) => steps
                .iter()
                .position(|other| other.id == *id)
                .map_or("引用失效".into(), |i| format!("{:02}", i + 1)),
        })
        .collect::<Vec<_>>();
    if from.is_empty() {
        from.push(
            if step.action.kind() == Some(TaskKind::Download) {
                "固定链接"
            } else {
                "通知"
            }
            .into(),
        );
    }
    if !step.after.is_empty() {
        from.push(format!("等待 {} 项", step.after.len()));
    }
    from.join(" + ")
}

fn list(ui: &mut Ui<'_>, flow: &Flow, selected: &mut String) -> Option<Edit> {
    let mut edit = None;
    let t = ui.theme();
    ui.row()
        .w_fill()
        .h(32)
        .items_center()
        .gap(6)
        .children(|ui| {
            ui.text("流程步骤").font_semibold();
            ui.spacer();
            let add = ui
                .button("添加步骤")
                .icon(IconName::Plus)
                .small()
                .outline()
                .disabled(flow.steps.len() >= 128)
                .response();
            if add.clicked() {
                ui.focus(&add);
                ui.open_dialog(("flow.tools", &flow.id));
            }
        });
    if flow.steps.is_empty() {
        widgets::hint(ui, "添加第一个工具，选择要处理的素材。");
    }
    let list_height = pane_height(ui);
    ui.scroll()
        .w_fill()
        .h(list_height)
        .scrollbar(cpui::Scrollbar::Auto)
        .children(|ui| {
            ui.column().w_fill().gap(8).children(|ui| {
                for (index, step) in flow.steps.iter().enumerate() {
                    ui.key(&step.id, |ui| {
                        let active = &step.id == selected;
                        let style = Style::row()
                            .w_fill()
                            .items_center()
                            .p(8)
                            .gap(8)
                            .rounded(t.radius);
                        let style = if active {
                            style.bg(theme::accent_soft(&t)).border(1, t.accent)
                        } else {
                            style.border(1, t.border)
                        };
                        let (_, row) = ui.container(style).children_with_response(|ui| {
                            let handle = ui
                                .button(format!("{:02}", index + 1))
                                .ghost()
                                .small()
                                .aria_label(format!("选择{}，方向键上移或下移", step.name))
                                .tooltip("拖动调整顺序，或用 ↑ ↓ 键移动")
                                .response();
                            if handle.clicked() {
                                selected.clone_from(&step.id);
                            }
                            if ui.drag_source(&handle, || Drag(step.id.clone())) {
                                ui.drag_preview(|ui| {
                                    ui.text(&step.name);
                                });
                            }
                            if index > 0 && ui.key_pressed_on(&handle, Key::Up) {
                                edit = Some(Edit::Move(index, index - 1));
                            }
                            if index + 1 < flow.steps.len() && ui.key_pressed_on(&handle, Key::Down)
                            {
                                edit = Some(Edit::Move(index, index + 1));
                            }
                            ui.column().w_fill().gap(3).children(|ui| {
                                ui.text(if step.name.trim().is_empty() {
                                    "未命名步骤"
                                } else {
                                    &step.name
                                })
                                .font_medium()
                                .w_fill()
                                .truncate();
                                ui.text(description(step, &flow.steps))
                                    .text_sm()
                                    .muted()
                                    .w_fill()
                                    .truncate();
                            });
                            let menu = ui
                                .button("步骤操作")
                                .icon(IconName::More)
                                .ghost()
                                .small()
                                .icon_only()
                                .tooltip("步骤操作")
                                .aria_label(format!("{}的操作", step.name))
                                .response();
                            ui.dropdown_menu(&menu).children(|ui| {
                                if ui.menu_item("复制步骤").clicked() {
                                    edit = Some(Edit::Copy(index));
                                }
                                if index > 0 && ui.menu_item("上移").clicked() {
                                    edit = Some(Edit::Move(index, index - 1));
                                }
                                if index + 1 < flow.steps.len() && ui.menu_item("下移").clicked()
                                {
                                    edit = Some(Edit::Move(index, index + 1));
                                }
                                if ui.menu_item("删除步骤").danger().clicked() {
                                    edit = Some(Edit::Remove(index));
                                }
                            });
                        });
                        if row.clicked() {
                            selected.clone_from(&step.id);
                        }
                        if let Some(Drag(id)) = ui.drop_target::<Drag>(&row).drop()
                            && let Some(from) = flow.steps.iter().position(|s| s.id == id)
                        {
                            edit = Some(Edit::Move(from, index));
                        }
                    });
                }
            });
        });
    edit
}

fn pane_height(ui: &Ui<'_>) -> f32 {
    let height = ui.window_size().1;
    // Preserve a 12 px bottom margin on short windows and allow a little
    // more space above the status bar on taller displays.
    let margin = (height - 720.).clamp(0., 28.);
    (height - 256. - margin).max(310.)
}

fn input_choices(step: &Step, previous: &[Step], index: usize) -> Vec<(Input, String)> {
    let mut options = Vec::new();
    if step.accepts(index, "视频") {
        options.push((Input::Video, "触发素材 · 录制视频".into()));
    }
    if step.accepts(index, "弹幕") {
        options.push((Input::Xml, "触发素材 · 关联 XML".into()));
    }
    for (i, other) in previous.iter().enumerate() {
        if step.accepts(index, other.media()) {
            options.push((
                Input::Output(other.id.clone()),
                format!("{:02} · {} · {}", i + 1, other.name, other.media()),
            ));
        }
    }
    options.push((
        Input::File(String::new()),
        if step.many() && matches!(step.action.kind(), Some(TaskKind::Sync | TaskKind::Webdav)) {
            "固定文件或目录"
        } else {
            "固定文件"
        }
        .into(),
    ));
    options
}

fn fixed_path(ui: &mut Ui<'_>, name: &mut String, key: &str, folder: bool, llc: bool) {
    let token = ("flow.input", key);
    if let Some(path) = ui.file_dialog_result(token).and_then(|paths| paths.first()) {
        *name = path.to_string_lossy().into_owned();
    }
    ui.row().w_fill().gap(6).items_center().children(|ui| {
        ui.text_input(name).w_fill().placeholder(if llc {
            "{stem}-proj.llc 或指定工程文件"
        } else {
            "填写路径或选择文件"
        });
        if ui.button("选择文件").small().outline().clicked() {
            let dialog = if llc {
                FileDialog::open_file().filter("LosslessCut 工程", &["llc"])
            } else {
                FileDialog::open_file()
            };
            ui.show_file_dialog(token, dialog);
        }
        if folder && ui.button("选择目录").small().outline().clicked() {
            ui.show_file_dialog(token, FileDialog::open_folder());
        }
    });
}

mod sync_inputs;

fn inputs(ui: &mut Ui<'_>, id: &str, step: &mut Step, previous: &[Step]) {
    if step.is_sync() { return sync_inputs::show(ui, id, step, previous); }
    let kind = step.action.kind();
    if matches!(kind, None | Some(TaskKind::Download)) {
        return;
    }
    widgets::section_header(ui, "输入", "");
    let many = step.many();
    let mut reorder = None;
    let mut remove = None;
    let len = step.inputs.len();
    for i in 0..len {
        ui.key(("input", i), |ui| {
            let mut choices = input_choices(step, previous, i);
            let input = &mut step.inputs[i];
            let mut selected = match &*input {
                Input::File(_) => Input::File(String::new()),
                other => other.clone(),
            };
            if !choices.iter().any(|(value, _)| value == &selected) {
                choices.push((selected.clone(), "原输入已失效，请重新选择".into()));
                widgets::inline_error(ui, "上游已移除、顺序错误或产物类型不匹配。");
            }
            let label = match kind {
                Some(TaskKind::Burn) if i == 0 => "视频".into(),
                Some(TaskKind::Burn) => "字幕".into(),
                _ if many => format!("输入 {:02}", i + 1),
                _ => "素材".into(),
            };
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text(&label).text_sm().w(58);
                if ui
                    .select(&mut selected, &choices)
                    .aria_label(&label)
                    .w_fill()
                    .changed()
                {
                    *input = selected.clone();
                }
                if many && len > 1 {
                    for (tooltip, icon, to) in [
                        ("上移", IconName::ArrowUp, i.checked_sub(1)),
                        ("下移", IconName::ArrowDown, (i + 1 < len).then_some(i + 1)),
                    ] {
                        if ui
                            .button(tooltip)
                            .icon(icon)
                            .icon_only()
                            .tooltip(tooltip)
                            .small()
                            .ghost()
                            .aria_label(format!("{label}{tooltip}"))
                            .disabled(to.is_none())
                            .clicked()
                        {
                            reorder = to.map(|to| (i, to));
                        }
                    }
                    if ui
                        .button("移除输入")
                        .icon(IconName::Close)
                        .icon_only()
                        .tooltip("移除输入")
                        .small()
                        .ghost()
                        .aria_label(format!("移除{label}"))
                        .clicked()
                    {
                        remove = Some(i);
                    }
                }
            });
            if let Input::File(path) = input {
                fixed_path(
                    ui,
                    path,
                    &format!("{id}.{i}"),
                    matches!(kind, Some(TaskKind::Sync | TaskKind::Webdav)),
                    false,
                );
                if path.trim().is_empty() {
                    widgets::inline_error(ui, "请选择上游产物或填写固定路径。");
                }
            }
        });
    }
    if let Some((i, j)) = reorder {
        step.inputs.swap(i, j);
    }
    if let Some(i) = remove {
        step.inputs.remove(i);
    }
    if many {
        if ui
            .button("添加输入")
            .icon(IconName::Plus)
            .outline()
            .small()
            .clicked()
        {
            step.inputs.push(Input::File(String::new()));
        }
        widgets::hint(ui, "每个输入保留全部产物，按上面的顺序汇总。");
    }
    if kind == Some(TaskKind::Burn) {
        widgets::hint(ui, "视频与字幕按分段顺序一一配对，数量不同时停止处理。");
    }
    if kind == Some(TaskKind::Clip) {
        ui.field("LosslessCut 工程（可选）").children(|ui| {
            fixed_path(
                ui,
                &mut step.clip_project,
                &format!("{id}.llc"),
                false,
                true,
            );
            widgets::hint(
                ui,
                "留空使用手填区间。相对路径从来源视频目录解析，{stem} 代表原文件名。",
            );
        });
    }
}

fn conditions(ui: &mut Ui<'_>, step: &mut Step, previous: &[Step]) {
    ui.separator();
    widgets::section_header(ui, "执行条件与失败处理", "");
    if !previous.is_empty() {
        ui.text("额外等待步骤").text_sm().font_medium();
        let implied = step
            .inputs
            .iter()
            .filter_map(|input| {
                if let Input::Output(id) = input {
                    Some(id.as_str())
                } else {
                    None
                }
            })
            .collect::<BTreeSet<_>>();
        ui.flow().w_fill().gap(12).children(|ui| {
            for (i, producer) in previous.iter().enumerate() {
                let used = implied.contains(producer.id.as_str());
                let mut wait = used || step.after.contains(&producer.id);
                if ui
                    .checkbox(
                        &mut wait,
                        format!(
                            "{:02} · {}{}",
                            i + 1,
                            producer.name,
                            if used { "（输入）" } else { "" }
                        ),
                    )
                    .disabled(used)
                    .changed()
                {
                    if wait {
                        step.after.push(producer.id.clone());
                    } else {
                        step.after.retain(|id| id != &producer.id);
                    }
                }
            }
        });
    }
    ui.grid(320.).w_fill().gap(12).children(|ui| {
        ui.field("执行条件").children(|ui| {
            ui.select(&mut step.gate, &Gate::ALL).w_fill();
        });
        ui.field("失败重试次数").children(|ui| {
            ui.number_input(&mut step.retries, 0..=10).w_fill();
        });
    });
    if step.gate == Gate::Failure && step.dependencies().is_empty() {
        widgets::inline_error(ui, "失败分支需要先选择等待的步骤。");
    }
}

pub(super) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>, flow: &mut Flow, selected: &mut String) {
    if flow.step(selected).is_none() {
        *selected = flow
            .steps
            .first()
            .map(|step| step.id.clone())
            .unwrap_or_default();
    }
    let width = (ui.available_width() * 0.31).clamp(248., 340.);
    ui.row().w_fill().items_start().gap(14).children(|ui| {
        ui.column().w(width).gap(10).children(|ui| {
            let action = widgets::card(ui, |ui| list(ui, flow, selected));
            if let Some(action) = action
                && let Err(e) = edit(flow, selected, action)
            {
                app.async_rt.toast("无法调整步骤", e, ToastTone::Warning);
            }
        });
        ui.column().w_fill().children(|ui| {
            let Some(index) = flow.steps.iter().position(|s| s.id == *selected) else {
                widgets::inset(ui, |ui| {
                    widgets::hint(ui, "选择步骤后，在这里设置输入、工具参数和执行条件。");
                });
                return;
            };
            let id = format!("{}:{}", flow.id, selected);
            let (previous, rest) = flow.steps.split_at_mut(index);
            let step = &mut rest[0];
            ui.key(&id, |ui| {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().items_center().gap(10).children(|ui| {
                        ui.text(format!("{:02} · {}", index + 1, step.action.label()))
                            .font_semibold();
                        ui.text_input(&mut step.name)
                            .aria_label("步骤名称")
                            .placeholder("步骤名称")
                            .w_fill();
                    });
                    let height = pane_height(ui);
                    ui.scroll()
                        .w_fill()
                        .h(height)
                        .scrollbar(cpui::Scrollbar::Auto)
                        .scrollbar_gutter()
                        .children(|ui| {
                            ui.column().w_fill().gap(12).children(|ui| {
                                if !step.action.local() {
                                    widgets::hint(ui, "此步骤当前仅支持模拟，不会执行外部操作。");
                                }
                                if step.is_sync() {
                                    fields::show(ui, app, &id, step, false);
                                    ui.separator();
                                }
                                inputs(ui, &id, step, previous);
                                let xml = match step.inputs.get(1) {
                                    Some(Input::Xml) => true,
                                    Some(Input::File(path)) => extension_lower(path) == "xml",
                                    _ => false,
                                };
                                if !step.is_sync() {
                                    ui.separator();
                                    fields::show(ui, app, &id, step, xml);
                                }
                                conditions(ui, step, previous);
                            });
                        });
                });
            });
        });
    });
    picker(ui, flow, selected);
}

#[cfg(test)]
mod parity;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moving_or_deleting_required_steps_cannot_orphan_an_input_or_wait() {
        let mut flow = Flow::new("依赖检查");
        let repair = flow.add(Some(TaskKind::Repair));
        let captions = flow.add(Some(TaskKind::DanmakuConvert));
        let mut selected = flow.add(Some(TaskKind::Burn));
        let burn = selected.clone();
        let notice = flow.add(None);
        let before = flow.clone();
        for change in [
            Edit::Remove(0),
            Edit::Remove(2),
            Edit::Move(2, 0),
            Edit::Move(2, 3),
        ] {
            assert!(edit(&mut flow, &mut selected, change).is_err());
            assert_eq!(flow, before);
        }
        edit(&mut flow, &mut selected, Edit::Move(0, 1)).unwrap();
        assert_eq!(flow.steps[0].id, captions);
        assert_eq!(flow.steps[1].id, repair);
        assert_eq!(
            flow.step(&burn).unwrap().inputs,
            vec![Input::Output(repair), Input::Output(captions)]
        );
        assert_eq!(flow.step(&notice).unwrap().after, vec![burn]);
    }

    #[test]
    fn duplicate_uses_new_identity_and_preserves_the_original_dependencies() {
        let mut flow = Flow::new("分支");
        flow.add(Some(TaskKind::Repair));
        let mut selected = flow.add(Some(TaskKind::AudioExtract));
        let original = selected.clone();
        edit(&mut flow, &mut selected, Edit::Copy(1)).unwrap();
        assert_ne!(selected, original);
        assert_eq!(flow.steps[2].inputs, flow.steps[1].inputs);
        assert_eq!(flow.steps[2].action, flow.steps[1].action);
        edit(&mut flow, &mut selected, Edit::Remove(2)).unwrap();
        assert_eq!(selected, original);
    }

    #[test]
    fn burn_only_offers_compatible_producers_for_each_input() {
        let mut flow = Flow::new("压制");
        let video = flow.add(Some(TaskKind::Repair));
        let sub = flow.add(Some(TaskKind::DanmakuConvert));
        let audio = flow.add(Some(TaskKind::AudioExtract));
        let burn = flow.add(Some(TaskKind::Burn));
        let has = |idx, id: &String| {
            input_choices(flow.step(&burn).unwrap(), &flow.steps[..3], idx)
                .iter()
                .any(|(source, _)| *source == Input::Output(id.clone()))
        };
        assert!(has(0, &video) && has(1, &sub));
        assert!(!has(1, &video) && !has(0, &sub) && !has(0, &audio) && !has(1, &audio));
    }
}
