use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::forms::{TaskBatchOp, TaskGroup, ToolsTab};
use crate::pages;
use crate::widgets;
use bililiveloom_core::backend::TaskCategory;
use bililiveloom_core::models::*;
use cpui::{Align, FileDialog, IconName, Style, TableColumn, Ui};

enum TaskOp {
    Cancel(String),
    Retry(String),
    Move(String, bool),
}

fn task_source(task: &TaskSnapshot) -> usize {
    if task.flow_run_id.is_some() { return 5; }
    match task.origin.as_deref() {
        Some(origin) if origin.starts_with("订阅 · ") => 3,
        Some(origin) if origin.starts_with("工作台") => 4,
        _ if task.follow_up.is_some() => 4,
        _ if task.automated => 2,
        _ => 1,
    }
}

fn batch_allowed(op: TaskBatchOp, task: &TaskSnapshot) -> bool {
    match op {
        TaskBatchOp::Cancel => !task.status.is_terminal(),
        TaskBatchOp::Retry => task.flow_run_id.is_none() && matches!(task.status, TaskStatus::Failed | TaskStatus::Cancelled),
        TaskBatchOp::Remove => task.status.is_terminal(),
    }
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let (window_w, _) = ui.window_size();
    let compact = window_w < 1250.0;
    let detail_width = if compact { 328.0 } else { 384.0 };
    let tasks = &app.snapshot.tasks;
    let limits = &app.snapshot.settings;
    let mut running = [0usize; TaskCategory::ALL.len()];
    running[TaskCategory::Encode as usize] = usize::from(app.backend.encoding_preview_active());
    for task in tasks.iter().filter(|task| task.status == TaskStatus::Running) {
        running[task.spec.category() as usize] += 1;
    }
    let total = running.iter().sum::<usize>();
    let total_limit = match limits.max_concurrent {
        -1 => "不限".to_owned(),
        cap => cap.to_string(),
    };
    let queue_status = format!("运行 {total}/{total_limit} · 排队 {}", app.snapshot.stats.queued);
    app.tasks.marked.retain(|id| tasks.iter().any(|task| &task.id == id));
    let query = app.tasks.search.trim().to_lowercase();
    let group = app.tasks.group;
    let kind_filter = app.tasks.kind_filter;
    let mut filtered: Vec<&TaskSnapshot> = tasks
        .iter()
        .filter(|t| group.matches(t.status))
        .filter(|t| app.tasks.source_filter == 0 || task_source(t) == app.tasks.source_filter)
        .filter(|t| kind_filter.is_none_or(|k| t.spec.kind() == k))
        .filter(|t| {
            query.is_empty()
                || t.title.to_lowercase().contains(&query)
                || t.id.to_lowercase().contains(&query)
                || t.spec.primary_input().to_lowercase().contains(&query)
                || t.spec.output_path().unwrap_or("").to_lowercase().contains(&query)
                || t.error.as_deref().unwrap_or("").to_lowercase().contains(&query)
                || t.spec.kind().label().contains(&query)
        })
        .collect();
    filtered.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    if app.tasks.selected_id.is_none()
        || !filtered.iter().any(|t| Some(&t.id) == app.tasks.selected_id.as_ref())
    {
        app.tasks.selected_id = filtered.first().map(|t| t.id.clone());
    }
    let selected = app
        .tasks
        .selected_id
        .as_ref()
        .and_then(|id| tasks.iter().find(|t| &t.id == id));
    let unfinished = tasks.iter().filter(|t| t.status.is_terminal()).count();
    let mut op: Option<TaskOp> = None;
    let mut locate_run = None;
    let mut remove_selected = false;
    let mut clear_finished = false;
    let mut open_path: Option<String> = None;
    let mut upload_files: Option<Vec<String>> = None;
    let mut locate_upload = None;
    let mut sync_files: Option<Vec<std::path::PathBuf>> = None;
    let mut create_burn: Option<BurnSpec> = None;
    let mut retool: Option<(ToolsTab, String)> = None;
    let mut retool_encode: Option<EncodeOptions> = None;
    let mut retool_clip_copy = false;
    let mut retool_overwrite = false;
    let mut retool_repair_engine: Option<RepairEngine> = None;
    let mut copy_logs: Option<String> = None;
    let mut copy_path: Option<String> = None;
    let paused = app.backend.queue_paused();
    let mut toggle_pause = false;

    ui.column().fill().px(26).py(20).gap(14).children(|ui| {
        pages::page_header(ui, "任务队列", &queue_status, |ui| {
            if compact && selected.is_some()
                && ui.button(if app.tasks.compact_details { "收起详情" } else { "查看详情" })
                    .outline().small().clicked()
            {
                app.tasks.compact_details = !app.tasks.compact_details;
            }
            let pause_button = ui.button(if paused { "继续队列" } else { "暂停队列" }).small();
            let pause_button = if paused { pause_button.primary() } else { pause_button.outline() };
            if pause_button.clicked() {
                toggle_pause = true;
            }
            if ui.button(format!("清除已结束 ({unfinished})")).icon(IconName::Trash).ghost().small().disabled(unfinished == 0).clicked() {
                clear_finished = true;
            }
        });
        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                let groups = [
                    (TaskGroup::All, "全部状态"),
                    (TaskGroup::Active, "进行中"),
                    (TaskGroup::Finished, "已结束"),
                    (TaskGroup::Queued, "排队中"),
                    (TaskGroup::Running, "处理中"),
                    (TaskGroup::Succeeded, "已完成"),
                    (TaskGroup::Failed, "失败"),
                ];
                ui.select(&mut app.tasks.group, &groups).w(124);
                let kind_options: Vec<(Option<TaskKind>, &str)> = std::iter::once((None, "全部类型"))
                    .chain(TaskKind::ALL.iter().map(|k| (Some(*k), k.label())))
                    .collect();
                ui.select(&mut app.tasks.kind_filter, &kind_options).w(136);
                ui.select(&mut app.tasks.source_filter, &[(0, "全部来源"), (1, "手动"),
                    (5, "自动化流程"), (3, "订阅"), (4, "工作台"), (2, "其他自动任务")]).w(118);
                ui.text_input(&mut app.tasks.search).placeholder("搜索标题、路径、ID、错误…").icon(IconName::Search).w_fill().clearable();
                ui.text(format!("{} / {}", filtered.len(), tasks.len())).text_sm().muted();
            });
            ui.flow().gap(6).items_center().children(|ui| {
                if ui.button("选择筛选结果").outline().small().disabled(filtered.is_empty()).clicked() {
                    app.tasks.marked.extend(filtered.iter().map(|task| task.id.clone()));
                }
                if let Some(task) = &selected {
                    let marked = app.tasks.marked.contains(&task.id);
                    if ui.button(if marked { "取消选择当前任务" } else { "选择当前任务" })
                        .outline().small().clicked()
                    {
                        if marked { app.tasks.marked.remove(&task.id); }
                        else { app.tasks.marked.insert(task.id.clone()); }
                    }
                }
                if ui.button("取消全选").ghost().small().disabled(app.tasks.marked.is_empty()).clicked() {
                    app.tasks.marked.clear();
                }
                for (operation, label) in [(TaskBatchOp::Cancel, "批量取消"), (TaskBatchOp::Retry, "批量重试"),
                    (TaskBatchOp::Remove, "清理所选")]
                {
                    let ids: Vec<_> = tasks.iter().filter(|t| app.tasks.marked.contains(&t.id) && batch_allowed(operation, t))
                        .map(|t| t.id.clone()).collect();
                    if ui.button(format!("{label} ({})", ids.len())).outline().small()
                        .disabled(ids.is_empty()).clicked()
                    {
                        app.tasks.batch = Some((operation, ids));
                        ui.open_dialog("tasks.batch.confirm");
                    }
                }
            });
        });

        ui.row().w_fill().h_fill().gap(14).items_start().children(|ui| {
            let t = ui.theme();
            ui.container(
                Style::column()
                    .w_fill()
                    .h_fill()
                    .min_h(300.0)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded(t.radius_lg)
                    .overflow_hidden(),
            )
            .children(|ui| {
                if filtered.is_empty() {
                    ui.container(Style::column().w_fill().h_fill().items_center().justify_center().p(24)).children(|ui| {
                        if tasks.is_empty() {
                            widgets::empty_block(ui, IconName::Layers, "还没有任务", "从工作台或媒体处理提交任务，它们会按顺序出现在这里。", None);
                        } else {
                            widgets::empty_block(ui, IconName::Search, "没有符合条件的任务", "换一个关键词、类型或状态筛选。", None);
                        }
                    });
                } else {
                    let columns = [
                        TableColumn::new("任务"),
                        TableColumn::new("状态与名额").w(190),
                        TableColumn::new("进度").w(70).align(Align::End),
                        TableColumn::new("创建时间").w(106).align(Align::End),
                    ];
                    let mut sel_idx = filtered
                        .iter()
                        .position(|t| Some(&t.id) == app.tasks.selected_id.as_ref());
                    let table = ui.table(&columns, filtered.len()).h_fill().selected(&mut sel_idx).row_height(42.0);
                    table.show(|row, i| {
                        let task = filtered[i];
                        let prefix = if task.origin.as_deref().is_some_and(|source| source.starts_with("订阅 · ")) {
                            "订阅 · "
                        } else if task.automated {
                            "自动 · "
                        } else {
                            ""
                        };
                        let selected_prefix = if app.tasks.marked.contains(&task.id) { "✓ " } else { "" };
                        row.text(format!("{selected_prefix}{prefix}{}", task.title));
                        let category = task.spec.category();
                        let (label, color) = match task.status {
                            TaskStatus::Queued if task.needs_confirmation => ("待确认".to_owned(), t.warning),
                            TaskStatus::Queued => (task.stage.clone(), t.muted_foreground),
                            TaskStatus::Running => (format!("{}中 {}/{}", category.label(),
                                running[category as usize], category.limit(limits)), t.accent),
                            TaskStatus::Succeeded => ("已完成".to_owned(), t.success),
                            TaskStatus::Failed => ("失败".to_owned(), t.danger),
                            TaskStatus::Cancelled => ("已取消".to_owned(), t.muted_foreground),
                        };
                        row.text(label).text_color(color);
                        let pct = if task.status == TaskStatus::Succeeded { 100 } else { (task.progress * 100.0).round() as i32 };
                        row.text(format!("{pct}%")).muted();
                        row.text(widgets::short_time(task.created_at)).muted();
                    });
                    if let Some(i) = sel_idx {
                        app.tasks.selected_id = Some(filtered[i].id.clone());
                    }
                }
            });

            if compact && !app.tasks.compact_details { return; }
            let Some(task) = selected else { return };
            let t = ui.theme();
            ui.container(
                Style::column()
                    .w(detail_width)
                    .h_fill()
                    .min_h(300.0)
                    .p(16)
                    .gap(10)
                    .bg(t.surface)
                    .border(1, t.border)
                    .rounded(t.radius_lg)
                    .overflow_hidden(),
            )
            .children(|ui| {
                ui.row().w_fill().items_start().gap(8).children(|ui| {
                    ui.column().w_fill().gap(3).children(|ui| {
                        ui.heading(&task.title);
                        let origin = task.origin.as_deref().map(|o| format!(" · 来源：{o}")).unwrap_or_default();
                        ui.text(format!("{} · {}{}", task.spec.kind().label(), widgets::full_time(task.created_at), origin)).text_sm().muted();
                        if let Some(run) = &task.flow_run_id {
                            if ui.button("查看流程运行").outline().small().clicked() { locate_run = Some(run.clone()); }
                        }
                    });
                    widgets::badge(ui, task.status.label(), status_tone(task.status));
                });
                ui.progress(task.progress).w_fill();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text(format!("{:.0}%", task.progress * 100.0)).text_sm().font_medium();
                    ui.text(&task.stage).text_sm().muted().w_fill().truncate();
                });
                if !task.status.is_terminal() {
                    let category = task.spec.category();
                    ui.text(format!("{} {}/{}", category.label(),
                        running[category as usize], category.limit(limits))).text_sm().muted();
                }
                if task.status == TaskStatus::Running && !task.stage.contains("预计剩余") {
                    ui.text("速度与剩余时间未知").text_sm().muted();
                }
                if let Some(err) = &task.error {
                    ui.alert(err).title("任务失败原因").danger();
                }
                if let Some(next) = &task.follow_up {
                    widgets::badge(ui, format!("成功后自动创建：{}", next.kind().label()), widgets::Tone::Accent);
                }
                ui.flow().gap(6).items_center().children(|ui| {
                    match task.status {
                        TaskStatus::Queued => {
                            if task.needs_confirmation {
                                if ui.button("确认执行…").icon(IconName::Play).outline().small().clicked() {
                                    app.confirm_held_task = Some(task.id.clone());
                                }
                            } else {
                                if ui.button("提前").icon(IconName::ArrowUp).outline().small().clicked() { op = Some(TaskOp::Move(task.id.clone(), true)); }
                                if ui.button("延后").icon(IconName::ArrowDown).outline().small().clicked() { op = Some(TaskOp::Move(task.id.clone(), false)); }
                            }
                            if ui.button("取消").icon(IconName::Stop).danger().small().clicked() { op = Some(TaskOp::Cancel(task.id.clone())); }
                        }
                        TaskStatus::Running => {
                            if ui.button("取消任务").icon(IconName::Stop).danger().small().clicked() { op = Some(TaskOp::Cancel(task.id.clone())); }
                        }
                        _ => {
                            if task.flow_run_id.is_none() && ui.button("重新运行").icon(IconName::RotateCcw).outline().small().clicked() { op = Some(TaskOp::Retry(task.id.clone())); }
                            if ui.button("移除记录").icon(IconName::Trash).ghost().small().clicked() { remove_selected = true; }
                            if ui.button("导出诊断").icon(IconName::Download).ghost().small().clicked() {
                                ui.show_file_dialog(
                                    "tasks.diag_export",
                                    FileDialog::save_file().title("导出任务诊断报告").file_name(format!("blt-diagnostic-{}.json", &task.id[..8.min(task.id.len())])).filter("JSON 报告", &["json"]),
                                );
                            }
                        }
                    }
                });
                ui.separator();
                let (input_name, input_dir) = split_path(task.spec.primary_input());
                ui.column().w_fill().gap(1).children(|ui| {
                    ui.text("输入").text_sm().muted();
                    ui.text(input_name).text_sm().font_medium().w_fill().truncate();
                    if !input_dir.is_empty() {
                        ui.text(input_dir).text_sm().mono().muted().w_fill().truncate();
                    }
                });
                if !task.outputs.is_empty() {
                    ui.text(format!("输出 · {} 个文件", task.outputs.len())).text_sm().muted();
                    for output in &task.outputs {
                        let (name, dir) = split_path(output);
                        let exists = std::path::Path::new(output).exists();
                        ui.container(Style::column().w_fill().gap(3).p(8).bg(theme_inset(&t)).rounded(t.radius_sm)).children(|ui| {
                            ui.row().w_fill().gap(5).items_center().children(|ui| {
                                ui.column().w_fill().gap(1).children(|ui| {
                                    ui.text(name).text_sm().font_medium().w_fill().truncate();
                                    if !dir.is_empty() {
                                        ui.text(dir).text_sm().mono().muted().w_fill().truncate();
                                    }
                                });
                                if ui.button("复制路径").icon(IconName::Copy).ghost().small().clicked() {
                                    copy_path = Some(output.clone());
                                }
                                if ui.button("打开位置").icon(IconName::FolderOpen).outline().small().disabled(!exists).clicked() {
                                    open_path = Some(output.clone());
                                }
                            });
                        });
                    }
                } else if let Some(out) = task.spec.output_path().filter(|p| !p.trim().is_empty()) {
                    let (name, dir) = split_path(out);
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.text(if task.status == TaskStatus::Running { "正在写入" } else { "预期输出（完成后出现）" }).text_sm().muted();
                        ui.text(&name).text_sm().font_medium().w_fill().truncate();
                        if !dir.is_empty() {
                            ui.text(&dir).text_sm().mono().muted().w_fill().truncate();
                        }
                    });
                    ui.row().w_fill().gap(6).children(|ui| {
                        if ui.button("复制输出路径").icon(IconName::Copy).ghost().small().clicked() {
                            copy_path = Some(out.to_string());
                        }
                        let dir_exists = !dir.is_empty() && std::path::Path::new(&dir).is_dir();
                        if ui.button("打开输出目录").icon(IconName::FolderOpen).ghost().small().disabled(!dir_exists).clicked() {
                            open_path = Some(dir.clone());
                        }
                    });
                }
                if matches!(&task.spec, TaskSpec::Upload(_)) && ui.button("投稿记录").small().outline().clicked() {
                    locate_upload = Some(task.id.clone());
                }
                if task.status == TaskStatus::Succeeded {
                    ui.flow().gap(6).children(|ui| {
                        let local_outputs: Vec<_> = task.outputs.iter().map(std::path::PathBuf::from)
                            .filter(|path| path.is_file()).collect();
                        if !local_outputs.is_empty()
                            && ui.button("送去同步").icon(IconName::Folder).outline().small().clicked()
                        {
                            sync_files = Some(local_outputs);
                        }
                        match &task.spec {
                            TaskSpec::Burn(spec) => {
                                if ui.button("再压一份").icon(IconName::Film).outline().small().clicked() {
                                    create_burn = Some(spec.clone());
                                }
                                if ui.button("送去上传").icon(IconName::Upload).primary().small().clicked() {
                                    upload_files = Some(task.outputs.clone());
                                }
                            }
                            TaskSpec::Transcode(spec) => {
                                if ui.button("送去上传").icon(IconName::Upload).primary().small().clicked() {
                                    upload_files = Some(task.outputs.clone());
                                }
                                if ui.button("用相同参数再转码").icon(IconName::Refresh).outline().small().clicked() {
                                    retool = Some((ToolsTab::Transcode, spec.input.clone()));
                                    retool_encode = Some(spec.encode.clone());
                                    retool_overwrite = spec.overwrite;
                                }
                            }
                            TaskSpec::AudioExtract(spec) => {
                                if ui.button("打开音频") .icon(IconName::FolderOpen).outline().small().clicked() {
                                    open_path = task.outputs.first().cloned();
                                }
                                let _ = spec;
                            }
                            TaskSpec::Clip(spec) => {
                                if ui.button("用相同素材再切片").icon(IconName::Scissors).outline().small().clicked() {
                                    retool = Some((ToolsTab::Clip, spec.input.clone()));
                                    retool_clip_copy = spec.encode.is_none();
                                    retool_encode = spec.encode.clone();
                                    retool_overwrite = spec.overwrite;
                                }
                            }
                            TaskSpec::DanmakuConvert(spec) => {
                                if ui.button("继续生成高能进度").icon(IconName::Flame).outline().small().clicked() {
                                    retool = Some((ToolsTab::HotProgress, spec.input.clone()));
                                    retool_overwrite = spec.overwrite;
                                }
                            }
                            TaskSpec::Repair(spec) => {
                                if ui.button("用相同素材再修复").icon(IconName::Wrench).outline().small().clicked() {
                                    retool = Some((ToolsTab::Repair, spec.input.clone()));
                                    retool_overwrite = spec.overwrite;
                                    retool_repair_engine = Some(spec.engine);
                                }
                            }
                            TaskSpec::Download(_) | TaskSpec::Sync(_) => {
                                if !task.outputs.is_empty() {
                                    if ui.button("打开输出位置").icon(IconName::FolderOpen).outline().small().clicked() {
                                        open_path = task.outputs.first().cloned();
                                    }
                                }
                            }
                            _ => {}
                        }
                    });
                }
                ui.separator();
                ui.row().w_fill().items_center().children(|ui| {
                    ui.text("运行日志").text_sm().muted();
                    ui.spacer();
                    if !task.logs.is_empty() {
                        if ui.button("复制日志").icon(IconName::Copy).ghost().small()
                            .tooltip("复制当前原始日志，可能包含本地路径").clicked() {
                            copy_logs = Some(task.logs.join("\n"));
                        }
                    }
                });
                ui.container(Style::column().w_fill().h_fill().min_h(110.0).p(10).bg(theme_inset(&t)).rounded(t.radius)).children(|ui| {
                    ui.scroll().fill().stick_to_end().children(|ui| {
                        ui.column().w_fill().gap(3).children(|ui| {
                            for line in task.logs.iter().rev().take(120).collect::<Vec<_>>().into_iter().rev() {
                                let is_error = line.contains("失败") || line.contains("Error") || line.contains("error");
                                if is_error {
                                    ui.text(line.clone()).text_sm().mono().w_fill().text_color(t.danger);
                                } else {
                                    ui.text(line.clone()).text_sm().mono().w_fill();
                                }
                            }
                        });
                    });
                });
            });
        });
    });

    if let Some((operation, ids)) = app.tasks.batch.clone() {
        let dialog = "tasks.batch.confirm";
        let label = match operation {
            TaskBatchOp::Cancel => "取消任务",
            TaskBatchOp::Retry => "重试任务",
            TaskBatchOp::Remove => "清理任务记录",
        };
        let confirmed = ui.alert_dialog(dialog, format!("{label}（{} 个）", ids.len()))
            .description("按选中的任务处理。任务状态发生变化时会逐项校验。")
            .cancel("返回").confirm(label).confirmed();
        if confirmed {
            app.tasks.batch = None;
            app.async_rt.spawn(app.backend.clone(), "tasks.batch", false, None, move |backend| {
                let mut errors = Vec::new();
                for id in &ids {
                    let result = match operation {
                        TaskBatchOp::Cancel => backend.cancel_task(id),
                        TaskBatchOp::Retry => backend.retry_task(id).map(|_| ()),
                        TaskBatchOp::Remove => backend.remove_task(id),
                    };
                    if let Err(error) = result { errors.push(format!("{id} {error}")); }
                }
                if errors.is_empty() {
                    Ok(crate::async_rt::Payload::None)
                } else {
                    Err(format!("完成 {} 项，失败 {} 项。{}",
                        ids.len() - errors.len(), errors.len(), errors.into_iter().take(3).collect::<Vec<_>>().join(" / ")))
                }
            });
        } else if !ui.is_dialog_open(dialog) {
            app.tasks.batch = None;
        }
    }
    if clear_finished {
        app.confirm_clear_tasks = true;
    }
    if toggle_pause {
        app.backend.set_queue_paused(!paused);
        app.async_rt.toast(
            if paused { "队列已继续" } else { "队列已暂停" },
            if paused { "排队中的任务会按并发上限继续启动".to_string() } else { "运行中的任务继续完成；排队任务保留在原位".to_string() },
            ToastTone::Info,
        );
    }
    if remove_selected {
        if let Some(id) = app.tasks.selected_id.clone() {
            app.confirm_task_remove = Some(id);
        }
    }
    if let Some(path) = open_path {
        if let Err(err) = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&path)) {
            app.async_rt.toast("无法打开位置", err, ToastTone::Warning);
        }
    }
    if let Some(text) = copy_logs {
        ui.copy_text(text);
        app.async_rt.toast("日志已复制到剪贴板", "", ToastTone::Info);
    }
    if let Some(text) = copy_path {
        ui.copy_text(text);
        app.async_rt.toast("路径已复制到剪贴板", "", ToastTone::Info);
    }
    let upload_title = upload_files.as_ref().and_then(|_| selected.map(|task| task.title.clone()));
    if let Some(spec) = create_burn {
        app.create.tab = crate::forms::CreateTab::Ffmpeg;
        app.use_in_create(&spec.input, Some(&spec.subtitle));
        app.create.encode = spec.encode;
        app.create.danmaku = spec.danmaku;
        app.create.subtitle_offset = spec.subtitle_offset_seconds;
        app.create.trim_enabled = spec.trim_duration.is_some();
        app.create.trim_start = spec.trim_start;
        if let Some(d) = spec.trim_duration { app.create.trim_duration = d; }
        app.create.fonts_dir = spec.fonts_dir;
    }
    if let Some((tab, input)) = retool {
        app.use_in_tools(tab, &input);
        // Reopening a tool starts from the finished task's overwrite preference
        // and, for repair, its engine instead of the form's previous defaults.
        app.tools.apply_retool_defaults(retool_overwrite, retool_repair_engine);
        if let Some(encode) = retool_encode {
            match tab {
                ToolsTab::Transcode => app.tools.encode = encode,
                ToolsTab::Clip => {
                    app.tools.clip_encode = encode;
                    app.tools.clip_reencode = !retool_clip_copy;
                }
                _ => {}
            }
        }
    }
    if let Some(outputs) = upload_files {
        let files = outputs.into_iter().filter(|p| std::path::Path::new(p).is_file()).collect();
        app.use_files_in_upload(files, upload_title);
    }
    if let Some(files) = sync_files {
        app.publish.sync_editor = None;
        app.publish.add_sync_sources(files);
        app.publish.tab = crate::forms::PublishTab::Sync;
        app.navigate(crate::app::Page::Publish);
    }
    if let Some(id) = locate_upload { app.open_upload_record(id); }
    if let Some(id) = locate_run { super::flows::locate(app,id); }
    if let Some(op) = op {
        match op {
            TaskOp::Cancel(id) => {
                if let Err(err) = app.backend.cancel_task(&id) {
                    app.async_rt.toast("无法取消任务", err, ToastTone::Warning);
                }
            }
            TaskOp::Retry(id) => match app.backend.retry_task(&id) {
                Ok(task) => {
                    app.tasks.selected_id = Some(task.id);
                    app.async_rt.toast("已创建新的重试任务", "", ToastTone::Success);
                }
                Err(err) => app.async_rt.toast("无法重新运行任务", err, ToastTone::Warning),
            },
            TaskOp::Move(id, up) => {
                if let Err(err) = app.backend.move_queued_task(&id, up) {
                    app.async_rt.toast("无法调整队列顺序", err, ToastTone::Warning);
                }
            }
        }
    }
}

pub(super) fn status_tone(status: TaskStatus) -> widgets::Tone {
    match status {
        TaskStatus::Queued | TaskStatus::Cancelled => widgets::Tone::Neutral,
        TaskStatus::Running => widgets::Tone::Accent,
        TaskStatus::Succeeded => widgets::Tone::Success,
        TaskStatus::Failed => widgets::Tone::Danger,
    }
}

fn theme_inset(t: &cpui::Theme) -> cpui::Color {
    t.background.mix(t.foreground, 0.03)
}

fn split_path(path: &str) -> (String, String) {
    let p = std::path::Path::new(path);
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string());
    let dir = p
        .parent()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (name, dir)
}
