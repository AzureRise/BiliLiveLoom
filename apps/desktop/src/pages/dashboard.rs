use crate::app::{DesktopApp, Page};
use crate::forms::{LiveTab, SettingsTab, TaskGroup};
use crate::pages::{self, live, tasks};
use crate::widgets;
use bililiveloom_core::models::*;
use bililiveloom_core::recording::{MediaFile, history};
use chrono::{Duration, Local, NaiveDate, Utc};
use cpui::Ui;
use std::cmp::Reverse;

const TREND_DAYS: usize = 7;
const ROOM_LIMIT: usize = 4;
const TASK_LIMIT: usize = 4;

#[derive(Debug, PartialEq, Eq)]
struct DayActivity {
    date: NaiveDate,
    recording_bytes: Option<u64>,
    created_tasks: usize,
}

fn seven_day_activity(
    files: &[MediaFile],
    tasks: &[TaskSnapshot],
    today: NaiveDate,
) -> [DayActivity; TREND_DAYS] {
    let mut days = std::array::from_fn(|index| DayActivity {
        date: today - Duration::days((TREND_DAYS - 1 - index) as i64),
        recording_bytes: None,
        created_tasks: 0,
    });
    for file in files {
        if let Some(date) = live::completed_video_date(file)
            && let Some(day) = days.iter_mut().find(|day| day.date == date)
        {
            day.recording_bytes = Some(
                day.recording_bytes
                    .unwrap_or(0)
                    .saturating_add(file.size_bytes),
            );
        }
    }
    for task in tasks {
        let date = task.created_at.with_timezone(&Local).date_naive();
        if let Some(day) = days.iter_mut().find(|day| day.date == date) {
            day.created_tasks += 1;
        }
    }
    days
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let today = Local::now().date_naive();
    let snapshot = &app.snapshot;
    let days = seven_day_activity(&snapshot.recording.media_files, &snapshot.tasks, today);
    let recording_space = app.recording_space;
    let mut destination = None;

    ui.request_repaint_after(std::time::Duration::from_secs(1));
    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "概览", app.page.subtitle(), |ui| {
            let uptime = human_duration(app.started_at.elapsed().as_secs_f64());
            ui.text(format!("本次运行 · {uptime}")).text_sm().muted();
        });
        ui.flow().w_fill().gap(8).items_center().children(|ui| {
            if ui
                .button(format!(
                    "今日录制量 · {}",
                    recording_size(days[TREND_DAYS - 1].recording_bytes)
                ))
                .small()
                .outline()
                .tooltip("按本地日期汇总今日已关闭的视频")
                .clicked()
            {
                destination = Some(Destination::History(today));
            }
            let space = recording_space
                .map(human_size)
                .unwrap_or_else(|| "未获取".into());
            if ui
                .button(format!("录制磁盘可用 · {space}"))
                .small()
                .outline()
                .clicked()
            {
                destination = Some(Destination::RecordingSpace);
            }
        });
        let threshold = snapshot.settings.recording_space_threshold_gib;
        if recording_space.is_some_and(|bytes| bytes < (threshold as u64) << 30) {
            ui.alert(format!("录制磁盘可用空间低于 {threshold} GiB，暂缓新录制。在录房间继续运行。"))
                .title("录制磁盘空间不足")
                .warning();
        }
        if let Some(error) = &snapshot.state_error {
            ui.alert(error).title("应用状态异常").warning();
        }
        widgets::card(ui, |ui| {
            show_recording(ui, snapshot, &mut destination);
        });
        widgets::card(ui, |ui| {
            show_tasks(ui, snapshot, &mut destination);
        });
        widgets::card(ui, |ui| {
            show_trends(ui, &days, &mut destination);
        });
    });
    if let Some(destination) = destination {
        destination.open(app);
    }
}

fn show_recording(ui: &mut Ui<'_>, snapshot: &AppSnapshot, destination: &mut Option<Destination>) {
    let recorder = &snapshot.recorder;
    let mut recording_rooms: Vec<_> = recorder
        .rooms
        .iter()
        .filter(|room| room.is_recording)
        .collect();
    recording_rooms.sort_by_key(|room| room.room_id);
    let live_count = recorder
        .rooms
        .iter()
        .filter(|room| {
            live::room_is_live(room, live::room_info(&snapshot.room_cache, room.room_id))
        })
        .count();

    ui.row().w_fill().items_center().gap(10).children(|ui| {
        widgets::section_header(ui, "直播录制", "");
        ui.spacer();
        if ui.button("全部直播间").small().ghost().clicked() {
            *destination = Some(Destination::Rooms {
                recording: false,
                live: false,
                room: None,
            });
        }
    });

    ui.flow().w_fill().items_center().gap(8).children(|ui| {
        if ui
            .button(format!("录制中 · {}", recording_rooms.len()))
            .small()
            .outline()
            .clicked()
        {
            *destination = Some(Destination::Rooms {
                recording: true,
                live: false,
                room: None,
            });
        }
        if ui
            .button(format!("直播中 · {live_count}"))
            .small()
            .outline()
            .clicked()
        {
            *destination = Some(Destination::Rooms {
                recording: false,
                live: true,
                room: None,
            });
        }
    });

    if let Some(error) = &recorder.error {
        ui.alert(error).title("录制引擎异常").danger();
    }

    if recording_rooms.is_empty() {
        let message = if recorder.rooms.is_empty() {
            "尚未添加直播间。"
        } else {
            "当前没有正在录制的直播间。"
        };
        widgets::hint(ui, message);
        return;
    }

    for room in recording_rooms.iter().take(ROOM_LIMIT) {
        ui.separator();
        let info = live::room_info(&snapshot.room_cache, room.room_id);
        let name = if room.name.trim().is_empty() {
            info.map(|info| info.uname.as_str())
                .filter(|name| !name.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| room.display_name())
        } else {
            room.name.clone()
        };
        let title = info
            .map(|info| info.title.as_str())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or(&room.title);
        let elapsed = history::latest_session_for_room(&snapshot.recording, room.room_id)
            .and_then(|session| live::recording_started_at(&snapshot.recording, session))
            .map(|started| human_duration((Utc::now() - started).num_seconds().max(0) as f64));
        ui.row().w_fill().gap(10).items_center().children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text(format!("{name} · {}", room.room_id))
                    .font_medium()
                    .w_fill()
                    .truncate();
                if !title.trim().is_empty() {
                    ui.text(title).text_sm().muted().w_fill().truncate();
                }
            });
            let status =
                elapsed.map_or_else(|| "录制中".into(), |elapsed| format!("录制中 · {elapsed}"));
            widgets::badge(ui, status, widgets::Tone::Live);
            if ui
                .button("查看房间")
                .small()
                .ghost()
                .aria_label(format!("查看直播间 {}", room.room_id))
                .clicked()
            {
                *destination = Some(Destination::Rooms {
                    recording: false,
                    live: false,
                    room: Some(room.room_id),
                });
            }
        });
    }
}

fn show_tasks(ui: &mut Ui<'_>, snapshot: &AppSnapshot, destination: &mut Option<Destination>) {
    widgets::section_header(ui, "最近任务", "");
    ui.flow().w_fill().items_center().gap(8).children(|ui| {
        for (group, label, count) in [
            (TaskGroup::Running, "处理中", snapshot.stats.running),
            (TaskGroup::Queued, "排队中", snapshot.stats.queued),
            (TaskGroup::Succeeded, "已完成", snapshot.stats.completed),
            (TaskGroup::Failed, "失败", snapshot.stats.failed),
        ] {
            if ui
                .button(format!("{label} · {count}"))
                .small()
                .outline()
                .clicked()
            {
                *destination = Some(Destination::Tasks(group, None));
            }
        }
    });

    if snapshot.tasks.is_empty() {
        widgets::hint(ui, "尚无任务记录。");
        return;
    }

    let mut recent: Vec<_> = snapshot.tasks.iter().collect();
    recent.sort_unstable_by_key(|task| (Reverse(task.created_at), &task.id));
    recent.truncate(TASK_LIMIT);
    for task in &recent {
        ui.separator();
        show_task_row(ui, task, destination);
    }

    let latest_failure = snapshot
        .tasks
        .iter()
        .filter(|task| task.status == TaskStatus::Failed)
        .max_by_key(|task| (task.finished_at.unwrap_or(task.created_at), &task.id));
    if let Some(task) = latest_failure
        && !recent.iter().any(|recent_task| recent_task.id == task.id)
    {
        ui.separator();
        widgets::hint(ui, "最近一次失败");
        show_task_row(ui, task, destination);
    }
}

fn show_task_row(ui: &mut Ui<'_>, task: &TaskSnapshot, destination: &mut Option<Destination>) {
    let danger = ui.theme().danger;
    ui.row().w_fill().items_center().gap(10).children(|ui| {
        ui.column().w_fill().gap(2).children(|ui| {
            ui.text(&task.title).font_medium().w_fill().truncate();
            if task.status == TaskStatus::Failed {
                let reason = task
                    .error
                    .as_deref()
                    .and_then(|error| error.lines().map(str::trim).find(|line| !line.is_empty()))
                    .unwrap_or("未记录失败原因");
                ui.text(truncate_chars(reason, 220))
                    .text_color(danger)
                    .text_sm()
                    .w_fill()
                    .truncate();
            }
        });
        ui.text(widgets::short_time(task.finished_at.unwrap_or(task.created_at)))
            .text_sm()
            .muted();
        widgets::badge(ui, task.status.label(), tasks::status_tone(task.status));
        if ui
            .button("详情")
            .small()
            .ghost()
            .aria_label(format!("查看任务 {}", task.title))
            .clicked()
        {
            let group = if task.status == TaskStatus::Failed {
                TaskGroup::Failed
            } else {
                TaskGroup::All
            };
            *destination = Some(Destination::Tasks(group, Some(task.id.clone())));
        }
    });
}

fn show_trends(
    ui: &mut Ui<'_>,
    days: &[DayActivity; TREND_DAYS],
    destination: &mut Option<Destination>,
) {
    widgets::section_header(
        ui,
        "七日趋势",
        "按本地日期汇总。录制量按视频关闭日期统计，— 表示无可汇总记录。",
    );
    let max_bytes = days
        .iter()
        .filter_map(|day| day.recording_bytes)
        .max()
        .unwrap_or(1);
    ui.row().w_fill().items_center().gap(12).children(|ui| {
        ui.text("日期").text_sm().muted().w(72);
        ui.text("录制量").text_sm().muted().w_fill();
        ui.text("新建任务").text_sm().muted().w(72);
    });
    for day in days {
        ui.row().w_fill().items_center().gap(12).children(|ui| {
            let label = day.date.format("%m-%d").to_string();
            if ui
                .button(label)
                .w(72)
                .small()
                .ghost()
                .aria_label(format!("查看 {} 的录像", day.date))
                .clicked()
            {
                *destination = Some(Destination::History(day.date));
            }
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                if let Some(bytes) = day.recording_bytes {
                    ui.progress(bytes as f64 / max_bytes as f64).w_fill();
                } else {
                    ui.spacer();
                }
                ui.text(recording_size(day.recording_bytes)).text_sm().w(74);
            });
            let tasks = if day.created_tasks == 0 {
                "—".into()
            } else {
                day.created_tasks.to_string()
            };
            ui.text(tasks).text_sm().w(72);
        });
    }
}

fn recording_size(bytes: Option<u64>) -> String {
    bytes.map(human_size).unwrap_or_else(|| "—".into())
}

enum Destination {
    Rooms {
        recording: bool,
        live: bool,
        room: Option<u32>,
    },
    History(NaiveDate),
    Tasks(TaskGroup, Option<String>),
    RecordingSpace,
}

impl Destination {
    fn open(self, app: &mut DesktopApp) {
        let page = match self {
            Self::Rooms {
                recording,
                live,
                room,
            } => {
                app.live.tab = LiveTab::Rooms;
                app.live.record_filter = usize::from(recording);
                app.live.live_filter = usize::from(live);
                app.live.search = room.map(|id| format!("#{id}")).unwrap_or_default();
                Page::Live
            }
            Self::History(date) => {
                app.live.tab = LiveTab::History;
                app.live.history_date = Some(date);
                app.live.selected_session = None;
                Page::Live
            }
            Self::Tasks(group, id) => {
                app.tasks.group = group;
                app.tasks.kind_filter = None;
        app.tasks.source_filter = 0;
                app.tasks.search.clear();
                app.tasks.selected_id = id;
                Page::Tasks
            }
            Self::RecordingSpace => {
                app.settings_search.clear();
                app.settings.tab = SettingsTab::Notifications;
                Page::Settings
            }
        };
        app.navigate(page);
    }
}

#[cfg(test)]
mod activity_tests {
    use super::*;
    use bililiveloom_core::recording::{MediaFileKind, MediaFileOwner, MediaFileState};
    use chrono::TimeZone;

    fn clip_task(created_at: chrono::DateTime<Utc>) -> TaskSnapshot {
        let mut task = TaskSnapshot::new(
            TaskSpec::Clip(ClipSpec {
                input: "C:/rec/in.mp4".into(),
                output: "C:/rec/out.mp4".into(),
                start_seconds: 0.0,
                duration_seconds: None,
                encode: None,
                overwrite: false,
            }),
            false,
        );
        task.created_at = created_at;
        task
    }

    fn local_time(date: NaiveDate, hour: u32, minute: u32) -> chrono::DateTime<Utc> {
        Local
            .from_local_datetime(&date.and_hms_opt(hour, minute, 0).unwrap())
            .single()
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn seven_day_activity_uses_local_creation_and_video_close_dates() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
        let yesterday = today.pred_opt().unwrap();
        let first = today - Duration::days(6);
        let old = today - Duration::days(7);
        let future = today.succ_opt().unwrap();
        let video = MediaFile {
            owner: MediaFileOwner::attempt("a1"),
            state: MediaFileState::Closed,
            opened_at: local_time(yesterday, 23, 59),
            closed_at: Some(local_time(today, 0, 1)),
            size_bytes: 1024,
            ..MediaFile::default()
        };
        let files = [
            video.clone(),
            MediaFile {
                size_bytes: 512,
                ..video.clone()
            },
            MediaFile {
                closed_at: None,
                ..video.clone()
            },
            MediaFile {
                closed_at: Some(local_time(first, 12, 0)),
                size_bytes: 256,
                ..video.clone()
            },
            MediaFile {
                closed_at: Some(local_time(old, 12, 0)),
                ..video.clone()
            },
            MediaFile {
                closed_at: Some(local_time(future, 12, 0)),
                ..video.clone()
            },
            MediaFile {
                kind: MediaFileKind::Danmaku,
                ..video.clone()
            },
            MediaFile {
                state: MediaFileState::Writing,
                ..video.clone()
            },
            MediaFile {
                closed_at: Some(local_time(yesterday, 12, 0)),
                size_bytes: 0,
                ..video
            },
        ];
        let tasks = [
            clip_task(local_time(old, 12, 0)),
            clip_task(local_time(first, 12, 0)),
            clip_task(local_time(yesterday, 23, 59)),
            clip_task(local_time(today, 0, 1)),
            clip_task(local_time(today, 12, 0)),
            clip_task(local_time(future, 12, 0)),
        ];
        let days = seven_day_activity(&files, &tasks, today);
        assert_eq!(
            days[0],
            DayActivity {
                date: first,
                recording_bytes: Some(256),
                created_tasks: 1
            }
        );
        assert_eq!(days[1].recording_bytes, None);
        assert_eq!(days[1].created_tasks, 0);
        assert_eq!(
            days[5],
            DayActivity {
                date: yesterday,
                recording_bytes: None,
                created_tasks: 1
            }
        );
        assert_eq!(
            days[6],
            DayActivity {
                date: today,
                recording_bytes: Some(1536),
                created_tasks: 2
            }
        );
        assert_eq!(days.iter().map(|day| day.created_tasks).sum::<usize>(), 4);
    }

    #[test]
    fn queue_shortcuts_match_exact_task_statuses() {
        let statuses = [
            TaskStatus::Queued,
            TaskStatus::Running,
            TaskStatus::Succeeded,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ];
        for (group, expected) in [
            (TaskGroup::Queued, TaskStatus::Queued),
            (TaskGroup::Running, TaskStatus::Running),
            (TaskGroup::Succeeded, TaskStatus::Succeeded),
            (TaskGroup::Failed, TaskStatus::Failed),
        ] {
            let matching: Vec<_> = statuses
                .into_iter()
                .filter(|status| group.matches(*status))
                .collect();
            assert_eq!(matching, [expected]);
        }
    }
}
