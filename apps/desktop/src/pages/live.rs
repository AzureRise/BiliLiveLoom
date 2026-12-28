use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::forms::{LiveTab, ToolsTab};
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use bililiveloom_core::recording::{
    history, AttemptState, DanmakuAccountSelection, EngineKind, LiveSession, MediaFileKind,
    MediaFileState, MonitorMode, RecordingStore,
};
use cpui::{IconName, Style, Ui};

enum LiveAct {
    None,
    RefreshAll,
    SetMode(u32, MonitorMode),
    SkipLive(u32),
    ClearSkip(u32),
    StartRoom(u32),
    StopRoom(u32),
    CutRoom(u32),
    RefreshRoom(u32),
    RemoveRoom(u32),
    OpenSession(String),
    OpenPath(String),
    CreateFrom { video: String, subtitle: Option<String> },
    ToolFrom(ToolsTab, String),
    UploadFrom(String),
    SwitchTab(LiveTab),
    ConfigRoom(u32),
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    if app.sheet_room_open {
        app.sheet_room_open = false;
        ui.open_dialog("room.config");
    }
    let recorder = app.snapshot.recorder.clone();
    let infos = app.snapshot.room_cache.clone();
    // History is projected from the recording domain store only; the removed
    // legacy live.json aggregation is not consulted.
    let recording_store = app.snapshot.recording.clone();
    let sessions = history::history_sessions(&recording_store);
    if app.live.selected_session.is_none()
        || !sessions.iter().any(|s| Some(&s.id) == app.live.selected_session.as_ref())
    {
        app.live.selected_session = sessions.first().map(|s| s.id.clone());
    }
    let selected_session = sessions
        .iter()
        .find(|s| Some(&s.id) == app.live.selected_session.as_ref())
        .copied();
    let mut act = LiveAct::None;

    pages::page_scroll(ui, |ui| {
        let on_rooms = app.live.tab == LiveTab::Rooms;
        pages::page_header(ui, "直播录制", app.page.subtitle(), |ui| {
            if !on_rooms && ui.button("返回直播间").icon(IconName::ArrowLeft).ghost().clicked() {
                act = LiveAct::SwitchTab(LiveTab::Rooms);
            }
            if ui.button("添加直播间").icon(IconName::Plus).primary().clicked() {
                app.live.add_open = true;
                app.sheet_room_add_open = true;
            }
        });

        match app.live.tab {
            LiveTab::Rooms => rooms_tab(ui, app, &recorder, &infos, &recording_store, &mut act),
            LiveTab::History => history_tab(ui, &recording_store, &sessions, selected_session, &mut act),
            LiveTab::Attempts => attempts_tab(ui, app, &mut act),
            LiveTab::Monitor => monitor_tab(ui, &recorder, &infos, &mut act),
        }
    });

    apply_live_action(app, act);
    room_config_sheet(app, ui);
    room_add_sheet(app, ui);
}

fn apply_live_action(app: &mut DesktopApp, act: LiveAct) {
    match act {
        LiveAct::None => {}
        LiveAct::RefreshAll => app.refresh_live(),
        LiveAct::SetMode(room_id, mode) => {
            let key = format!("live.room.mode.{room_id}");
            let done = match mode {
                MonitorMode::Auto => "已开启自动监控",
                MonitorMode::Manual => "已切换为手动监控",
                MonitorMode::Off => "已停止监控，当前录像会继续录到结束",
            };
            app.async_rt.spawn(app.backend.clone(), key, false, Some(done), move |b| {
                b.set_room_monitor_mode(room_id, mode).map(|_| Payload::None)
            });
        }
        LiveAct::SkipLive(room_id) => {
            let key = format!("live.room.skip.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已跳过本场自动录制；手动开始或重新开播后恢复"), move |b| {
                b.skip_current_live(room_id).map(|_| Payload::None)
            });
        }
        LiveAct::ClearSkip(room_id) => {
            let key = format!("live.room.skip.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已恢复本场自动录制"), move |b| {
                b.clear_skip_current_live(room_id).map(|_| Payload::None)
            });
        }
        LiveAct::StartRoom(room_id) => {
            let key = format!("live.room.start.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已请求开始录制"), move |b| {
                b.start_room_recording(room_id).map(|_| Payload::None)
            });
        }
        LiveAct::StopRoom(room_id) => app.confirm_stop_room = Some(room_id),
        LiveAct::CutRoom(room_id) => {
            let key = format!("live.room.cut.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已请求手动切割"), move |b| {
                b.cut_recording(room_id).map(|_| Payload::None)
            });
        }
        LiveAct::RefreshRoom(room_id) => {
            let key = format!("live.room.refresh.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已请求刷新直播间"), move |b| {
                b.refresh_room(room_id).map(|_| Payload::None)
            });
        }
        LiveAct::RemoveRoom(room_id) => {
            app.confirm_room_remove = Some(room_id);
        }
        LiveAct::OpenSession(id) => {
            app.live.selected_session = Some(id);
        }
        LiveAct::OpenPath(path) => {
            if let Err(err) = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&path)) {
                app.async_rt.toast("无法打开位置", err, crate::async_rt::ToastTone::Warning);
            }
        }
        LiveAct::CreateFrom { video, subtitle } => app.use_in_create(&video, subtitle.as_deref()),
        LiveAct::ToolFrom(tab, input) => app.use_in_tools(tab, &input),
        LiveAct::UploadFrom(file) => {
            let title = std::path::Path::new(&file).file_stem().map(|s| s.to_string_lossy().into_owned());
            app.use_in_upload(vec![file], title);
        }
        LiveAct::SwitchTab(tab) => {
            app.live.tab = tab;
        }
        LiveAct::ConfigRoom(room_id) => {
            app.live.room_overrides = app.backend.room_overrides(room_id).unwrap_or_default();
            let mode = snapshot_room_mode(app, room_id).unwrap_or_default();
            app.live.room_config_mode = mode;
            app.live.room_config_initial_mode = mode;
            app.live.room_config_error = if app.backend.room_overrides(room_id).is_some() {
                None
            } else {
                Some("房间池中还没有该直播间的配置记录，请先刷新直播间。".into())
            };
            app.live.room_config_id = Some(room_id);
            app.sheet_room_open = true;
        }
    }
}

fn room_info<'a>(infos: &'a [(u32, LiveRoomInfo)], room_id: u32) -> Option<&'a LiveRoomInfo> {
    infos.iter().find(|(id, _)| *id == room_id).map(|(_, info)| info)
}

/// Authoritative monitor mode for a room, read from the same snapshot the
/// cards render (`recorder.rooms`), with the recording store as fallback.
fn snapshot_room_mode(app: &DesktopApp, room_id: u32) -> Option<MonitorMode> {
    app.snapshot
        .recorder
        .rooms
        .iter()
        .find(|room| room.room_id == room_id)
        .map(|room| room.monitor_mode)
        .or_else(|| {
            app.snapshot
                .recording
                .rooms
                .iter()
                .find(|room| room.room_id == room_id)
                .map(|room| room.effective_monitor_mode())
        })
}

/// Passive danmaku state for one room card: transport health plus the
/// non-secret persisted auth descriptor (mode, account label, degraded reason).
type DanmakuRoomStatus = (
    u32,
    bililiveloom_core::recording::DanmakuSessionState,
    bililiveloom_core::recording::DanmakuAuthMode,
    Option<String>,
    Option<String>,
);

/// Human-readable explanation for a persisted degraded auth reason. Unknown
/// values fall back to a generic text; nothing here is credential material.
fn danmaku_degraded_reason_label(reason: Option<&str>) -> &'static str {
    use bililiveloom_core::recording::{
        DANMAKU_AUTH_DEGRADED_AUTH_FAILED, DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE,
    };
    if reason == Some(DANMAKU_AUTH_DEGRADED_CREDENTIAL_UNAVAILABLE) {
        "所选账户凭据不可用/账户已失效，已改用匿名采集"
    } else if reason == Some(DANMAKU_AUTH_DEGRADED_AUTH_FAILED) {
        "账户认证失败，已回退到匿名采集"
    } else {
        "已回退到匿名采集"
    }
}

fn rooms_tab(
    ui: &mut Ui<'_>,
    app: &mut DesktopApp,
    recorder: &RecorderCached,
    infos: &[(u32, LiveRoomInfo)],
    store: &RecordingStore,
    act: &mut LiveAct,
) {
    let t = ui.theme();
    // Filter bar: room/account search, recording state, live state and quick actions.
    widgets::card(ui, |ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text_input(&mut app.live.search).placeholder("输入房间号 / 主播").w(190);
            ui.select(
                &mut app.live.record_filter,
                &[(0usize, "录制状态"), (1, "录制中"), (2, "未录制")],
            ).w(132);
            ui.select(
                &mut app.live.live_filter,
                &[(0usize, "直播状态"), (1, "直播中"), (2, "未开播")],
            ).w(132);
            ui.spacer();
            if ui.button("直播记录").icon(IconName::History).ghost().small().clicked() {
                *act = LiveAct::SwitchTab(LiveTab::History);
            }
            if ui.button("录制尝试").icon(IconName::Play).ghost().small().clicked() {
                *act = LiveAct::SwitchTab(LiveTab::Attempts);
            }
            if ui.button("监控室").icon(IconName::Monitor).ghost().small().clicked() {
                *act = LiveAct::SwitchTab(LiveTab::Monitor);
            }
            let refresh_busy = app.async_rt.is_pending("live.sync");
            if ui.button(if refresh_busy { "刷新中…" } else { "刷新" }).icon(IconName::Refresh).outline().small().disabled(refresh_busy || !recorder.running).clicked() {
                *act = LiveAct::RefreshAll;
            }
        });
    });

    let query = app.live.search.trim().to_lowercase();
    let record_filter = app.live.record_filter;
    let live_filter = app.live.live_filter;
    let mut rooms = recorder.rooms.clone();
    rooms.retain(|room| {
        let info = room_info(infos, room.room_id);
        // Off rooms are not polled and must never render a stale cached live
        // state; the projection also reports is_streaming=false for them.
        let live_now = room.monitor_mode != MonitorMode::Off
            && (room.is_streaming || info.is_some_and(|i| i.live_status == 1));
        let name = if !room.name.trim().is_empty() {
            room.name.clone()
        } else if let Some(i) = info {
            i.uname.clone()
        } else {
            room.display_name()
        };
        let matches_query = query.is_empty()
            || room.room_id.to_string().contains(&query)
            || name.to_lowercase().contains(&query);
        let matches_record = match record_filter {
            1 => room.is_recording,
            2 => !room.is_recording,
            _ => true,
        };
        let matches_live = match live_filter {
            1 => live_now,
            2 => !live_now,
            _ => true,
        };
        matches_query && matches_record && matches_live
    });
    // Keep card positions stable while live/recording state changes: CPUI
    // menus are bound to tree position, so reordering under an open "more"
    // menu could otherwise retarget the next action to another room.
    rooms.sort_by_key(|r| r.room_id);
    // Passive session-bound danmaku status: transport health of the room's
    // current LiveSession capture, if one exists. There is no manual start/stop.
    let danmaku_by_room: Vec<DanmakuRoomStatus> = app
        .snapshot
        .recording
        .sessions
        .iter()
        .filter(|session| session.state != bililiveloom_core::recording::LiveSessionState::Ended)
        .filter_map(|session| {
            let danmaku_id = session.danmaku_session.as_deref()?;
            app.snapshot
                .recording
                .danmaku_sessions
                .iter()
                .find(|danmaku| danmaku.id == danmaku_id)
                .map(|danmaku| {
                    (
                        session.room_id,
                        danmaku.state,
                        danmaku.auth,
                        danmaku.auth_account_label.clone(),
                        danmaku.auth_degraded_reason.clone(),
                    )
                })
        })
        .collect();

    if rooms.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::Video,
                if recorder.rooms.is_empty() { "还没有订阅直播间" } else { "没有符合条件的直播间" },
                "在上方输入 B 站直播间号添加，或调整筛选条件。“自动监控”会在开播时自动录制；“手动监控”仍会检查开播并可手动开始；“停止监控”后不再检查开播（当前录像会继续录到结束）。",
                None,
            );
        });
        return;
    }

    ui.grid(210.0).w_fill().gap(12).children(|ui| {
        for room in &rooms {
            let info = room_info(infos, room.room_id);
            let live_now = room.monitor_mode != MonitorMode::Off
                && (room.is_streaming || info.is_some_and(|i| i.live_status == 1));
            let name = if !room.name.trim().is_empty() {
                room.name.clone()
            } else if let Some(i) = info {
                i.uname.clone()
            } else {
                room.display_name()
            };
            let title = info
                .map(|i| i.title.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| room.title.clone());
            let area = info
                .map(|i| i.area.clone())
                .filter(|s| !s.is_empty())
                .or_else(|| room.parent_area_name.clone().filter(|s| !s.is_empty()))
                .unwrap_or_default();
            let last_record = history::latest_session_for_room(store, room.room_id)
                .map(|s| format!("上次录制：{}", widgets::ago(s.updated_at)))
                .unwrap_or_else(|| "上次录制：暂无".into());
            let danmaku_status = danmaku_by_room
                .iter()
                .find(|(id, ..)| *id == room.room_id)
                .map(|(_, state, auth, label, reason)| {
                    (*state, *auth, label.clone(), reason.clone())
                });
            let cover_bg = if room.is_recording {
                theme::live_bg(&t)
            } else if live_now {
                theme::accent_soft(&t)
            } else {
                theme::inset_bg(&t)
            };
            let live_fg = theme::live_color(&t);
            ui.container(
                Style::column()
                    .w_fill()
                    .p(8)
                    .gap(8)
                    .bg(t.surface)
                    .border(1, if room.is_recording { live_fg } else { t.border })
                    .rounded(t.radius_lg),
            )
            .children(|ui| {
                ui.container(
                    Style::column()
                        .w_fill()
                        .h(96.0)
                        .p(8)
                        .gap(4)
                        .bg(cover_bg)
                        .rounded(t.radius),
                )
                .children(|ui| {
                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                        if room.is_recording {
                            widgets::badge(ui, "录制中", widgets::Tone::Live);
                        } else if live_now {
                            widgets::badge(ui, "直播中", widgets::Tone::Accent);
                        } else {
                            widgets::badge(ui, "未开播", widgets::Tone::Neutral);
                        }
                        match room.monitor_mode {
                            MonitorMode::Auto => widgets::badge(ui, "自动", widgets::Tone::Success),
                            MonitorMode::Manual => widgets::badge(ui, "手动监控", widgets::Tone::Neutral),
                            MonitorMode::Off => widgets::badge(ui, "监控已停", widgets::Tone::Neutral),
                        }
                        if room.monitor_mode == MonitorMode::Auto && room.skip_current_live && live_now {
                            widgets::badge(ui, "本场已跳过", widgets::Tone::Warning);
                        }
                        if let Some((state, auth, account_label, _)) = &danmaku_status {
                            let (label, tone) = match state {
                                bililiveloom_core::recording::DanmakuSessionState::Connecting => {
                                    ("弹幕连接中", widgets::Tone::Accent)
                                }
                                bililiveloom_core::recording::DanmakuSessionState::Receiving => {
                                    ("弹幕接收中", widgets::Tone::Live)
                                }
                                bililiveloom_core::recording::DanmakuSessionState::Reconnecting => {
                                    ("弹幕重连中", widgets::Tone::Warning)
                                }
                                bililiveloom_core::recording::DanmakuSessionState::Stopped => {
                                    ("弹幕已停止", widgets::Tone::Neutral)
                                }
                            };
                            widgets::badge(ui, label, tone);
                            match auth {
                                bililiveloom_core::recording::DanmakuAuthMode::Anonymous => {}
                                bililiveloom_core::recording::DanmakuAuthMode::Authenticated => {
                                    let label = account_label
                                        .clone()
                                        .unwrap_or_else(|| "已选账户".into());
                                    widgets::badge(
                                        ui,
                                        format!("弹幕账户「{label}」"),
                                        widgets::Tone::Accent,
                                    );
                                }
                                bililiveloom_core::recording::DanmakuAuthMode::Degraded => {
                                    widgets::badge(
                                        ui,
                                        "弹幕已降级为匿名",
                                        widgets::Tone::Warning,
                                    );
                                }
                            }
                        }
                    });
                    ui.spacer();
                    ui.row().w_fill().items_end().gap(6).children(|ui| {
                        ui.text(if title.is_empty() { format!("房间 {}", room.room_id) } else { title })
                            .text_sm()
                            .font_medium()
                            .w_fill()
                            .truncate();
                        if ui.button("详情").ghost().small().clicked() {
                            *act = LiveAct::SwitchTab(LiveTab::Monitor);
                        }
                    });
                });
                if let Some((
                    _,
                    bililiveloom_core::recording::DanmakuAuthMode::Degraded,
                    _,
                    reason,
                )) = &danmaku_status
                {
                    widgets::hint(
                        ui,
                        format!(
                            "弹幕已降级为匿名：{}",
                            danmaku_degraded_reason_label(reason.as_deref())
                        ),
                    );
                }
                widgets::hint(ui, last_record);
                ui.row().w_fill().gap(7).items_center().children(|ui| {
                    ui.avatar(&name).size(24.0).bg(theme::accent_soft(&t)).text_color(t.accent);
                    ui.column().w_fill().gap(3).children(|ui| {
                        ui.text(&name).text_sm().font_medium().truncate();
                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            widgets::badge(ui, "Bilibili", widgets::Tone::Neutral);
                            if !area.is_empty() {
                                widgets::badge(ui, area, widgets::Tone::Neutral);
                            }
                        });
                    });
                });
                ui.container(Style::row().w_fill().h(1.0).bg(t.border)).children(|_| {});
                ui.row().w_fill().gap(4).items_center().children(|ui| {
                    // "自动录制" switch = Auto <-> Manual. Off is only entered
                    // through "停止监控"; from Off, turning the switch on
                    // restores Auto. The switch never touches an active runtime.
                    let mut auto = room.monitor_mode == MonitorMode::Auto;
                    if ui
                        .switch(&mut auto, "自动录制")
                        .tooltip("开启自动监控；关闭后仍会检查开播状态，可手动录制")
                        .changed()
                    {
                        *act = LiveAct::SetMode(
                            room.room_id,
                            if auto { MonitorMode::Auto } else { MonitorMode::Manual },
                        );
                    }
                    ui.spacer();
                    if room.is_recording {
                        if ui.button("停止").icon(IconName::Stop).outline().small().clicked() {
                            *act = LiveAct::StopRoom(room.room_id);
                        }
                    } else if ui.button("录制").icon(IconName::Play).outline().small().clicked() {
                        *act = LiveAct::StartRoom(room.room_id);
                    }
            // FFmpeg, mesio and the embedded engine all use the per-room managed
                    // supervisor, so inherited room configuration applies.
                    let can_cut = room.is_recording
                        && app
                            .snapshot
                            .recording
                            .attempts
                            .iter()
                            .rev()
                            .find(|attempt| {
                                attempt.room_id == room.room_id && !attempt.state.is_terminal()
                            })
                            .is_some_and(|attempt| attempt.engine == EngineKind::BililiveFlv);
                    let more = ui
                        .button("更多")
                        .icon(IconName::More)
                        .ghost()
                        .small()
                        .icon_only()
                        .tooltip("更多房间操作")
                        .response();
                    let menu_action = ui.dropdown_menu(&more).children(|ui| {
                        if can_cut
                            && ui
                                .menu_item("手动切割分段")
                                .description("仅内嵌录播姬引擎：立即关闭当前分段并开始下一个")
                                .clicked()
                        {
                            return Some(LiveAct::CutRoom(room.room_id));
                        }
                        if ui
                            .menu_item("房间录制配置")
                            .description("逐字段继承全局设置，可按房间覆盖")
                            .clicked()
                        {
                            return Some(LiveAct::ConfigRoom(room.room_id));
                        }
                        ui.menu_separator();
                        if room.monitor_mode == MonitorMode::Auto {
                            if room.skip_current_live {
                                if ui
                                    .menu_item("恢复本场自动录制")
                                    .description("清除本场跳过标记；重新开播后仍会按自动监控处理")
                                    .clicked()
                                {
                                    return Some(LiveAct::ClearSkip(room.room_id));
                                }
                            } else if live_now && !room.is_recording
                                && ui
                                    .menu_item("本场跳过（下播后恢复）")
                                    .description("仅跳过当前这一场直播；手动开始、重新开播或重新开启自动监控后恢复")
                                    .clicked()
                            {
                                return Some(LiveAct::SkipLive(room.room_id));
                            }
                        }
                        if room.monitor_mode != MonitorMode::Off {
                            if ui
                                .menu_item("停止监控（不中断录像）")
                                .description("不再检查开播并停止自动录制；当前录像会继续录到结束")
                                .clicked()
                            {
                                return Some(LiveAct::SetMode(room.room_id, MonitorMode::Off));
                            }
                        } else {
                            if ui
                                .menu_item("恢复自动监控")
                                .description("重新检查开播，并在开播时自动开始录制")
                                .clicked()
                            {
                                return Some(LiveAct::SetMode(room.room_id, MonitorMode::Auto));
                            }
                            if ui
                                .menu_item("改为手动监控")
                                .description("只检查开播状态，是否录制由你手动决定")
                                .clicked()
                            {
                                return Some(LiveAct::SetMode(room.room_id, MonitorMode::Manual));
                            }
                        }
                        if ui.menu_item("刷新直播间状态").clicked() {
                            return Some(LiveAct::RefreshRoom(room.room_id));
                        }
                        if ui.menu_item("查看录制历史").clicked() {
                            return Some(LiveAct::SwitchTab(LiveTab::History));
                        }
                        if ui.menu_item("从录制池移除").danger().clicked() {
                            return Some(LiveAct::RemoveRoom(room.room_id));
                        }
                        None
                    });
                    if let Some(Some(chosen)) = menu_action {
                        *act = chosen;
                    }
                });
            });
        }
    });
}

fn history_tab(
    ui: &mut Ui<'_>,
    store: &RecordingStore,
    sessions: &[&LiveSession],
    selected: Option<&LiveSession>,
    act: &mut LiveAct,
) {
    if sessions.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::History,
                "还没有直播记录",
                "这里显示录制存储中的场次与视频文件：本机 FFmpeg、mesio 与内嵌录播姬的录制，以及外部录播姬通过 WebHook 上报的记录。DDTV / oneLiveRec 等其他 WebHook 事件只用于幂等去重与自动化，不会出现在这里；升级前旧版 live.json 的场次会一次性导入。",
                None,
            );
        });
        return;
    }
    ui.row().w_fill().gap(16).items_start().children(|ui| {
        ui.column().w(310.0).gap(8).children(|ui| {
            widgets::section_header(ui, "场次", &format!("共 {} 场直播", sessions.len()));
            for session in sessions.iter().take(80) {
                let is_selected = selected.is_some_and(|s| s.id == session.id);
                let title = if session.title.trim().is_empty() { "（无标题）" } else { session.title.as_str() };
                let totals = history::session_totals(store, session);
                widgets::action_card(ui, is_selected, |ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text(if session.room_name.trim().is_empty() { format!("直播间 {}", session.room_id) } else { session.room_name.clone() }).font_medium().w_fill().truncate();
                        if session.state != bililiveloom_core::recording::LiveSessionState::Ended {
                            widgets::badge(ui, history::session_state_label(session.state), session_state_tone(session.state));
                        }
                        if ui.button(if is_selected { "当前" } else { "查看" }).small().ghost().clicked() {
                            *act = LiveAct::OpenSession(session.id.clone());
                        }
                    });
                    ui.text(title).text_sm().muted().truncate();
                    ui.text(format!("{} 个文件 · {} · {}", totals.videos, human_size(totals.bytes), widgets::ago(session.updated_at))).text_sm().muted();
                });
            }
        });

        ui.column().w_fill().gap(12).children(|ui| {
            let Some(session) = selected else {
                widgets::hint(ui, "选择左侧一个场次查看文件。");
                return;
            };
            let totals = history::session_totals(store, session);
            let attempts = history::session_attempt_count(store, session);
            widgets::card(ui, |ui| {
                ui.row().w_fill().items_start().gap(10).children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.heading(if session.title.trim().is_empty() { "（无标题直播）" } else { session.title.as_str() });
                        ui.text(format!("{} · 直播间 {}", session.room_name, session.room_id)).text_sm().muted();
                    });
                    widgets::badge(ui, history::session_state_label(session.state), session_state_tone(session.state));
                });
                ui.row().w_fill().gap(20).children(|ui| {
                    widgets::stat_cell(ui, "文件", totals.videos, "", None);
                    widgets::stat_divider(ui);
                    widgets::stat_cell(ui, "体积", human_size(totals.bytes), "", None);
                    widgets::stat_divider(ui);
                    widgets::stat_cell(ui, "媒体时长", human_duration(totals.duration_seconds), "", None);
                    widgets::stat_divider(ui);
                    widgets::stat_cell(ui, "开始", widgets::short_time(session.started_at), "", None);
                });
                if attempts > 1 {
                    widgets::hint(ui, format!("这个场次包含 {attempts} 次录制尝试，下面按时间列出所有尝试产生的视频文件。"));
                }
            });
            let videos = history::session_video_media(store, session);
            if videos.is_empty() {
                widgets::hint(ui, "这个场次没有视频文件记录。");
            }
            for file in videos {
                let ext = extension_lower(&file.path);
                let is_video = bililiveloom_core::media::VIDEO_EXTENSIONS.contains(&ext.as_str());
                let exists = std::path::Path::new(&file.path).is_file();
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_start().children(|ui| {
                        ui.column().w_fill().gap(3).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text(if file.relative_path.trim().is_empty() { file.path.clone() } else { file.relative_path.clone() }).font_medium().truncate();
                                let tone = match file.state {
                                    MediaFileState::Closed => widgets::Tone::Success,
                                    MediaFileState::Failed => widgets::Tone::Danger,
                                    MediaFileState::Missing => widgets::Tone::Warning,
                                    MediaFileState::Opening | MediaFileState::Writing => widgets::Tone::Live,
                                    MediaFileState::Finalizing => widgets::Tone::Warning,
                                };
                                widgets::badge(ui, history::media_state_label(file.state), tone);
                                if file.state != MediaFileState::Missing && !exists {
                                    widgets::badge(ui, "盘上未找到", widgets::Tone::Warning);
                                }
                            });
                            ui.text(file.path.clone()).text_sm().mono().muted().truncate();
                            ui.text(format!("{} · {}", human_size(file.size_bytes), file.duration_seconds.map(human_duration).unwrap_or_else(|| "时长未知".into()))).text_sm().muted();
                        });
                        ui.flow().gap(6).children(|ui| {
                            if ui.button("打开位置").icon(IconName::FolderOpen).outline().small().disabled(!exists).clicked() {
                                *act = LiveAct::OpenPath(file.path.clone());
                            }
                            if is_video && exists {
                                if ui.button("压制成片").icon(IconName::Film).primary().small().clicked() {
                                    let sub = find_subtitle_for(&file.path);
                                    *act = LiveAct::CreateFrom { video: file.path.clone(), subtitle: sub };
                                }
                                if ui.button("转码").icon(IconName::Refresh).outline().small().clicked() {
                                    *act = LiveAct::ToolFrom(ToolsTab::Transcode, file.path.clone());
                                }
                                if ui.button("上传").icon(IconName::Upload).outline().small().clicked() {
                                    *act = LiveAct::UploadFrom(file.path.clone());
                                }
                            }
                        });
                    });
                });
            }
        });
    });
}

fn session_state_tone(state: bililiveloom_core::recording::LiveSessionState) -> widgets::Tone {
    match state {
        bililiveloom_core::recording::LiveSessionState::Live => widgets::Tone::Live,
        bililiveloom_core::recording::LiveSessionState::Ending => widgets::Tone::Warning,
        bililiveloom_core::recording::LiveSessionState::Ended => widgets::Tone::Neutral,
    }
}

fn attempts_tab(ui: &mut Ui<'_>, app: &mut DesktopApp, act: &mut LiveAct) {
    let store = &app.snapshot.recording;
    let total = store.attempts.len();
    let mut active: Vec<_> = store
        .attempts
        .iter()
        .filter(|attempt| !attempt.state.is_terminal())
        .collect();
    let mut finished: Vec<_> = store
        .attempts
        .iter()
        .filter(|attempt| attempt.state.is_terminal())
        .collect();
    active.sort_by(|left, right| right.created_at.cmp(&left.created_at));
    finished.sort_by(|left, right| right.created_at.cmp(&left.created_at));
    if total == 0 {
        widgets::inset(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::Play,
                "还没有录制尝试",
                            "FFmpeg、mesio 与内嵌录播姬每次启动录制都会在这里留下会话、尝试与文件记录；外部录播姬通过 WebHook 上报的事件也会汇总到同一份录制存储。",
                None,
            );
        });
        return;
    }
    let shown_finished = finished.len().min(80);
    widgets::hint(ui, format!(
        "共 {total} 次录制尝试 · 进行中的 {} 次始终显示，已结束显示最近 {shown_finished} 次 · 最旧的已结束会话会自动清理",
        active.len()
    ));
    let attempts: Vec<_> = active.into_iter().chain(finished.into_iter().take(shown_finished)).collect();
    for attempt in attempts {
        let session = store.sessions.iter().find(|session| session.id == attempt.session_id);
        let room_name = session
            .map(|session| session.room_name.clone())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| format!("直播间 {}", attempt.room_id));
        let title = session
            .map(|session| session.title.clone())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| "（无标题）".into());
        let (state_label, tone) = match attempt.state {
            AttemptState::Preparing => ("准备中", widgets::Tone::Neutral),
            AttemptState::Running => ("录制中", widgets::Tone::Live),
            AttemptState::Stopping | AttemptState::Finalizing => ("收尾中", widgets::Tone::Warning),
            AttemptState::Completed => ("已完成", widgets::Tone::Success),
            AttemptState::Failed => ("失败", widgets::Tone::Danger),
            AttemptState::Cancelled => ("已取消", widgets::Tone::Neutral),
        };
        let engine = engine_kind_label(attempt.engine);
        widgets::card(ui, |ui| {
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                widgets::badge(ui, state_label, tone);
                ui.text(format!("{room_name} · {}", attempt.room_id)).font_medium().truncate();
                ui.spacer();
                widgets::badge(ui, engine, widgets::Tone::Neutral);
                widgets::hint(ui, widgets::ago(attempt.created_at));
            });
            ui.text(title).text_sm().muted().w_fill().truncate();
            let started = attempt.started_at.map(widgets::ago).unwrap_or_else(|| "尚未开始".into());
            ui.text(format!("尝试 #{} · 开始 {started} · {}", attempt.seq, match attempt.trigger {
                bililiveloom_core::recording::AttemptTrigger::Auto => "自动",
                bililiveloom_core::recording::AttemptTrigger::Manual => "手动",
                bililiveloom_core::recording::AttemptTrigger::Retry => "重试",
                bililiveloom_core::recording::AttemptTrigger::Fallback => "回退",
            })).text_sm().muted();
            match &attempt.config {
                Some(config) => widgets::hint(ui, config.summary()),
                None => widgets::hint(ui, "旧记录未保存配置快照"),
            }
            if attempt.requested_engine.is_some_and(|requested| requested != attempt.engine) {
                let requested = attempt.requested_engine.map(engine_kind_label).unwrap_or("未知");
                widgets::hint(
                    ui,
                    format!(
                        "引擎回退：请求 {} → 实际 {} · 原因：{}",
                        requested,
                        engine_kind_label(attempt.engine),
                        attempt.fallback_reason.as_deref().unwrap_or("未记录")
                    ),
                );
            } else if let Some(reason) = &attempt.fallback_reason {
                widgets::hint(ui, format!("引擎回退原因：{reason}"));
            }
            for warning in &attempt.warnings {
                widgets::hint(ui, format!("录制提示：{warning}"));
            }
            if let Some(error) = &attempt.error {
                widgets::inline_error(ui, &error.message);
            }
            let media: Vec<_> = store
                .media_files
                .iter()
                .filter(|media| media.session_id == attempt.session_id)
                .filter(|media| {
                    matches!(
                        &media.owner,
                        bililiveloom_core::recording::MediaFileOwner::Attempt(owner) if owner == &attempt.id
                    )
                })
                .collect();
            if media.is_empty() {
                widgets::hint(ui, "这个尝试尚未产生媒体文件");
            }
            for media in media {
                let (media_label, media_tone) = match media.state {
                    MediaFileState::Opening | MediaFileState::Writing => ("写入中", widgets::Tone::Live),
                    MediaFileState::Finalizing => ("校验中", widgets::Tone::Warning),
                    MediaFileState::Closed => ("已关闭", widgets::Tone::Success),
                    MediaFileState::Failed => ("失败", widgets::Tone::Danger),
                    MediaFileState::Missing => ("文件缺失", widgets::Tone::Danger),
                };
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    if media.kind == MediaFileKind::Danmaku {
                        widgets::badge(ui, "弹幕 XML", widgets::Tone::Accent);
                    }
                    widgets::badge(ui, media_label, media_tone);
                    ui.text(std::path::Path::new(&media.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| media.path.clone()))
                        .text_sm()
                        .w_fill()
                        .truncate();
                    if media.size_bytes > 0 {
                        widgets::hint(ui, human_size(media.size_bytes));
                    }
                });
                if media.kind == MediaFileKind::Danmaku {
                    // Session-bound danmaku sidecars are same-base XML under
                    // their video segment; show that pairing cheaply here.
                    let base = std::path::Path::new(&media.path).with_extension("");
                    let paired_video = store.media_files.iter().find(|candidate| {
                        candidate.kind == MediaFileKind::Video
                            && candidate.session_id == attempt.session_id
                            && std::path::Path::new(&candidate.path).with_extension("") == base
                    });
                    match paired_video {
                        Some(video) => widgets::hint(
                            ui,
                            format!(
                                "同名 XML · 对应视频 {}",
                                std::path::Path::new(&video.path)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| video.path.clone())
                            ),
                        ),
                        None => widgets::hint(ui, "同名 XML（未找到对应的视频分段记录）"),
                    }
                }
            }
        });
    }
}

fn find_subtitle_for(video: &str) -> Option<String> {
    let p = std::path::Path::new(video);
    for ext in ["xml", "ass", "ssa", "srt"] {
        let candidate = p.with_extension(ext);
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn monitor_tab(
    ui: &mut Ui<'_>,
    recorder: &RecorderCached,
    infos: &[(u32, LiveRoomInfo)],
    act: &mut LiveAct,
) {
    if recorder.rooms.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::empty_block(ui, IconName::Monitor, "监控室还是空的", "先在直播录制页卡片区添加 B 站直播间，这里会用状态卡同屏展示开播、录制与监控方式（自动监控 / 手动监控 / 监控已停）。", None);
        });
        return;
    }
    ui.grid(300.0).w_fill().gap(12).children(|ui| {
        for room in &recorder.rooms {
            let info = room_info(infos, room.room_id);
            let live_now = room.monitor_mode != MonitorMode::Off
                && (room.is_streaming || info.is_some_and(|i| i.live_status == 1));
            let name = if !room.name.trim().is_empty() { room.name.clone() } else if let Some(i) = info { i.uname.clone() } else { room.display_name() };
            widgets::card(ui, |ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let t = ui.theme();
                    widgets::dot(ui, if room.is_recording { theme::live_color(&t) } else if live_now { theme::calm_color(&t) } else { t.muted_foreground }, 9.0);
                    ui.text(name.clone()).font_semibold().w_fill().truncate();
                    if room.is_recording {
                        widgets::badge(ui, "录制中", widgets::Tone::Live);
                    } else if room.monitor_mode == MonitorMode::Off {
                        widgets::badge(ui, "未监控", widgets::Tone::Neutral);
                    } else if live_now {
                        widgets::badge(ui, "直播中", widgets::Tone::Accent);
                    } else {
                        widgets::badge(ui, "未开播", widgets::Tone::Neutral);
                    }
                });
                ui.text(format!(
                    "直播间 {} · {}{}",
                    room.room_id,
                    room.monitor_mode.label(),
                    if room.monitor_mode == MonitorMode::Auto && room.skip_current_live {
                        " · 本场已跳过"
                    } else {
                        ""
                    }
                )).text_sm().muted();
                let title = info.map(|i| i.title.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| room.title.clone());
                ui.text(if title.is_empty() { "尚未取得直播标题".into() } else { title }).w_fill();
                if let Some(i) = info {
                    let mut meta = Vec::new();
                    if !i.area.is_empty() { meta.push(i.area.clone()); }
                    // Popularity is live-status data from the last poll; an Off
                    // room is no longer polled, so never render it as current.
                    if room.monitor_mode != MonitorMode::Off && i.online > 0 {
                        meta.push(format!("人气 {}", i.online));
                    }
                    if !meta.is_empty() {
                        ui.text(meta.join(" · ")).text_sm().muted();
                    }
                } else {
                }
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if room.is_recording {
                        if ui.button("停止录制").small().outline().clicked() {
                            *act = LiveAct::StopRoom(room.room_id);
                        }
                    } else if ui.button("开始录制").small().outline().clicked() {
                        *act = LiveAct::StartRoom(room.room_id);
                    }
                    if ui.button("刷新").small().ghost().clicked() {
                        *act = LiveAct::RefreshRoom(room.room_id);
                    }
                });
            });
        }
    });
}

fn room_config_sheet(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let Some(room_id) = app.live.room_config_id else {
        return;
    };
    let settings = app.snapshot.settings.clone();
    let accounts = app.snapshot.accounts.accounts.clone();
    let base = bililiveloom_core::recording::resolve_effective_config(
        &settings,
        &bililiveloom_core::recording::RoomOverrides::default(),
    )
    .ok();
    let room_name = app
        .snapshot
        .recorder
        .rooms
        .iter()
        .find(|room| room.room_id == room_id)
        .map(|room| room.display_name())
        .unwrap_or_else(|| format!("直播间 {room_id}"));
    let current_mode = snapshot_room_mode(app, room_id).unwrap_or(app.live.room_config_initial_mode);
    let previous_error = app.live.room_config_error.clone();
    let mut save = false;
    let mut cancel = false;
    ui.sheet("room.config")
        .title(format!("房间配置 · {room_name}"))
        .description("监控方式（自动监控 / 手动监控 / 停止监控）是逐房间的独立设置，不属于下面的逐字段覆盖，也不受“全部恢复继承”影响。未覆盖的字段逐项继承全局设置；这里只影响这个直播间。内容与录制选项在下一个新的录制会话开始时冻结并沿用整场（回退、重试不重新读取）；弹幕采集开关与采集账户从下一次直播会话起生效；监控时段、标题关键词与检查间隔等调度设置仍即时生效。")
        .size(680.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    // Bind directly to the persistent form draft: CPUI is
                    // immediate-mode, so a per-frame local clone would discard
                    // every edit before Save can be pressed.
                    let draft = &mut app.live.room_overrides;
                    let selected_engine = draft.engine.unwrap_or(settings.recorder_engine);
                    let is_flv_only = selected_engine.is_flv_only();
                    let is_ffmpeg = selected_engine == RecorderEngine::Ffmpeg;
                    if let Some(err) = &previous_error {
                        widgets::inline_error(ui, err);
                    }
                    // Monitor mode is per-room intent, not an override field.
                    // The draft is local and initialized when the sheet opens;
                    // saving it issues a separate set_room_monitor_mode call.
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        ui.text("监控方式").text_sm().font_medium();
                        widgets::badge(
                            ui,
                            format!("当前：{}", current_mode.label()),
                            widgets::Tone::Neutral,
                        );
                    });
                    let mode_choices = [
                        (MonitorMode::Auto, "自动监控（开播自动录制）"),
                        (MonitorMode::Manual, "手动监控（检查开播并通知，不自动录制）"),
                        (
                            MonitorMode::Off,
                            "停止监控（不检查开播；当前录像会继续录到结束）",
                        ),
                    ];
                    ui.select(&mut app.live.room_config_mode, &mode_choices).w_fill();
                    match app.live.room_config_mode {
                        MonitorMode::Auto => widgets::hint(
                            ui,
                            "自动监控：开播时自动开始录制。切换到自动监控会清除本场跳过标记，并重新检查开播状态；开播时会自动开始录制。",
                        ),
                        MonitorMode::Manual => widgets::hint(
                            ui,
                            "手动监控：仍会检查开播并通知，但不会自动录制；需要时请在房间卡片上手动开始。",
                        ),
                        MonitorMode::Off => widgets::hint(
                            ui,
                            "停止监控：不再检查开播并停止后续自动录制；不会中断当前录像，当前录像会继续录到结束。之后仍可手动开始录制。",
                        ),
                    }
                    widgets::hint(
                        ui,
                        "监控方式只在保存时单独写入，修改后立即生效（不像内容配置那样等待下一个录制会话），也不需要开启“覆盖”。",
                    );
                    ui.separator();
                    ui.row().w_fill().items_center().children(|ui| {
                        widgets::hint(ui, "开关“覆盖”后该字段才使用房间值；关闭后恢复继承。");
                        ui.spacer();
                        if ui.button("全部恢复继承").ghost().small().clicked() {
                            *draft = bililiveloom_core::recording::RoomOverrides::default();
                        }
                    });
                    override_select(
                        ui,
                        "录制引擎",
                        &mut draft.engine,
                        settings.recorder_engine,
                        &RecorderEngine::ALL,
                    );
                    widgets::hint(ui, "引擎是每个房间的首选项：缺失、不支持该房间的输出格式/仅音频/直播源，或引擎在直播仍进行时失败，会自动回退一次到 FFmpeg。");
                    override_text(
                        ui,
                        "录制目录",
                        &mut draft.records_dir,
                        base.as_ref().map(|c| c.records_dir.value.as_str()).unwrap_or(settings.records_dir.as_str()),
                        "例如 D:\\录播",
                    );
                    override_u32(
                        ui,
                        "录制画质 qn（80–30000）",
                        &mut draft.quality,
                        base.as_ref().map(|c| c.quality.value).unwrap_or(settings.recorder_quality),
                        80..=30000,
                    );
                    let mesio_formats = [
                        (RecorderStreamFormat::Auto, "自动（FLV 优先）"),
                        (RecorderStreamFormat::Flv, "优先 FLV"),
                        (RecorderStreamFormat::FlvOnly, "强制 FLV"),
                    ];
                    let format_choices: &[(RecorderStreamFormat, &str)] = if is_flv_only {
                        &mesio_formats
                    } else {
                        &RecorderStreamFormat::ALL
                    };
                    override_select(
                        ui,
                        "直播流格式",
                        &mut draft.stream_format,
                        base.as_ref().map(|c| c.stream_format.value).unwrap_or(settings.recorder_stream_format),
                        format_choices,
                    );
                    override_select(
                        ui,
                        "直播流编码",
                        &mut draft.stream_codec,
                        base.as_ref().map(|c| c.stream_codec.value).unwrap_or(settings.recorder_stream_codec),
                        &RecorderStreamCodec::ALL,
                    );
                    let inherited_output_format = base
                        .as_ref()
                        .map(|c| c.output_format.value)
                        .unwrap_or(settings.recorder_output_format);
                    override_select(
                        ui,
                        "输出容器",
                        &mut draft.output_format,
                        inherited_output_format,
                        &RecorderOutputFormat::ALL,
                    );
                    let selected_output_format = draft.output_format.unwrap_or(inherited_output_format);
                    if selected_engine.is_flv_only()
                        && !matches!(
                            selected_output_format,
                            RecorderOutputFormat::Auto | RecorderOutputFormat::Flv
                        )
                    {
                        widgets::hint(
                            ui,
                            format!(
                                "当前引擎只输出 FLV；选择 {} 时会先尝试该引擎再自动回退一次 FFmpeg（Flv 以外的显式容器不会交给 mesio/内嵌引擎）。",
                                selected_output_format.label()
                            ),
                        );
                    }
                    let inherited_segment_mode = base
                        .as_ref()
                        .map(|c| c.segment_mode.value)
                        .unwrap_or(settings.recorder_segment_mode);
                    override_select(
                        ui,
                        "分段方式",
                        &mut draft.segment_mode,
                        inherited_segment_mode,
                        &RecorderSegmentMode::ALL,
                    );
                    let selected_segment_mode = draft.segment_mode.unwrap_or(inherited_segment_mode);
                    let segment_caps = bililiveloom_core::engine::capabilities(selected_engine);
                    match selected_segment_mode {
                        RecorderSegmentMode::Off => {
                            if selected_engine == RecorderEngine::BililiveFlv {
                                widgets::hint(ui, "内嵌录播姬即使关闭分段也使用 <base>_PART000.flv 作为最终文件名；不再额外改名。");
                            }
                        }
                        RecorderSegmentMode::Time => {
                            widgets::hint(
                                ui,
                                "按时间轮转：FFmpeg/mesio 输出 <base>_partNNN.<ext>，内嵌录播姬输出 <base>_PARTnnn.flv；下一次新的录制会话开始生效（同一会话的回退/重试沿用会话开始时的分段设置）。",
                            );
                        }
                        RecorderSegmentMode::Size => {
                            if !segment_caps.size_segmentation {
                                widgets::hint(
                                    ui,
                                    "当前引擎不支持原生按大小分段；在允许 FFmpeg 回退时会以 FFmpeg + 宿主 FLV 管道继续按大小分段（Size 保留，不降级为单文件）。",
                                );
                            } else if selected_engine == RecorderEngine::BililiveFlv {
                                widgets::hint(ui, "内嵌录播姬按大小轮转，分段文件保持最终 _PARTnnn.flv 名称；阈值按关键帧对齐，不是硬上限。");
                            } else if selected_engine == RecorderEngine::Mesio {
                                widgets::hint(ui, "mesio 通过 -O stdout 输出 FLV 流，由宿主按关键帧轮转并输出 <base>_partNNN.flv；阈值按中间 FLV 字节衡量，不是硬上限。HLS 源、仅音频等 mesio 能力外的请求会回退 FFmpeg 并保留 Size；不支持手动切割。");
                            } else {
                                widgets::hint(ui, "FFmpeg 由宿主 FLV 管道按关键帧轮转：阈值按中间 FLV 字节衡量（不是硬上限；TS 通常更大，MP4/MKV 略小），输出 <base>_partNNN.<ext>；不支持手动切割。");
                            }
                        }
                    }
                    if selected_segment_mode == RecorderSegmentMode::Time {
                        override_u32(
                            ui,
                            "分段时长（1–1440 分钟）",
                            &mut draft.segment_minutes,
                            base.as_ref()
                                .map(|c| c.segment_minutes.value)
                                .unwrap_or(settings.recorder_segment_minutes),
                            1..=1440,
                        );
                    } else if selected_segment_mode == RecorderSegmentMode::Size {
                        override_u64(
                            ui,
                            "分段大小（16–1048576 MiB）",
                            &mut draft.segment_size_mb,
                            base.as_ref()
                                .map(|c| c.segment_size_mb.value)
                                .unwrap_or(settings.recorder_segment_size_mb),
                            16..=1_048_576,
                        );
                    }
                    override_text(
                        ui,
                        "录制文件命名模板",
                        &mut draft.name_rule,
                        base.as_ref().map(|c| c.name_rule.value.as_str()).unwrap_or(settings.recorder_name_rule.as_str()),
                        "{room} {title} {time}",
                    );
                    override_bool(
                        ui,
                        "保存直播封面",
                        &mut draft.save_cover,
                        base.as_ref().map(|c| c.save_cover.value).unwrap_or(settings.recorder_save_cover),
                    );
                    override_u32(
                        ui,
                        "获取直播流重试次数（0–10）",
                        &mut draft.quality_retry,
                        base.as_ref().map(|c| c.quality_retry.value).unwrap_or(settings.recorder_quality_retry),
                        0..=10,
                    );
                    override_bool(
                        ui,
                        "录制结束后立即重试",
                        &mut draft.record_retry_immediately,
                        base.as_ref().map(|c| c.record_retry_immediately.value).unwrap_or(settings.recorder_record_retry_immediately),
                    );
                    if selected_engine != RecorderEngine::Mesio {
                        override_bool(
                            ui,
                            "仅录制音频",
                            &mut draft.only_audio,
                            base.as_ref().map(|c| c.only_audio.value).unwrap_or(settings.recorder_only_audio),
                        );
                    }
                    let only_audio_effective = draft
                        .only_audio
                        .unwrap_or(
                            base.as_ref()
                                .map(|c| c.only_audio.value)
                                .unwrap_or(settings.recorder_only_audio),
                        );
                    if only_audio_effective
                        && selected_output_format != RecorderOutputFormat::Auto
                    {
                        widgets::hint(ui, "仅录制音频只支持“自动（跟随源容器）”输出；当前组合会在保存或开始前被校验拒绝。");
                    }
                    override_bool(
                        ui,
                        "随录像保存弹幕（XML）",
                        &mut draft.danmaku_enabled,
                        base.as_ref().map(|c| c.danmaku_enabled.value).unwrap_or(settings.recorder_danmaku),
                    );
                    // Per-room danmaku capture account (tri-state): None inherits
                    // the global selector, Some(Anonymous) is explicit anonymous,
                    // Some(Account(id)) is explicit. Only eligible accounts are
                    // offered, but an explicit selection that has become unusable
                    // or was deleted stays visible and is never auto-switched.
                    let (global_account_label, global_account_unusable) =
                        global_danmaku_account_display(&settings, &accounts);
                    let mut account_key = match &draft.danmaku_account {
                        None => "inherit".to_string(),
                        Some(DanmakuAccountSelection::Anonymous) => "anonymous".to_string(),
                        Some(DanmakuAccountSelection::Account(id)) => {
                            format!("account:{}", id.trim())
                        }
                    };
                    let mut account_options: Vec<(String, String)> = vec![
                        (
                            "inherit".to_string(),
                            format!("继承全局（{global_account_label}）"),
                        ),
                        (
                            "anonymous".to_string(),
                            "匿名（不读取任何 Cookie）".to_string(),
                        ),
                    ];
                    for account in accounts.iter().filter(|account| {
                        bililiveloom_core::danmaku_capture_account_eligible(account)
                    }) {
                        account_options.push((
                            format!("account:{}", account.id),
                            danmaku_account_label(account),
                        ));
                    }
                    let selected_room_unusable = match &draft.danmaku_account {
                        Some(DanmakuAccountSelection::Account(id)) => !accounts.iter().any(
                            |account| {
                                account.id == id.trim()
                                    && bililiveloom_core::danmaku_capture_account_eligible(
                                        account,
                                    )
                            },
                        ),
                        _ => false,
                    };
                    if selected_room_unusable {
                        if let Some(DanmakuAccountSelection::Account(id)) = &draft.danmaku_account {
                            // Keep the unavailable/deleted explicit selection
                            // visible as the selected value; never auto-switch.
                            let label = accounts
                                .iter()
                                .find(|account| account.id == id.trim())
                                .map(|account| {
                                    format!("{}（当前不可用）", danmaku_account_label(account))
                                })
                                .unwrap_or_else(|| "已删除的账户（当前不可用）".to_string());
                            account_options.push((format!("account:{}", id.trim()), label));
                        }
                    }
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        ui.text("弹幕采集账户").text_sm().font_medium();
                        ui.spacer();
                        if draft.danmaku_account.is_some()
                            && ui.button("恢复继承全局").ghost().small().clicked()
                        {
                            draft.danmaku_account = None;
                        }
                    });
                    if ui.select(&mut account_key, &account_options).w_fill().changed() {
                        draft.danmaku_account = match account_key.as_str() {
                            "inherit" => None,
                            "anonymous" => Some(DanmakuAccountSelection::Anonymous),
                            other => other
                                .strip_prefix("account:")
                                .map(|id| DanmakuAccountSelection::Account(id.trim().to_string())),
                        };
                    }
                    if selected_room_unusable {
                        widgets::hint(
                            ui,
                            "当前选择的弹幕账户已不可用或已删除：该直播间下一次直播会话将改用匿名采集并标记为“已降级为匿名”（credential_unavailable），不会自动切换到全局账户或其他账户；请重新选择、改为匿名或恢复继承全局。",
                        );
                    } else if draft.danmaku_account.is_none() && global_account_unusable {
                        widgets::hint(
                            ui,
                            "继承的全局弹幕账户当前不可用或已删除：该直播间下一次直播会话将改用匿名采集并标记为“已降级为匿名”（credential_unavailable），不会自动切换到其他账户；可到全局设置重新选择，或在此改为匿名/指定账户。",
                        );
                    }
                    widgets::hint(
                        ui,
                        "弹幕采集账户：继承全局时跟随全局录制设置中的弹幕采集账户（当前值见上方括号）；也可为本直播间明确选择“匿名”（不读取任何 Cookie）或某个可用账户。所选账户与上传账户（“biliup_account”/biliup 当前 active 账户）完全无关，不会读取或修改上传账户。选择账户即明确同意：仅用该 biliup 命名账户的登录 Cookie 请求弹幕 token；Cookie 只在直播会话开始时读入内存，不写入录制数据、设置、日志或快照，会话结束即释放。采集账户在直播会话开始时冻结：保存后从下一次直播会话起生效，当前会话仍使用开始时读入的凭据直到结束；会话中修改全局/房间选择、删除或过期账户都不会改变当前会话。所选账户未知、不可用、已删除、UID 不符或凭据文件不可读时，下一次直播会话直接以匿名启动并标记“已降级为匿名”，不会回退到全局账户或其他账户。",
                    );
                    widgets::hint(
                        ui,
                        "随录制会话采集弹幕：FFmpeg、mesio 与内嵌录播姬都支持；没有录制会话就不采集。一个直播会话只建立一条弹幕 WebSocket，分段、重试与引擎回退都不会新开连接；只有被接受的有效视频分段才生成同名 .xml，空分段/无媒体尾部不生成。保存后从下一次直播会话起生效；只有这里的启用/停用与弹幕采集账户是逐房间的，礼物/SuperChat/舰长/房间变化/服务器时间戳/raw 开关在全局录制设置中。",
                    );
                    if selected_engine == RecorderEngine::Mesio {
                        widgets::hint(ui, "mesio 当前仅录制 FLV 视频，不支持仅音频；不满足时会尝试一次 FFmpeg 回退。");
                    } else if !is_ffmpeg {
                        widgets::hint(ui, "内嵌录播姬仅录制 FLV，支持仅音频。");
                    }
                    override_text(
                        ui,
                        "自定义直播流 CDN 主机",
                        &mut draft.custom_host,
                        base.as_ref().map(|c| c.custom_host.value.as_str()).unwrap_or(settings.recorder_custom_host.as_str()),
                        "留空 = 使用 B 站返回的主机",
                    );
                    override_text(
                        ui,
                        "标题关键词过滤",
                        &mut draft.title_keywords,
                        base.as_ref().map(|c| c.title_keywords.value.as_str()).unwrap_or(settings.recorder_title_keywords.as_str()),
                        "多个关键词用逗号分隔",
                    );
                    widgets::hint(ui, "标题关键词只阻止新的自动录制开始；已经开始的录制及其回退/重试不会被它中断。");
                    override_text(
                        ui,
                        "处理时段开始（HH:MM）",
                        &mut draft.handle_time_start,
                        base.as_ref().map(|c| c.handle_time_start.value.as_str()).unwrap_or(settings.recorder_handle_time_start.as_str()),
                        "留空 = 不限制",
                    );
                    override_text(
                        ui,
                        "处理时段结束（HH:MM）",
                        &mut draft.handle_time_end,
                        base.as_ref().map(|c| c.handle_time_end.value.as_str()).unwrap_or(settings.recorder_handle_time_end.as_str()),
                        "留空 = 不限制",
                    );
                    widgets::hint(ui, "监控时段只决定新的自动录制是否开始；已在录制中的会话不受影响。");
                    override_u64(
                        ui,
                        "直播间状态检查间隔（秒，不小于全局频率）",
                        &mut draft.monitor_interval_secs,
                        base.as_ref().map(|c| c.monitor_interval_secs.value).unwrap_or(settings.monitor_interval_secs),
                        base.as_ref().map(|c| c.monitor_interval_secs.value).unwrap_or(settings.monitor_interval_secs)..=3600,
                    );
                    let validation = bililiveloom_core::recording::resolve_effective_config(&settings, draft);
                    match &validation {
                        Ok(_) => widgets::hint(ui, "配置有效。未覆盖字段的来源由运行时逐项解析。"),
                        Err(errors) => {
                            for err in errors.iter().take(4) {
                                widgets::inline_error(ui, &err.to_string());
                            }
                        }
                    }
                });
            });
            let validation_ok = bililiveloom_core::recording::resolve_effective_config(
                &settings,
                &app.live.room_overrides,
            )
            .is_ok();
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").outline().clicked() {
                    cancel = true;
                }
                if ui.button("保存房间配置").icon(IconName::Save).primary().disabled(!validation_ok).clicked() {
                    save = true;
                }
            });
        });
    if cancel {
        app.live.room_config_id = None;
        app.live.room_config_error = None;
        // Cancel discards the monitor-mode draft too.
        app.live.room_config_mode = app.live.room_config_initial_mode;
        ui.close_dialog("room.config");
    }
    if save {
        let draft_overrides = app.live.room_overrides.clone();
        let draft_mode = app.live.room_config_mode;
        let stored_overrides = app.backend.room_overrides(room_id);
        let overrides_changed =
            stored_overrides.as_ref().map_or(true, |stored| *stored != draft_overrides);
        // Compare against the mode captured when the sheet opened (not the
        // live snapshot): an unchanged Auto draft must never call
        // set_room_monitor_mode, because Auto re-enables and clears the
        // current-live skip marker.
        let mode_changed = draft_mode != app.live.room_config_initial_mode;
        let mut saved_overrides = false;
        let mut saved_mode = false;
        let mut save_error: Option<String> = None;
        if overrides_changed {
            match app.backend.set_room_overrides(room_id, draft_overrides) {
                Ok(()) => saved_overrides = true,
                Err(err) => save_error = Some(err),
            }
        }
        // A failed overrides save must not silently drop the mode change:
        // keep the sheet open with both drafts intact so the user can retry.
        if save_error.is_none() && mode_changed {
            match app.backend.set_room_monitor_mode(room_id, draft_mode) {
                Ok(()) => saved_mode = true,
                Err(err) => {
                    save_error = Some(if saved_overrides {
                        format!(
                            "监控方式保存失败：{err}。其他房间配置已保存；请修正后重新保存监控方式。"
                        )
                    } else {
                        format!("监控方式保存失败：{err}")
                    });
                }
            }
        }
        match save_error {
            Some(err) => {
                app.live.room_config_error = Some(err.clone());
                app.async_rt.toast("保存房间配置失败", err, ToastTone::Danger);
            }
            None => {
                let detail = match (saved_overrides, saved_mode, draft_mode) {
                    (true, true, _) => "监控方式已更新；内容配置从下一个新的录制会话起生效；监控时段、标题关键词与检查间隔即时生效；弹幕采集开关与采集账户从下一次直播会话生效",
                    (false, true, MonitorMode::Auto) => {
                        "已切换为自动监控，并清除本场跳过标记；开播时将自动开始录制"
                    }
                    (false, true, MonitorMode::Manual) => {
                        "已切换为手动监控；仍会检查开播并通知，但不会自动录制"
                    }
                    (false, true, MonitorMode::Off) => {
                        "已停止监控；不再检查开播，当前录像会继续录到结束"
                    }
                    (true, false, _) => "内容配置从下一个新的录制会话起生效；监控时段、标题关键词与检查间隔即时生效；弹幕采集开关与采集账户从下一次直播会话生效",
                    (false, false, _) => "没有需要保存的修改",
                };
                app.live.room_config_id = None;
                app.live.room_config_error = None;
                let title = if saved_mode && !saved_overrides {
                    "监控方式已保存"
                } else {
                    "房间配置已保存"
                };
                app.async_rt.toast(title, detail, ToastTone::Success);
                ui.close_dialog("room.config");
            }
        }
    }
}

fn engine_kind_label(engine: EngineKind) -> &'static str {
    match engine {
        EngineKind::Ffmpeg => "FFmpeg",
        EngineKind::Bililive => "录播姬",
        EngineKind::Mesio => "mesio",
        EngineKind::BililiveFlv => "录播姬（内嵌引擎）",
    }
}

fn room_add_sheet(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let mut dialog_open = ui.is_dialog_open("room.add");
    if app.sheet_room_add_open {
        app.sheet_room_add_open = false;
        ui.open_dialog("room.add");
        dialog_open = true;
    }
    if !app.live.add_open {
        app.live.add_pending_request = None;
        if dialog_open {
            ui.close_dialog("room.add");
        }
        return;
    }
    if !dialog_open {
        // Escape/scrim closes the CPUI dialog without a callback; keep the
        // draft flag in sync so the next frame does not reopen it.
        app.live.add_open = false;
        app.live.add_pending_request = None;
        return;
    }
    let busy = app.async_rt.is_pending("live.add_room");
    let can_add = !app.live.add_room_input.trim().is_empty();
    let mut add = false;
    let mut cancel = false;
    ui.sheet("room.add")
        .title("添加 B 站直播间")
        .description("添加后会在当前引擎的常驻录制池中登记；弹幕随录制会话自动采集（默认匿名，可在全局录制设置或房间录制配置中明确选择账户），没有录制会话就不采集。逐房间的引擎、画质、目录、“随录像保存弹幕”与弹幕采集账户等配置在房间卡片的“更多 → 房间录制配置”中。")
        .size(520.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    if busy {
                        ui.field("直播间号或链接").children(|ui| {
                            ui.text(app.live.add_room_input.trim()).w_fill();
                        });
                        widgets::hint(ui, format!("自动录制：{}", if app.live.auto_record { "开启" } else { "关闭" }));
                        widgets::hint(ui, "正在读取直播间信息，请稍候…");
                    } else {
                        let mut submitted = false;
                        ui.field("直播间号或链接").children(|ui| {
                            submitted = ui
                                .text_input(&mut app.live.add_room_input)
                                .w_fill()
                                .autofocus()
                                .placeholder("输入 B 站直播间号或 https://live.bilibili.com/5440")
                                .icon(IconName::Link)
                                .submitted();
                        });
                        if submitted && can_add {
                            add = true;
                        }
                        ui.switch(&mut app.live.auto_record, "开播后自动录制");
                    }
                    widgets::hint(ui, "只支持 B 站直播间。添加会请求一次公开直播间信息，用于显示主播与标题。");
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").outline().disabled(busy).clicked() {
                    cancel = true;
                }
                if ui
                    .button(if busy { "添加中…" } else { "确认添加" })
                    .icon(IconName::Plus)
                    .primary()
                    .disabled(busy || !can_add)
                    .clicked()
                {
                    add = true;
                }
            });
        });
    if cancel {
        app.live.add_open = false;
        app.live.add_pending_request = None;
        ui.close_dialog("room.add");
    }
    if add {
        app.add_live_room();
    }
    if ui.dialog_dismissed("room.add") {
        app.live.add_open = false;
        app.live.add_pending_request = None;
    }
}

/// Non-secret display label for one danmaku account option: label + UID.
fn danmaku_account_label(account: &Account) -> String {
    match account.uid {
        Some(uid) => format!("{} · UID {uid}", account.display_name()),
        None => account.display_name().to_string(),
    }
}

/// Describe the current global danmaku account selection (what a room
/// inherits). Returns the label and whether the selected account is unusable
/// or deleted. Only application account metadata is shown; never a cookie.
fn global_danmaku_account_display(settings: &Settings, accounts: &[Account]) -> (String, bool) {
    let selected = settings.recorder_danmaku_account_id.trim();
    if selected.is_empty() {
        return ("匿名".to_string(), false);
    }
    match accounts.iter().find(|account| account.id == selected) {
        Some(account)
            if bililiveloom_core::danmaku_capture_account_eligible(account) =>
        {
            (danmaku_account_label(account), false)
        }
        Some(account) => (format!("{}（当前不可用）", account.display_name()), true),
        None => ("已删除的账户（当前不可用）".to_string(), true),
    }
}

fn override_text(ui: &mut Ui<'_>, label: &str, value: &mut Option<String>, inherited: &str, placeholder: &str) {
    let mut enabled = value.is_some();
    ui.row().w_fill().items_center().children(|ui| {
        ui.text(label).text_sm().font_medium();
        ui.spacer();
        if ui.switch(&mut enabled, "覆盖").changed() {
            *value = enabled.then(|| inherited.to_string());
        }
    });
    if let Some(value) = value.as_mut() {
        ui.text_input(value).w_fill().placeholder(placeholder);
    } else {
        widgets::hint(ui, format!("继承：{}", if inherited.trim().is_empty() { "空" } else { inherited }));
    }
}

fn override_bool(ui: &mut Ui<'_>, label: &str, value: &mut Option<bool>, inherited: bool) {
    let mut enabled = value.is_some();
    ui.row().w_fill().items_center().children(|ui| {
        ui.text(label).text_sm().font_medium();
        ui.spacer();
        if ui.switch(&mut enabled, "覆盖").changed() {
            *value = enabled.then_some(inherited);
        }
    });
    if let Some(value) = value.as_mut() {
        ui.switch(value, "为此直播间启用");
    } else {
        widgets::hint(ui, format!("继承：{}", if inherited { "启用" } else { "关闭" }));
    }
}

fn override_u32(
    ui: &mut Ui<'_>,
    label: &str,
    value: &mut Option<u32>,
    inherited: u32,
    range: std::ops::RangeInclusive<u32>,
) {
    let mut enabled = value.is_some();
    ui.row().w_fill().items_center().children(|ui| {
        ui.text(label).text_sm().font_medium();
        ui.spacer();
        if ui.switch(&mut enabled, "覆盖").changed() {
            *value = enabled.then_some(inherited);
        }
    });
    if let Some(value) = value.as_mut() {
        ui.number_input(value, range).w_fill();
    } else {
        widgets::hint(ui, format!("继承：{inherited}"));
    }
}

fn override_u64(
    ui: &mut Ui<'_>,
    label: &str,
    value: &mut Option<u64>,
    inherited: u64,
    range: std::ops::RangeInclusive<u64>,
) {
    let mut enabled = value.is_some();
    ui.row().w_fill().items_center().children(|ui| {
        ui.text(label).text_sm().font_medium();
        ui.spacer();
        if ui.switch(&mut enabled, "覆盖").changed() {
            *value = enabled.then_some(inherited);
        }
    });
    if let Some(value) = value.as_mut() {
        ui.number_input(value, range).w_fill();
    } else {
        widgets::hint(ui, format!("继承：{inherited}"));
    }
}

fn override_select<T: Copy + PartialEq>(
    ui: &mut Ui<'_>,
    label: &str,
    value: &mut Option<T>,
    inherited: T,
    options: &[(T, &'static str)],
) {
    let mut enabled = value.is_some();
    ui.row().w_fill().items_center().children(|ui| {
        ui.text(label).text_sm().font_medium();
        ui.spacer();
        if ui.switch(&mut enabled, "覆盖").changed() {
            *value = enabled.then_some(inherited);
        }
    });
    if let Some(value) = value.as_mut() {
        ui.select(value, options).w_fill();
    } else {
        let inherited_label = options
            .iter()
            .find(|(candidate, _)| *candidate == inherited)
            .map(|(_, label)| *label)
            .unwrap_or("全局设置");
        widgets::hint(ui, format!("继承：{inherited_label}"));
    }
}
