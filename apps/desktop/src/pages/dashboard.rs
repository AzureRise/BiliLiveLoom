use crate::app::DesktopApp;
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use bililiveloom_core::recording::MonitorMode;
use cpui::{Style, Ui};

/// Seven local calendar days ending at `today` (oldest first), counting tasks
/// created on each day. Kept for the local-date bucketing unit test.
#[cfg(test)]
fn seven_day_task_activity(tasks: &[TaskSnapshot], today: chrono::NaiveDate) -> Vec<(chrono::NaiveDate, usize)> {
    let mut days: Vec<(chrono::NaiveDate, usize)> = (0..7)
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
    let snapshot = app.snapshot.clone();
    let stats = snapshot.stats.clone();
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
            !(r.monitor_mode != MonitorMode::Off
                && (r.is_streaming || info.as_ref().is_some_and(|i| i.live_status == 1))),
            match r.monitor_mode {
                MonitorMode::Auto => 0u8,
                MonitorMode::Manual => 1,
                MonitorMode::Off => 2,
            },
            r.room_id,
        )
    });
    let engine_label = match snapshot.settings.recorder_engine {
        RecorderEngine::Ffmpeg => "FFmpeg",
        RecorderEngine::Mesio => "mesio",
        RecorderEngine::BililiveFlv => "录播姬（内嵌引擎）",
    };

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "概览", app.page.subtitle(), |_ui| {});

        // ---- 任务队列概览 ----
        widgets::card(ui, |ui| {
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                widgets::section_header(ui, "任务队列概览", "");
                ui.spacer();
                if stats.failed > 0 {
                    widgets::badge(ui, format!("{} 个失败", stats.failed), widgets::Tone::Danger);
                }
            });

            ui.row().w_fill().gap(20).items_start().children(|ui| {
                widgets::stat_cell(ui, "运行中", stats.running, "", None);
                widgets::stat_divider(ui);
                widgets::stat_cell(ui, "排队中", stats.queued, &format!("并发上限 {}", snapshot.settings.max_concurrent), None);
                widgets::stat_divider(ui);
                widgets::stat_cell(ui, "已完成", stats.completed, "", None);
                widgets::stat_divider(ui);
                widgets::stat_cell(ui, "失败", stats.failed, "", (stats.failed > 0).then(|| ui.theme().danger));
            });
        });

        // ---- 直播间概览 ----
        widgets::card(ui, |ui| {
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                widgets::section_header(ui, "直播间概览", "");
                ui.spacer();
                widgets::badge(
                    ui,
                    if snapshot.recorder.running { format!("{engine_label} 运行中") } else if snapshot.recorder.error.is_some() { format!("{engine_label} 启动失败") } else { format!("{engine_label} 自动启动中") },
                    if snapshot.recorder.running { widgets::Tone::Success } else if snapshot.recorder.error.is_some() { widgets::Tone::Danger } else { widgets::Tone::Neutral },
                );
            });

            if rooms.is_empty() {
            } else {
                let total = rooms.len();
                for (room, info) in rooms.iter().take(6) {
                    ui.container(Style::row().w_fill().py(6).gap(10).items_center()).children(|ui| {
                        let t = ui.theme();
                        let live_now = room.monitor_mode != MonitorMode::Off
                            && (room.is_streaming || info.as_ref().is_some_and(|i| i.live_status == 1));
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
                                match room.monitor_mode {
                                    MonitorMode::Auto => {
                                        widgets::badge(ui, "自动", widgets::Tone::Success);
                                    }
                                    MonitorMode::Manual => {
                                        widgets::badge(ui, "手动监控", widgets::Tone::Neutral);
                                    }
                                    MonitorMode::Off => {
                                        widgets::badge(ui, "监控已停", widgets::Tone::Neutral);
                                    }
                                }
                                if room.monitor_mode == MonitorMode::Auto
                                    && room.skip_current_live
                                    && live_now
                                {
                                    widgets::badge(ui, "本场已跳过", widgets::Tone::Warning);
                                }
                            });
                            let title = info
                                .as_ref()
                                .map(|i| i.title.clone())
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| room.title.clone());
                            ui.text(if title.is_empty() { "尚未获取标题，稍后自动刷新".into() } else { title }).text_sm().muted().truncate();
                        });
                        ui.text(if room.is_recording { "录制中" } else if live_now { "直播中" } else { "未开播" }).text_sm().muted();
                    });
                }
                if total > 6 {
                    widgets::hint(ui, format!("另有 {} 个直播间，可在“直播录制”页查看全部。", total - 6));
                }
            }
        });
    });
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
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 26).unwrap();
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
        assert_eq!(days[0], (chrono::NaiveDate::from_ymd_opt(2026, 12, 20).unwrap(), 1));
        assert_eq!(days[4], (chrono::NaiveDate::from_ymd_opt(2026, 12, 24).unwrap(), 1));
        assert_eq!(days[5].1, 0, "empty day stays in the series");
        assert_eq!(days[6], (today, 2));
        assert_eq!(days.iter().map(|(_, n)| *n).sum::<usize>(), 4, "old and future tasks are excluded");
    }
}
