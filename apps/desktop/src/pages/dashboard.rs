use crate::app::{DesktopApp, Page};
use crate::async_rt::Payload;
use crate::forms::{AutomationTab, LiveTab, SettingsTab, TaskGroup};
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use chrono::NaiveDate;
use cpui::{IconName, Style, Ui};

enum DashAction {
    None,
    AddRoom,
    StartRoom(u32),
    StopRoom(u32),
    OpenTask(String),
    OpenSession(String),
}

/// Seven local calendar days ending at `today` (oldest first), counting tasks
/// created on each day. Keeps all buckets present so the chart has a stable shape.
fn seven_day_task_activity(tasks: &[TaskSnapshot], today: NaiveDate) -> Vec<(NaiveDate, usize)> {
    let mut days: Vec<(NaiveDate, usize)> = (0..7)
        .rev()
        .map(|offset| (today - chrono::Duration::days(offset), 0))
        .collect();
    for task in tasks {
        let date = task.created_at.with_timezone(&chrono::Local).date_naive();
        if let Some((_, count)) = days.iter_mut().find(|(day, _)| *day == date) {
            *count += 1;
        }
    }
    days
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let mut action = DashAction::None;
    let mut navigate: Option<Page> = None;
    let mut automation_tab: Option<AutomationTab> = None;
    let mut settings_tab: Option<SettingsTab> = None;
    let mut clear_error = false;
    let mut open_failed = false;

    let snapshot = app.snapshot.clone();
    let engine_label = match snapshot.settings.recorder_engine {
        RecorderEngine::Ffmpeg => "FFmpeg",
        RecorderEngine::Bililive => "录播姬",
    };
    let stats = snapshot.stats.clone();
    let tools_missing: Vec<String> = ["ffmpeg", "danmaku", "recorder", "biliup"]
        .iter()
        .filter(|k| !snapshot.tools.available(k))
        .filter_map(|k| snapshot.tools.get(k).map(|t| t.label.clone()))
        .collect();
    let mut rooms: Vec<(RecorderRoom, Option<LiveRoomInfo>)> = snapshot
        .recorder
        .rooms
        .iter()
        .cloned()
        .map(|room| {
            let info = snapshot
                .room_cache
                .iter()
                .find(|(id, _)| *id == room.room_id)
                .map(|(_, i)| i.clone());
            (room, info)
        })
        .collect();
    rooms.sort_by_key(|(r, info)| {
        (
            !r.is_recording,
            !(r.is_streaming || info.as_ref().is_some_and(|i| i.live_status == 1)),
            !r.auto_record,
            r.room_id,
        )
    });
    let tasks = snapshot.tasks.clone();
    let today = chrono::Local::now().date_naive();
    let task_activity = seven_day_task_activity(&tasks, today);
    let task_activity_max = task_activity.iter().map(|(_, count)| *count).max().unwrap_or(0).max(1);
    let mut active_tasks: Vec<TaskSnapshot> = tasks.iter().filter(|t| !t.status.is_terminal()).cloned().collect();
    active_tasks.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let mut finished_tasks: Vec<TaskSnapshot> = tasks.iter().filter(|t| t.status.is_terminal()).cloned().collect();
    finished_tasks.sort_by(|a, b| b.finished_at.unwrap_or(b.created_at).cmp(&a.finished_at.unwrap_or(a.created_at)));
    // Failures deserve attention even when newer successful tasks exist.
    finished_tasks.sort_by_key(|t| t.status != TaskStatus::Failed);
    let mut sessions = snapshot.live.sessions.clone();
    sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    let recent_sessions: Vec<LiveSession> = sessions.into_iter().take(3).collect();

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "概览", app.page.subtitle(), |ui| {
            if ui.button("新建压制").icon(IconName::Plus).primary().clicked() {
                navigate = Some(Page::Create);
            }
            if ui.button("直播录制").icon(IconName::Video).outline().clicked() {
                navigate = Some(Page::Live);
            }
        });

        if let Some(err) = snapshot.state_error.clone() {
            ui.alert(&err).title("后台状态提示").warning();
            if ui.button("知道了").small().ghost().clicked() {
                clear_error = true;
            }
        }
        if !tools_missing.is_empty() {
            ui.alert(format!("尚未找到：{}。依赖它们的任务暂时不能运行；可在设置中指定路径，或把工具放到程序旁的 tools 目录。", tools_missing.join("、"))).title("有引擎未就绪").warning();
            if ui.button("检查工具路径").icon(IconName::Wrench).outline().small().clicked() {
                navigate = Some(Page::Settings);
                settings_tab = Some(SettingsTab::Tools);
            }
        }

        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(24).items_start().children(|ui| {
                widgets::stat_cell(ui, "活跃录制", stats.active_recordings, &format!("{} 个直播间受管", snapshot.recorder.rooms.len()), (stats.active_recordings > 0).then(|| theme::live_color(&ui.theme())));
                widgets::stat_cell(ui, "处理队列", format!("{} 运行 · {} 排队", stats.running, stats.queued), &format!("并发上限 {}", snapshot.settings.max_concurrent), None);
                widgets::stat_cell(ui, "已完成任务", stats.completed, &format!("{} 个任务失败，可在队列里重试", stats.failed), None);
                widgets::stat_cell(ui, "录制产物", human_size(stats.recorded_bytes), &format!("{} 场直播 · {}", stats.recordings, human_duration(stats.recordings_duration)), None);
            });
        });

        ui.row().w_fill().gap(16).items_start().children(|ui| {
            // ---- Main column ----
            ui.column().w_fill().gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "近 7 天任务活动", "按本地日期统计当前保留任务的新建数（含运行中、排队与已结束）");
                    for (date, count) in &task_activity {
                        let label = if *date == today { format!("{} 今日", date.format("%m-%d")) } else { date.format("%m-%d").to_string() };
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(label).text_sm().muted().w(72);
                            ui.progress(*count as f64 / task_activity_max as f64).w_fill();
                            ui.text(format!("{count}")).text_sm().muted().w(24);
                        });
                    }
                });

                widgets::card(ui, |ui| {
                    ui.row().w_fill().items_center().gap(10).children(|ui| {
                        let t = ui.theme();
                        if snapshot.recorder.running {
                            widgets::dot(ui, theme::live_color(&t), 9.0);
                        } else {
                            widgets::dot(ui, t.muted_foreground, 9.0);
                        }
                        ui.heading("直播录制");
                        if snapshot.recorder.running {
                            widgets::badge(ui, format!("{engine_label} 运行中"), widgets::Tone::Success);
                        } else if snapshot.recorder.error.is_some() {
                            widgets::badge(ui, format!("{engine_label} 启动失败"), widgets::Tone::Danger);
                        } else {
                            widgets::badge(ui, format!("{engine_label} 自动启动中"), widgets::Tone::Neutral);
                        }
                        ui.spacer();
                        if snapshot.recorder.running {
                            if ui.button("管理直播间").icon(IconName::ArrowRight).ghost().small().clicked() {
                                navigate = Some(Page::Live);
                            }
                        } else if ui.button("直播录制设置").icon(IconName::Settings).ghost().small().clicked() {
                            navigate = Some(Page::Settings);
                            settings_tab = Some(SettingsTab::Recorder);
                        }
                    });

                    if snapshot.recorder.running {
                        if let Some(err) = snapshot.recorder.error.clone() {
                            ui.alert(&err).title("录制引擎提示").warning();
                        }
                        if rooms.is_empty() {
                            widgets::hint(ui, "录播姬已就绪，还没有直播间。粘贴 B 站直播间号或链接，添加后会自动检查开播状态。");
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                ui.text_input(&mut app.live.add_room_input).placeholder("直播间号或 https://live.bilibili.com/5440").w_fill();
                                ui.switch(&mut app.live.auto_record, "自动录制");
                                let busy = app.async_rt.is_pending("live.add_room");
                                if ui.button(if busy { "添加中…" } else { "添加直播间" }).icon(IconName::Plus).primary().disabled(busy).clicked() {
                                    action = DashAction::AddRoom;
                                }
                            });
                        } else {
                            let total = rooms.len();
                            for (room, info) in rooms.iter().take(4) {
                                ui.container(Style::row().w_fill().py(6).gap(10).items_center()).children(|ui| {
                                    let t = ui.theme();
                                    let live_now = room.is_streaming || info.as_ref().is_some_and(|i| i.live_status == 1);
                                    if room.is_recording {
                                        widgets::dot(ui, theme::live_color(&t), 9.0);
                                    } else if live_now {
                                        widgets::dot(ui, theme::calm_color(&t), 8.0);
                                    } else {
                                        widgets::dot(ui, t.muted_foreground, 7.0);
                                    }
                                    ui.column().w_fill().gap(1).children(|ui| {
                                        ui.row().gap(8).items_center().children(|ui| {
                                            let name = if !room.name.trim().is_empty() {
                                                room.name.clone()
                                            } else if let Some(i) = info {
                                                i.uname.clone()
                                            } else {
                                                room.display_name()
                                            };
                                            ui.text(format!("{name} · {}", room.room_id)).font_medium();
                                            if room.is_recording {
                                                widgets::badge(ui, "录制中", widgets::Tone::Live);
                                            } else if live_now {
                                                widgets::badge(ui, "直播中", widgets::Tone::Accent);
                                            } else {
                                                widgets::badge(ui, "未开播", widgets::Tone::Neutral);
                                            }
                                            if room.auto_record {
                                                ui.badge("自动录制");
                                            }
                                        });
                                        let title = info
                                            .as_ref()
                                            .map(|i| i.title.clone())
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| room.title.clone());
                                        ui.text(if title.is_empty() { "尚未获取标题，稍后自动刷新".into() } else { title }).text_sm().muted().truncate();
                                    });
                                    let busy_start = app.async_rt.is_pending(&format!("live.room.start.{}", room.room_id));
                                    let busy_stop = app.async_rt.is_pending(&format!("live.room.stop.{}", room.room_id));
                                    if room.is_recording {
                                        if ui.button("停止").small().outline().disabled(busy_stop).clicked() {
                                            action = DashAction::StopRoom(room.room_id);
                                        }
                                    } else if ui.button("开始录制").small().outline().disabled(busy_start).clicked() {
                                        action = DashAction::StartRoom(room.room_id);
                                    }
                                });
                            }
                            if total > 4 {
                                if ui.button(format!("查看全部 {total} 个直播间")).icon(IconName::ArrowRight).ghost().small().clicked() {
                                    navigate = Some(Page::Live);
                                }
                            }
                        }
                    } else {
                        widgets::hint(ui, format!("当前录制引擎：{engine_label}。应用启动和保存录制设置后会自动运行，不再需要全局“启动”开关；可在“设置 → 直播录制”切换 FFmpeg / 录播姬并配置 WebHook。"));
                        let (engine_ready, missing) = match snapshot.settings.recorder_engine {
                            RecorderEngine::Ffmpeg => (snapshot.tools.available("ffmpeg"), "ffmpeg.exe"),
                            RecorderEngine::Bililive => (snapshot.tools.available("recorder"), "BililiveRecorder.Cli.exe（v2）"),
                        };
                        ui.row().gap(8).items_center().children(|ui| {
                            if ui.button("打开直播录制设置").icon(IconName::Settings).outline().clicked() {
                                navigate = Some(Page::Settings);
                                settings_tab = Some(SettingsTab::Recorder);
                            }
                            if !engine_ready {
                                let warn = ui.theme().warning;
                                ui.text(format!("未找到 {missing}，请在 设置 → 工具与引擎 配置")).text_sm().text_color(warn);
                            }
                        });
                    }
                });

                widgets::card(ui, |ui| {
                    ui.row().w_fill().items_center().children(|ui| {
                        ui.heading("任务动态");
                        if stats.failed > 0 {
                            widgets::badge(ui, format!("{} 个失败", stats.failed), widgets::Tone::Danger);
                            if ui.button("查看失败").small().ghost().clicked() {
                                open_failed = true;
                            }
                        }
                        ui.spacer();
                        if ui.button("打开任务队列").icon(IconName::ArrowRight).ghost().small().clicked() {
                            navigate = Some(Page::Tasks);
                        }
                    });
                    if active_tasks.is_empty() && finished_tasks.is_empty() {
                        widgets::hint(ui, "队列空闲。把一个视频和 XML 弹幕放进创作台，或从媒体工具选择一项处理。");
                        ui.row().gap(8).children(|ui| {
                            if ui.button("去创作台").icon(IconName::Film).outline().small().clicked() {
                                navigate = Some(Page::Create);
                            }
                            if ui.button("打开媒体工具").icon(IconName::Wrench).ghost().small().clicked() {
                                navigate = Some(Page::Tools);
                            }
                        });
                    } else {
                        for task in active_tasks.iter().take(3) {
                            ui.column().w_fill().gap(4).children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    widgets::badge(ui, if task.status == TaskStatus::Running { "处理中" } else { "排队中" }, widgets::Tone::Accent);
                                    ui.text(&task.title).font_medium().w_fill().truncate();
                                    ui.text(format!("{:.0}%", task.progress * 100.0)).text_sm().muted();
                                    if ui.button("查看").small().ghost().clicked() {
                                        action = DashAction::OpenTask(task.id.clone());
                                    }
                                });
                                ui.progress(task.progress).w_fill();
                                ui.text(&task.stage).text_sm().muted().truncate();
                            });
                        }
                        if active_tasks.is_empty() && !finished_tasks.is_empty() {
                            widgets::hint(ui, "现在没有运行中的任务。下面是最近结束的记录。");
                        }
                        for task in finished_tasks.iter().take(if active_tasks.is_empty() { 4 } else { 3 }) {
                            ui.container(Style::row().w_fill().py(5).gap(8).items_center()).children(|ui| {
                                let t = ui.theme();
                                let (tone, color) = match task.status {
                                    TaskStatus::Succeeded => ("已完成", t.success),
                                    TaskStatus::Failed => ("失败", t.danger),
                                    TaskStatus::Cancelled => ("已取消", t.muted_foreground),
                                    _ => ("进行中", t.accent),
                                };
                                widgets::dot(ui, color, 7.0);
                                ui.text(&task.title).w_fill().truncate();
                                ui.text(tone).text_sm().muted();
                                let when = task.finished_at.unwrap_or(task.created_at);
                                ui.text(widgets::ago(when)).text_sm().muted();
                                if ui.button("详情").small().ghost().clicked() {
                                    action = DashAction::OpenTask(task.id.clone());
                                }
                            });
                        }
                    }
                });
            });

            // ---- Right rail ----
            ui.column().w(340.0).gap(16).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "引擎与联动", "缺失的引擎会阻塞对应流程");
                    for key in ["ffmpeg", "danmaku", "recorder", "biliup"] {
                        if let Some(tool) = snapshot.tools.get(key) {
                            ui.row().w_fill().items_center().gap(8).children(|ui| {
                                ui.text(&tool.label).w_fill();
                                widgets::badge(ui, if tool.available { "可用" } else { "缺失" }, if tool.available { widgets::Tone::Success } else { widgets::Tone::Warning });
                            });
                        }
                    }
                    ui.separator();
                    if snapshot.webhook.running {
                        ui.text(format!("WebHook 监听 {}", snapshot.webhook.address)).text_sm().mono().w_fill();
                        ui.text(format!("已接收 {} 个事件 · 拒绝 {}", snapshot.webhook.received, snapshot.webhook.rejected)).text_sm().muted();
                    } else {
                        widgets::hint(ui, "WebHook 接收器未监听。启动录播姬时会自动启动并配置它。");
                    }
                    ui.flow().gap(6).children(|ui| {
                        if ui.button("WebHook 事件").ghost().small().clicked() {
                            navigate = Some(Page::Automation);
                            automation_tab = Some(AutomationTab::Events);
                        }
                        if ui.button("引擎设置").ghost().small().clicked() {
                            navigate = Some(Page::Settings);
                            settings_tab = Some(SettingsTab::Tools);
                        }
                    });
                });

                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "最近录制", "以直播场次归档");
                    if recent_sessions.is_empty() {
                        widgets::hint(ui, "还没有场次记录。录播姬发出的录制开始/文件完成事件会按直播间聚合成一场直播。");
                        if ui.button("查看 WebHook 地址").outline().small().clicked() {
                            navigate = Some(Page::Automation);
                            automation_tab = Some(AutomationTab::Events);
                        }
                    } else {
                        for session in &recent_sessions {
                            ui.container(Style::column().w_fill().py(5).gap(2)).children(|ui| {
                                ui.row().w_fill().gap(6).items_center().children(|ui| {
                                    ui.text(if session.room_name.trim().is_empty() { format!("直播间 {}", session.room_id) } else { session.room_name.clone() }).font_medium().truncate();
                                    if session.active {
                                        widgets::badge(ui, "进行中", widgets::Tone::Live);
                                    }
                                    ui.spacer();
                                    if ui.button("查看").small().ghost().clicked() {
                                        action = DashAction::OpenSession(session.id.clone());
                                    }
                                });
                                let title = if session.title.trim().is_empty() { "（无标题）" } else { session.title.as_str() };
                                ui.text(title).text_sm().muted().truncate();
                                ui.text(format!("{} 个文件 · {} · {}", session.files.len(), human_size(session.total_bytes()), widgets::ago(session.updated_at))).text_sm().muted();
                            });
                        }
                    }
                });
            });
        });
    });

    if clear_error {
        app.backend.clear_state_error();
    }
    if open_failed {
        app.tasks.group = TaskGroup::Failed;
        app.tasks.kind_filter = None;
        app.tasks.search.clear();
        app.tasks.selected_id = None;
        navigate = Some(Page::Tasks);
    }
    if let Some(page) = navigate {
        if page == Page::Settings {
            if let Some(tab) = settings_tab {
                app.settings.tab = tab;
            }
        }
        if page == Page::Automation {
            if let Some(tab) = automation_tab {
                app.automation.tab = tab;
            }
        }
        app.navigate(page);
    }
    match action {
        DashAction::None => {}
        DashAction::AddRoom => app.add_live_room(),
        DashAction::StartRoom(room_id) => {
            let key = format!("live.room.start.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已请求开始录制"), move |b| {
                b.start_room_recording(room_id).map(|_| Payload::None)
            });
        }
        DashAction::StopRoom(room_id) => {
            app.confirm_stop_room = Some(room_id);
        }
        DashAction::OpenTask(id) => {
            app.tasks.selected_id = Some(id);
            app.navigate(Page::Tasks);
        }
        DashAction::OpenSession(id) => {
            app.live.selected_session = Some(id);
            app.live.tab = LiveTab::History;
            app.navigate(Page::Live);
        }
    }
}


#[cfg(test)]
mod activity_tests {
    use super::*;
    use chrono::TimeZone;

    fn clip_task(utc: chrono::DateTime<chrono::Utc>, id: &str) -> TaskSnapshot {
        let mut task = TaskSnapshot::new(TaskSpec::Clip(ClipSpec {
            input: "C:/rec/in.mp4".into(), output: format!("C:/rec/{id}.mp4"),
            start_seconds: 0.0, duration_seconds: None, encode: None, overwrite: false,
        }), false);
        task.id = id.into();
        task.created_at = utc;
        task
    }

    #[test]
    fn seven_day_activity_uses_local_dates_and_keeps_empty_days() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let noon = chrono::Local.with_ymd_and_hms(2026, 12, 26, 12, 0, 0).single().unwrap();
        let mut tasks = vec![
            clip_task(noon.with_timezone(&chrono::Utc), "today-1"),
            clip_task(noon.with_timezone(&chrono::Utc), "today-2"),
            clip_task((noon - chrono::Duration::days(2)).with_timezone(&chrono::Utc), "two-days-ago"),
            clip_task((noon - chrono::Duration::days(9)).with_timezone(&chrono::Utc), "too-old"),
            clip_task((noon + chrono::Duration::days(1)).with_timezone(&chrono::Utc), "future-excluded"),
        ];
        tasks.push(clip_task((noon - chrono::Duration::days(6)).with_timezone(&chrono::Utc), "six-days-ago"));
        let days = seven_day_task_activity(&tasks, today);
        assert_eq!(days.len(), 7);
        assert_eq!(days[0], (NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(), 1));
        assert_eq!(days[4], (NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(), 1));
        assert_eq!(days[5].1, 0, "empty day stays in the series");
        assert_eq!(days[6], (today, 2));
        assert_eq!(days.iter().map(|(_, n)| *n).sum::<usize>(), 4, "old and future tasks are excluded");
    }
}
