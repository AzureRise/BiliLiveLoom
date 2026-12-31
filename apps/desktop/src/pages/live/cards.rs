use super::*;
use bililiveloom_core::recording::{DanmakuAuthMode, DanmakuSessionState};
use std::time::{Duration, Instant};

pub(super) fn sample(ui: &mut Ui<'_>, app: &mut DesktopApp, recorder: &RecorderCached) {
    if recorder.rooms.iter().any(|r| r.is_recording) {
        if app
            .live
            .metrics_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            app.live.metrics = app.backend.recording_metrics();
            app.live.metrics_at = Some(Instant::now());
        }
        ui.request_repaint_after(Duration::from_secs(1));
    } else {
        app.live.metrics.clear();
        app.live.metrics_at = None;
    }
    let threshold = app.snapshot.settings.recording_space_threshold_gib;
    if let Some(bytes) = app
        .recording_space
        .filter(|&n| n < u64::from(threshold) << 30)
    {
        ui.alert(format!(
            "录制磁盘仅剩 {}，低于设置的 {threshold} GiB。",
            size(bytes)
        ))
        .title("录制磁盘空间不足")
        .warning();
    }
}

fn size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.2} GiB", bytes as f64 / (1u64 << 30) as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / (1u64 << 20) as f64)
    }
}

pub(super) fn metrics(live: &LiveForm, id: u32) -> (String, String) {
    let Some((bytes, rate)) = live.metrics.get(&id) else {
        return ("—".into(), "—".into());
    };
    let rate = rate
        .filter(|v| v.is_finite() && *v >= 0.)
        .map(|v| format!("{v:.1} Mb/s"))
        .unwrap_or_else(|| "—".into());
    (rate, format!("约 {}", size(*bytes)))
}

pub(super) fn status(ui: &mut Ui<'_>, room: &RecorderRoom, live: bool) {
    let (text, tone) = if room.is_recording {
        ("录制中", widgets::Tone::Live)
    } else if room.retry.is_some() {
        ("重试中", widgets::Tone::Warning)
    } else if live {
        ("直播中", widgets::Tone::Accent)
    } else {
        ("未开播", widgets::Tone::Neutral)
    };
    widgets::badge(ui, text, tone);
}

pub(super) fn summary(
    room: &RecorderRoom,
    session: Option<&LiveSession>,
    store: &RecordingStore,
) -> String {
    if room.is_recording {
        let Some(s) = session.filter(|s| !s.state.is_terminal()) else {
            return "—".into();
        };
        let Some(start) = store
            .attempts
            .iter()
            .filter(|a| a.session_id == s.id)
            .filter_map(|a| a.started_at)
            .min()
        else {
            return "—".into();
        };
        let seconds = (chrono::Utc::now() - start).num_seconds().max(0);
        return format!(
            "{:02}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        );
    }
    if let Some(retry) = &room.retry {
        return retry
            .next_retry_at
            .map(|at| {
                format!(
                    "{} 秒后重试",
                    (at - chrono::Utc::now()).num_seconds().max(0)
                )
            })
            .unwrap_or_else(|| "正在重新连接".into());
    }
    session
        .map(|s| format!("上次录制 · {}", widgets::ago(s.updated_at)))
        .unwrap_or_else(|| "暂无录制记录".into())
}

pub(super) fn warning(
    ui: &mut Ui<'_>,
    room: &RecorderRoom,
    session: Option<&LiveSession>,
    store: &RecordingStore,
    act: &mut LiveAct,
) {
    let mut reason = room
        .retry
        .as_ref()
        .filter(|_| !room.is_recording)
        .map(|retry| {
            bililiveloom_core::recording::FailureKind::from_code(&retry.failure_kind)
                .unwrap_or(bililiveloom_core::recording::FailureKind::Unknown)
                .label()
        });
    if let Some(capture) = session
        .filter(|s| !s.state.is_terminal())
        .and_then(|s| s.danmaku_session.as_ref())
        .and_then(|id| store.danmaku_sessions.iter().find(|d| &d.id == id))
    {
        if capture.auth == DanmakuAuthMode::Degraded {
            reason = Some("弹幕已降级为匿名");
        } else if capture.state == DanmakuSessionState::Reconnecting {
            reason = Some("弹幕重连中");
        }
    }
    if let Some(reason) = reason
        && ui
            .button(reason)
            .small()
            .ghost()
            .tooltip("查看房间详情")
            .clicked()
    {
        *act = LiveAct::Detail(room.room_id);
    }
}

pub(super) fn room_detail_sheet(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let Some(id) = app.live.room_detail else {
        return;
    };
    if !ui.is_dialog_open("room.detail") {
        app.live.room_detail = None;
        return;
    }
    let store = &app.snapshot.recording;
    let prefs = load_room_prefs(&app.snapshot.data_dir);
    let mut close = false;
    ui.sheet("room.detail")
        .size(560.0)
        .title(format!("房间详情 · {id}"))
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    let Some(room) = app.snapshot.recorder.rooms.iter().find(|r| r.room_id == id)
                    else {
                        widgets::hint(ui, "房间已移除");
                        return;
                    };
                    let info = room_info(&app.snapshot.room_cache, id);
                    ui.text(room.display_name()).font_semibold();
                    ui.text(&room.title).text_sm().w_fill();
                    let area = info
                        .map(|i| i.area.as_str())
                        .filter(|s| !s.is_empty())
                        .or(room.area_name.as_deref())
                        .unwrap_or("未知分区");
                    widgets::hint(
                        ui,
                        format!("{area} · {}", prefs.group_of(id).unwrap_or("未分组")),
                    );
                    if let Some(retry) = &room.retry {
                        widgets::inline_error(ui, &retry_summary_line(retry, chrono::Utc::now()));
                        widgets::hint(ui, &retry.message);
                    }
                    let Some(session) = history::latest_session_for_room(store, id)
                        .filter(|s| !room.is_recording || !s.state.is_terminal())
                    else {
                        widgets::hint(
                            ui,
                            if room.is_recording {
                                "正在获取本场录制信息…"
                            } else {
                                "暂无录制记录"
                            },
                        );
                        return;
                    };
                    widgets::section_header(
                        ui,
                        if room.is_recording {
                            "当前录制"
                        } else {
                            "上次录制"
                        },
                        "",
                    );
                    if let Some(attempt) = store
                        .attempts
                        .iter()
                        .filter(|a| a.session_id == session.id)
                        .max_by_key(|a| a.seq)
                    {
                        widgets::hint(ui, format!("引擎 · {}", engine_kind_label(attempt.engine)));
                        if let Some(error) = &attempt.error {
                            widgets::inline_error(ui, &error.message);
                        }
                    }
                    if room.is_recording {
                        let (rate, total) = metrics(&app.live, id);
                        widgets::hint(ui, format!("近 10 秒平均码率 {rate} · 本场 {total}"));
                        if let Some(sample) = app.live.metrics_at {
                            let time = Local::now()
                                - chrono::Duration::seconds(sample.elapsed().as_secs() as i64);
                            widgets::hint(ui, format!("界面采样时间 {}", time.format("%H:%M:%S")));
                        }
                    }
                    let videos = store
                        .media_files
                        .iter()
                        .filter(|file| {
                            file.session_id == session.id && file.kind == MediaFileKind::Video
                        })
                        .collect::<Vec<_>>();
                    widgets::hint(ui, format!("已登记 {} 个视频分段", videos.len()));
                    if let Some(file) = videos.iter().max_by_key(|v| v.opened_at) {
                        ui.text(&file.path).text_sm().w_fill();
                        let bytes = if file.size_bytes == 0 && file.closed_at.is_none() {
                            "—".into()
                        } else {
                            size(file.size_bytes)
                        };
                        widgets::hint(ui, format!("最近文件登记体积 · {bytes}"));
                    }
                    if let Some(capture) = session
                        .danmaku_session
                        .as_ref()
                        .and_then(|key| store.danmaku_sessions.iter().find(|d| &d.id == key))
                    {
                        widgets::section_header(ui, "弹幕采集", "");
                        let state = match capture.state {
                            DanmakuSessionState::Connecting => "连接中",
                            DanmakuSessionState::Receiving => "接收中",
                            DanmakuSessionState::Reconnecting => "重连中",
                            DanmakuSessionState::Stopped => "已停止",
                        };
                        widgets::hint(
                            ui,
                            format!(
                                "{state} · {} 条事件 · {}",
                                capture.stats.events_received,
                                capture.auth_account_label.as_deref().unwrap_or("匿名")
                            ),
                        );
                        if capture.auth == DanmakuAuthMode::Degraded {
                            widgets::inline_error(
                                ui,
                                danmaku_degraded_reason_label(
                                    capture.auth_degraded_reason.as_deref(),
                                ),
                            );
                        }
                    }
                });
            });
            if ui.button("关闭").outline().clicked() {
                close = true;
            }
        });
    if close {
        ui.close_dialog("room.detail");
        app.live.room_detail = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_session_is_never_timed_as_the_new_recording() {
        use bililiveloom_core::recording::{LiveSessionState, RecordingAttempt};
        let room = RecorderRoom {
            room_id: 1,
            is_recording: true,
            ..Default::default()
        };
        let then = chrono::Utc::now() - chrono::Duration::days(1);
        let mut previous = LiveSession::start("last", 1, then);
        previous.state = LiveSessionState::Ended;
        let mut store = RecordingStore::default();
        store.attempts.push(RecordingAttempt {
            session_id: previous.id.clone(),
            started_at: Some(then),
            ..Default::default()
        });
        assert_eq!(summary(&room, Some(&previous), &store), "—");
    }

    #[test]
    fn warmup_is_distinct_from_zero_growth() {
        let mut live = LiveForm::new();
        assert_eq!(metrics(&live, 1), ("—".into(), "—".into()));
        live.metrics.insert(1, (1 << 30, None));
        assert_eq!(metrics(&live, 1), ("—".into(), "约 1.00 GiB".into()));
        live.metrics.insert(1, (1 << 30, Some(0.)));
        assert_eq!(metrics(&live, 1).0, "0.0 Mb/s");
    }
}
