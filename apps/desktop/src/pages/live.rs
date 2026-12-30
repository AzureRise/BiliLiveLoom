use crate::app::DesktopApp;
use crate::async_rt::{AsyncRuntime, Payload, ToastTone};
use crate::forms::{LiveForm, LiveTab, ToolsTab, UploadRecordingContext};
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use bililiveloom_core::recording::{
    history, AttemptState, DanmakuAccountSelection, EngineKind, LiveSession, MediaFile, MediaFileKind,
    MediaFileState, RecordingStore,
};
use chrono::{Datelike, Local, NaiveDate};
use cpui::{IconName, Style, Ui};
use bililiveloom_core::room_prefs::{RoomPrefs, RoomView};
use std::cell::RefCell;
use std::path::Path;

mod monitor;

enum LiveAct {
    None,
    RefreshAll,
    SetAutoRecord(u32, bool),
    StartRoom(u32),
    StopRoom(u32),
    CutRoom(u32),
    RefreshRoom(u32),
    AddToMonitor(u32),
    RemoveRoom(u32),
    OpenSession(String),
    OpenPath(String),
    OpenRecoverySource(String),
    RecoverMedia(String),
    RecycleSource(String, String),
    CreateFrom { video: String, subtitle: Option<String> },
    ToolFrom(ToolsTab, String),
    BatchUploadFiles(Vec<String>),
    BatchWorkbenchFiles(Vec<String>),
    Relocate(String),
    UploadFrom {
        files: Vec<String>,
        context: UploadRecordingContext,
    },
    SwitchTab(LiveTab),
    ConfigRoom(u32),
    BatchAutoRecord(Vec<u32>, bool),
    BatchStart(Vec<u32>),
    BatchStop(Vec<u32>),
    BatchConfig(Vec<u32>, bililiveloom_core::recording::RoomOverrides),
}

/// Actions chosen from a room's "更多" menu. Presentation-level actions
/// (pin, order, group) stay in the desktop prefs; the rest map to `LiveAct`.
enum RoomMenuAction {
    Cut,
    Config,
    AddToMonitor,
    SetAutoRecord(bool),
    Refresh,
    History,
    Remove,
    Pin(bool),
    Move(isize),
    SetGroup(Option<String>),
}

thread_local! {
    /// Cached room organisation preferences keyed by data directory.
    static ROOM_PREFS: RefCell<Option<(String, RoomPrefs)>> = const { RefCell::new(None) };
}

fn load_room_prefs(data_dir: &str) -> RoomPrefs {
    ROOM_PREFS.with(|cell| {
        let mut cell = cell.borrow_mut();
        if let Some((cached_dir, prefs)) = cell.as_ref()
            && cached_dir == data_dir
        {
            return prefs.clone();
        }
        let prefs = if data_dir.is_empty() {
            RoomPrefs::default()
        } else {
            RoomPrefs::load(Path::new(data_dir))
        };
        *cell = Some((data_dir.to_string(), prefs.clone()));
        prefs
    })
}

fn store_room_prefs(data_dir: &str, prefs: &RoomPrefs) -> Result<(), String> {
    if !data_dir.is_empty() {
        prefs.save(Path::new(data_dir))?;
    }
    ROOM_PREFS.with(|cell| *cell.borrow_mut() = Some((data_dir.to_string(), prefs.clone())));
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingSwitchChange {
    Start,
    Stop,
}

/// Direction of the card's recording switch. ON starts a manual recording;
/// OFF stops the current one. This is independent of the persisted
/// auto-record switch.
fn recording_switch_change(on: bool) -> RecordingSwitchChange {
    if on {
        RecordingSwitchChange::Start
    } else {
        RecordingSwitchChange::Stop
    }
}

/// Whether the card renders its recording switch as ON.
fn recording_switch_on(room: &RecorderRoom) -> bool {
    room.is_recording
}

/// Whether the card renders the "自动录制" badge. Stopping the recording
/// switch never clears the persisted auto-record switch, so the badge stays.
fn auto_record_badge(room: &RecorderRoom) -> bool {
    room.auto_record
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    if app.sheet_room_open {
        app.sheet_room_open = false;
        ui.open_dialog("room.config");
    }
    let recorder = app.snapshot.recorder.clone();
    let infos = app.snapshot.room_cache.clone();
    let recording_store = app.snapshot.recording.clone();
    let mut act = LiveAct::None;
    let mut open_monitor = false;

    pages::page_scroll(ui, |ui| {
        let on_rooms = app.live.tab == LiveTab::Rooms;
        pages::page_header(ui, "直播录制", app.page.subtitle(), |ui| {
            if on_rooms && ui.button("监控室").icon(IconName::Monitor).outline().clicked() {
                open_monitor = true;
            }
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
            LiveTab::History => history_tab(ui, &recording_store, &mut app.live, &app.async_rt, &mut act),
            LiveTab::Attempts => attempts_tab(ui, app),
        }
    });

    apply_live_action(app, ui, act);
    if open_monitor {
        ui.open_dialog(monitor::DIALOG);
    }
    monitor::show(app, ui, &recorder.rooms, &infos);
    room_config_sheet(app, ui);
    room_batch_sheet(app, ui);
    room_add_sheet(app, ui);
}

fn apply_live_action(app: &mut DesktopApp, ui: &mut Ui<'_>, act: LiveAct) {
    match act {
        LiveAct::None => {}
        LiveAct::RefreshAll => app.refresh_live(),
        LiveAct::SetAutoRecord(room_id, auto_record) => {
            let key = format!("live.room.auto.{room_id}");
            let done = if auto_record {
                "已开启自动录制：开播时会自动开始录制"
            } else {
                "已关闭自动录制：仍会检查开播，可手动开始录制"
            };
            app.async_rt.spawn(app.backend.clone(), key, false, Some(done), move |b| {
                b.set_room_auto_record(room_id, auto_record).map(|_| Payload::None)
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
        LiveAct::AddToMonitor(room_id) => monitor::add_room(app, ui, room_id),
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
        LiveAct::RecycleSource(id, path) => app.confirm_recovery_trash = Some((id, path)),
        LiveAct::RecoverMedia(id) => {
            app.async_rt.spawn(
                app.backend.clone(),
                format!("live.recover.{id}"),
                false,
                Some("已恢复录制分段，源 FLV 已保留"),
                move |b| b.recover_split_media(&id).map(|_| Payload::None),
            );
        }
        LiveAct::OpenRecoverySource(id) => {
            app.async_rt.spawn(
                app.backend.clone(),
                format!("live.recover.source.{id}"),
                false,
                None,
                move |b| {
                    let source = b.split_media_recovery_source(&id)?;
                    bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&source))?;
                    Ok(Payload::None)
                },
            );
        }
        LiveAct::BatchUploadFiles(files) => app.use_files_in_upload(files, None),
        LiveAct::BatchWorkbenchFiles(files) => {
            if let Some(first) = files.first() {
                let subtitle = find_subtitle_for(first);
                app.use_in_create(first, subtitle.as_deref());
                app.create.batch_sources = files;
            }
        }
        LiveAct::Relocate(id) => {
            app.live.relocate_history_id = Some(id);
            ui.show_file_dialog("live.relocate_video", cpui::FileDialog::open_file()
                .title("重新定位录像").filter("视频", bililiveloom_core::media::VIDEO_EXTENSIONS));
        }
        LiveAct::CreateFrom { video, subtitle } => app.use_in_create(&video, subtitle.as_deref()),
        LiveAct::ToolFrom(tab, input) => app.use_in_tools(tab, &input),
        LiveAct::UploadFrom { files, context } => {
            app.use_recording_in_upload(files, context);
        }
        LiveAct::SwitchTab(tab) => {
            app.live.tab = tab;
            if tab == LiveTab::History {
                app.live.history_date = None;
            }
        }
        LiveAct::ConfigRoom(room_id) => {
            app.live.room_overrides = app.backend.room_overrides(room_id).unwrap_or_default();
            app.live.room_config_error = if app.backend.room_overrides(room_id).is_some() {
                None
            } else {
                Some("房间池中还没有该直播间的配置记录，请先刷新直播间。".into())
            };
            app.live.room_config_id = Some(room_id);
            app.sheet_room_open = true;
        }
        LiveAct::BatchAutoRecord(ids, auto_record) => {
            app.async_rt.spawn(
                app.backend.clone(),
                "live.rooms.batch.auto",
                false,
                Some(if auto_record {
                    "已为所选直播间开启自动录制"
                } else {
                    "已为所选直播间关闭自动录制"
                }),
                move |b| b.set_rooms_auto_record(&ids, auto_record).map(|_| Payload::None),
            );
        }
        LiveAct::BatchStart(ids) => {
            app.async_rt.spawn(
                app.backend.clone(),
                "live.rooms.batch.start",
                false,
                Some("已请求开始录制所选直播间"),
                move |b| {
                    let mut errors = Vec::new();
                    for id in ids {
                        if let Err(err) = b.start_room_recording(id) {
                            errors.push(format!("{id}：{err}"));
                        }
                    }
                    if errors.is_empty() {
                        Ok(Payload::None)
                    } else {
                        Err(errors.join("；"))
                    }
                },
            );
        }
        LiveAct::BatchStop(ids) => {
            app.async_rt.spawn(
                app.backend.clone(),
                "live.rooms.batch.stop",
                false,
                Some("已停止所选直播间的录制"),
                move |b| {
                    let mut errors = Vec::new();
                    for id in ids {
                        if let Err(err) = b.stop_room_recording(id) {
                            errors.push(format!("{id}：{err}"));
                        }
                    }
                    if errors.is_empty() {
                        Ok(Payload::None)
                    } else {
                        Err(errors.join("；"))
                    }
                },
            );
        }
        LiveAct::BatchConfig(ids, patch) => {
            app.async_rt.spawn(
                app.backend.clone(),
                "live.rooms.batch.config",
                false,
                Some("已把所选字段应用到所选直播间"),
                move |b| b.merge_rooms_overrides(&ids, &patch).map(|_| Payload::None),
            );
        }
    }
}

pub(super) fn room_info(infos: &[(u32, LiveRoomInfo)], room_id: u32) -> Option<&LiveRoomInfo> {
    infos.iter().find(|(id, _)| *id == room_id).map(|(_, info)| info)
}

pub(super) fn room_is_live(room: &RecorderRoom, info: Option<&LiveRoomInfo>) -> bool {
    room.is_streaming || info.is_some_and(|info| info.live_status == 1)
}

pub(super) fn recording_started_at(
    store: &RecordingStore,
    session: &LiveSession,
) -> Option<chrono::DateTime<chrono::Utc>> {
    if session.state.is_terminal() {
        return None;
    }
    store.attempts.iter()
        .filter(|attempt| attempt.session_id == session.id && attempt.state == AttemptState::Running)
        .filter_map(|attempt| attempt.started_at)
        .max()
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

/// One-line retry summary for a room card: failure kind, consecutive failure
/// count and when the next automatic attempt is due.
pub(super) fn retry_summary_line(
    retry: &bililiveloom_core::models::RecorderRoomRetry,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let kind = bililiveloom_core::recording::FailureKind::from_code(&retry.failure_kind)
        .unwrap_or(bililiveloom_core::recording::FailureKind::Unknown);
    let next = match retry.next_retry_at {
        Some(at) if at > now => {
            format!("下次重试 {}", at.with_timezone(&chrono::Local).format("%H:%M:%S"))
        }
        Some(_) => "即将重试".to_string(),
        None => "重试中".to_string(),
    };
    format!("{} · 已连续失败 {} 次 · {}", kind.label(), retry.attempts, next)
}

/// The per-room "更多" menu, shared by the card wall and the list view.
fn room_more_menu(
    ui: &mut Ui<'_>,
    room: &RecorderRoom,
    can_cut: bool,
    pinned: bool,
    groups: &[String],
    group: Option<&str>,
) -> Option<RoomMenuAction> {
    let more = ui
        .button("更多")
        .icon(IconName::More)
        .ghost()
        .small()
        .icon_only()
        .tooltip("更多房间操作")
        .response();
    ui.dropdown_menu(&more).children(|ui| {
        if can_cut
            && ui
                .menu_item("手动切割分段")
                .description("在下一个可切分位置开始新分段")
                .clicked()
        {
            return Some(RoomMenuAction::Cut);
        }
        if ui
            .menu_item("房间录制配置")
            .description("逐字段继承全局设置，可按房间覆盖")
            .clicked()
        {
            return Some(RoomMenuAction::Config);
        }
        if ui
            .menu_item("加入监控室")
            .description("使用 FLV 预览")
            .clicked()
        {
            return Some(RoomMenuAction::AddToMonitor);
        }
        ui.menu_separator();
        if room.auto_record {
            if ui
                .menu_item("关闭自动录制")
                .description("不自动录制；不会停止正在进行的录制，仍监控开播状态，可手动开始")
                .clicked()
            {
                return Some(RoomMenuAction::SetAutoRecord(false));
            }
        } else if ui
            .menu_item("开启自动录制")
            .description("开播自动录制；会清除本场跳过并在下一次检查后恢复自动录制")
            .clicked()
        {
            return Some(RoomMenuAction::SetAutoRecord(true));
        }
        if ui.menu_item("刷新直播间状态").clicked() {
            return Some(RoomMenuAction::Refresh);
        }
        if ui.menu_item("查看录制历史").clicked() {
            return Some(RoomMenuAction::History);
        }
        ui.menu_separator();
        if ui
            .menu_item(if pinned { "取消置顶" } else { "置顶" })
            .description("置顶的直播间排在列表最前面")
            .clicked()
        {
            return Some(RoomMenuAction::Pin(!pinned));
        }
        if ui.menu_item("上移").clicked() {
            return Some(RoomMenuAction::Move(-1));
        }
        if ui.menu_item("下移").clicked() {
            return Some(RoomMenuAction::Move(1));
        }
        if group.is_some() && ui.menu_item("移出分组").clicked() {
            return Some(RoomMenuAction::SetGroup(None));
        }
        for name in groups {
            if group == Some(name.as_str()) {
                continue;
            }
            if ui.menu_item(format!("移入分组：{name}")).clicked() {
                return Some(RoomMenuAction::SetGroup(Some(name.clone())));
            }
        }
        ui.menu_separator();
        if ui.menu_item("从录制池移除").danger().clicked() {
            return Some(RoomMenuAction::Remove);
        }
        None
    })
    .flatten()
}

fn apply_room_menu_action(room_id: u32, action: RoomMenuAction, act: &mut LiveAct) {
    match action {
        RoomMenuAction::Cut => *act = LiveAct::CutRoom(room_id),
        RoomMenuAction::Config => *act = LiveAct::ConfigRoom(room_id),
        RoomMenuAction::AddToMonitor => *act = LiveAct::AddToMonitor(room_id),
        RoomMenuAction::SetAutoRecord(value) => *act = LiveAct::SetAutoRecord(room_id, value),
        RoomMenuAction::Refresh => *act = LiveAct::RefreshRoom(room_id),
        RoomMenuAction::History => *act = LiveAct::SwitchTab(LiveTab::History),
        RoomMenuAction::Remove => *act = LiveAct::RemoveRoom(room_id),
        RoomMenuAction::Pin(_) | RoomMenuAction::Move(_) | RoomMenuAction::SetGroup(_) => {}
    }
}

/// Compact list view of the rooms page: one row per room with the same
/// status badges, recording switch and "更多" menu as the card wall.
fn room_list_rows(
    ui: &mut Ui<'_>,
    app: &mut DesktopApp,
    rooms: &[RecorderRoom],
    infos: &[(u32, LiveRoomInfo)],
    store: &RecordingStore,
    prefs: &RoomPrefs,
    act: &mut LiveAct,
) -> Option<(u32, RoomMenuAction)> {
    let t = ui.theme();
    let mut menu_action = None;
    widgets::card(ui, |ui| {
        ui.column().w_fill().gap(8).children(|ui| {
            for room in rooms {
                let id = room.room_id;
                let info = room_info(infos, id);
                let live_now = room_is_live(room, info);
                let name = if !room.name.trim().is_empty() {
                    room.name.clone()
                } else if let Some(info) = info.filter(|info| !info.uname.trim().is_empty()) {
                    info.uname.clone()
                } else {
                    room.display_name()
                };
                let title = info
                    .map(|info| info.title.clone())
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| room.title.clone());
                let latest_session = history::latest_session_for_room(store, id);
                let summary = if room.is_recording {
                    let started = latest_session.and_then(|session| recording_started_at(store, session));
                    match started {
                        Some(started) => format!(
                            "当前录制 · {}",
                            human_duration((chrono::Utc::now() - started).num_seconds().max(0) as f64)
                        ),
                        None => "录制中".into(),
                    }
                } else {
                    latest_session
                        .map(|session| format!("上次录制：{}", widgets::ago(session.updated_at)))
                        .unwrap_or_else(|| "上次录制：暂无".into())
                };
                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    if app.live.batch_mode {
                        let mut selected = app.live.batch_selection.contains(&id);
                        if ui.checkbox(&mut selected, "选择").changed() {
                            if selected {
                                app.live.batch_selection.insert(id);
                            } else {
                                app.live.batch_selection.remove(&id);
                            }
                        }
                    }
                    if room.is_recording {
                        widgets::badge(ui, "录制中", widgets::Tone::Live);
                    } else if live_now {
                        widgets::badge(ui, "直播中", widgets::Tone::Accent);
                    } else {
                        widgets::badge(ui, "未开播", widgets::Tone::Neutral);
                    }
                    if auto_record_badge(room) {
                        widgets::badge(ui, "自动录制", widgets::Tone::Success);
                    }
                    if prefs.is_pinned(id) {
                        widgets::badge(ui, "置顶", widgets::Tone::Neutral);
                    }
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text(&name).font_medium().truncate();
                            widgets::hint(ui, format!("#{id}"));
                            if let Some(group) = prefs.group_of(id) {
                                widgets::badge(ui, group, widgets::Tone::Accent);
                            }
                        });
                        if !title.trim().is_empty() {
                            ui.text(title).text_sm().muted().truncate();
                        }
                        let mut line = summary.clone();
                        if let Some(retry) = &room.retry
                            && !room.is_recording
                        {
                            line.push_str(" · ");
                            line.push_str(&retry_summary_line(retry, chrono::Utc::now()));
                        }
                        widgets::hint(ui, line);
                    });
                    let can_cut = room.is_recording && app.backend.can_cut_recording(id);
                    let mut recording = recording_switch_on(room);
                    if ui
                        .switch(&mut recording, "录制")
                        .aria_label(format!("录制开关：直播间 {id}"))
                        .changed()
                    {
                        match recording_switch_change(recording) {
                            RecordingSwitchChange::Start => *act = LiveAct::StartRoom(id),
                            RecordingSwitchChange::Stop => *act = LiveAct::StopRoom(id),
                        }
                    }
                    if let Some(chosen) = room_more_menu(
                        ui,
                        room,
                        can_cut,
                        prefs.is_pinned(id),
                        &prefs.groups,
                        prefs.group_of(id),
                    ) {
                        menu_action = Some((id, chosen));
                    }
                });
                ui.container(Style::row().w_fill().h(1.0).bg(t.border)).children(|_| {});
            }
        });
    });
    menu_action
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
    let data_dir = app.snapshot.data_dir.clone();
    let mut prefs = load_room_prefs(&data_dir);
    let mut prefs_dirty = false;
    // Filter bar: room/account search, recording state, live state, view mode,
    // batch mode and quick actions.
    widgets::card(ui, |ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text_input(&mut app.live.search).placeholder("输入房间号 / 主播").w(170);
            ui.select(
                &mut app.live.record_filter,
                &[(0usize, "录制状态"), (1, "录制中"), (2, "未录制")],
            ).w(120);
            ui.select(
                &mut app.live.live_filter,
                &[(0usize, "直播状态"), (1, "直播中"), (2, "未开播")],
            ).w(120);
            ui.spacer();
            let list_view = prefs.view == RoomView::List;
            if ui.button(if list_view { "卡片视图" } else { "列表视图" }).outline().small().clicked() {
                prefs.set_view(if list_view { RoomView::Cards } else { RoomView::List });
                prefs_dirty = true;
            }
            if ui.button(if app.live.batch_mode { "退出批量" } else { "批量操作" }).outline().small().clicked() {
                app.live.batch_mode = !app.live.batch_mode;
                if !app.live.batch_mode {
                    app.live.batch_selection.clear();
                }
            }
            if ui.button("直播记录").icon(IconName::History).ghost().small().clicked() {
                *act = LiveAct::SwitchTab(LiveTab::History);
            }
            if ui.button("录制尝试").icon(IconName::Play).ghost().small().clicked() {
                *act = LiveAct::SwitchTab(LiveTab::Attempts);
            }
            let refresh_busy = app.async_rt.is_pending("live.sync");
            if ui.button(if refresh_busy { "刷新中…" } else { "刷新" }).icon(IconName::Refresh).outline().small().disabled(refresh_busy || !recorder.running).clicked() {
                *act = LiveAct::RefreshAll;
            }
        });
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let mut key = match app.live.room_group_filter.as_deref() {
                None => "__all".to_string(),
                Some("") => "__none".to_string(),
                Some(group) => format!("g:{group}"),
            };
            let mut options: Vec<(String, String)> = vec![
                ("__all".into(), "全部分组".into()),
                ("__none".into(), "未分组".into()),
            ];
            for group in &prefs.groups {
                options.push((format!("g:{group}"), group.clone()));
            }
            if ui.select(&mut key, &options).w(150).small().changed() {
                app.live.room_group_filter = match key.as_str() {
                    "__all" => None,
                    "__none" => Some(String::new()),
                    other => Some(other.strip_prefix("g:").unwrap_or_default().to_string()),
                };
            }
            if let Some(group) = app.live.room_group_filter.clone().filter(|group| !group.is_empty())
                && ui.button(format!("删除分组「{group}」")).ghost().small().clicked()
            {
                if prefs.remove_group(&group) {
                    prefs_dirty = true;
                }
                app.live.room_group_filter = None;
            }
            ui.spacer();
            if ui.button("新建分组").ghost().small().clicked() {
                app.live.new_group_open = !app.live.new_group_open;
            }
            if app.live.new_group_open {
                ui.text_input(&mut app.live.new_group_name).w(150).placeholder("新分组名称");
                if ui.button("添加").outline().small().disabled(app.live.new_group_name.trim().is_empty()).clicked() {
                    let name = app.live.new_group_name.trim().to_string();
                    if prefs.add_group(&name) {
                        prefs_dirty = true;
                        app.live.new_group_name.clear();
                        app.live.new_group_open = false;
                    } else {
                        app.async_rt.toast("无法添加分组", "分组名称为空、重复或超过 24 个字符。", ToastTone::Warning);
                    }
                }
            }
        });
    });

    let pool_ids: Vec<u32> = recorder.rooms.iter().map(|room| room.room_id).collect();
    app.live.batch_selection.retain(|id| pool_ids.contains(id));

    let query = app.live.search.trim().to_lowercase();
    let record_filter = app.live.record_filter;
    let live_filter = app.live.live_filter;
    let group_filter = app.live.room_group_filter.clone();
    let mut rooms = recorder.rooms.clone();
    rooms.retain(|room| {
        let info = room_info(infos, room.room_id);
        let live_now = room_is_live(room, info);
        let name = if !room.name.trim().is_empty() {
            room.name.clone()
        } else if let Some(i) = info {
            i.uname.clone()
        } else {
            room.display_name()
        };
        let matches_query = match query.strip_prefix('#').and_then(|id| id.parse::<u32>().ok()) {
            Some(id) => room.room_id == id,
            None => query.is_empty() || room.room_id.to_string().contains(&query)
                || name.to_lowercase().contains(&query),
        };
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
    rooms.retain(|room| match group_filter.as_deref() {
        None => true,
        Some("") => prefs.group_of(room.room_id).is_none(),
        Some(group) => prefs.group_of(room.room_id) == Some(group),
    });
    // Stable order derived from saved preferences (pinned, manual rank, id):
    // live/recording state changes never reorder an open "更多" menu.
    prefs.sort_rooms(&mut rooms);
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

    let mut prefs_menu: Option<(u32, RoomMenuAction)> = None;
    if app.live.batch_mode && !rooms.is_empty() {
        let selected_count = app.live.batch_selection.len();
        let visible_ids: Vec<u32> = rooms.iter().map(|room| room.room_id).collect();
        let mut batch_action: Option<LiveAct> = None;
        widgets::card(ui, |ui| {
            ui.column().w_fill().gap(6).children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    widgets::badge(
                        ui,
                        format!("已选 {selected_count} / {} 个直播间", pool_ids.len()),
                        widgets::Tone::Accent,
                    );
                    if ui.button("全选当前列表").outline().small().disabled(visible_ids.is_empty()).clicked() {
                        for id in &visible_ids {
                            app.live.batch_selection.insert(*id);
                        }
                    }
                    if ui.button("清空选择").outline().small().disabled(selected_count == 0).clicked() {
                        app.live.batch_selection.clear();
                    }
                    ui.spacer();
                    let ids: Vec<u32> = app.live.batch_selection.iter().copied().collect();
                    let none = ids.is_empty();
                    if ui.button("开启自动录制").outline().small().disabled(none).clicked() {
                        batch_action = Some(LiveAct::BatchAutoRecord(ids.clone(), true));
                    }
                    if ui.button("关闭自动录制").outline().small().disabled(none).clicked() {
                        batch_action = Some(LiveAct::BatchAutoRecord(ids.clone(), false));
                    }
                    if ui.button("开始录制").outline().small().disabled(none).clicked() {
                        batch_action = Some(LiveAct::BatchStart(ids.clone()));
                    }
                    if ui.button("停止录制").outline().small().disabled(none).clicked() {
                        batch_action = Some(LiveAct::BatchStop(ids.clone()));
                    }
                    if ui.button("批量配置…").outline().small().disabled(none).clicked() {
                        app.live.batch_config_open = true;
                    }
                });
                widgets::hint(ui, "批量配置只写入开启“覆盖”的字段，其余字段保留各房间原有设置。");
            });
        });
        if let Some(action) = batch_action {
            app.live.batch_selection.clear();
            *act = action;
        }
    }

    if rooms.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::Video,
                if recorder.rooms.is_empty() { "还没有订阅直播间" } else { "没有符合条件的直播间" },
                "在上方输入 B 站直播间号添加，或调整筛选条件。开启“自动录制”的直播间会在开播时自动开始录制；关闭后仍会检查开播状态，可在房间卡片上手动开始录制。",
                None,
            );
        });
    } else if prefs.view == RoomView::List {
        prefs_menu = room_list_rows(ui, app, &rooms, infos, store, &prefs, act);
    } else {
    ui.grid(210.0).w_fill().gap(12).children(|ui| {
        for room in &rooms {
            let info = room_info(infos, room.room_id);
            let live_now = room_is_live(room, info);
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
            let latest_session = history::latest_session_for_room(store, room.room_id);
            let recording_started = if room.is_recording {
                latest_session.and_then(|session| recording_started_at(store, session))
            } else {
                None
            };
            let recording_summary = if let Some(started) = recording_started {
                let elapsed = (chrono::Utc::now() - started).num_seconds().max(0);
                format!("当前录制 · {}", human_duration(elapsed as f64))
            } else if room.is_recording {
                "录制中".into()
            } else {
                latest_session
                    .map(|session| format!("上次录制：{}", widgets::ago(session.updated_at)))
                    .unwrap_or_else(|| "上次录制：暂无".into())
            };
            let danmaku_status = danmaku_by_room
                .iter()
                .find(|(id, ..)| *id == room.room_id)
                .map(|(_, state, auth, label, reason)| {
                    (*state, *auth, label.clone(), reason.clone())
                });
            let cover_url = info
                .map(|i| i.cover.clone())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| room.cover.clone());
            app.ensure_room_cover(room.room_id, &cover_url);
            // Sticky: keep the last successfully loaded bitmap even when the
            // snapshot cover URL is temporarily empty or changed to a URL that
            // has not loaded yet.
            let cover_bitmap = app.live.cover_bitmap(room.room_id).cloned();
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
                    Style::stack()
                        .w_fill()
                        .h(96.0)
                        .bg(cover_bg)
                        .rounded(t.radius)
                        .overflow_hidden(),
                )
                .children(|ui| {
                    if let Some(bitmap) = &cover_bitmap {
                        ui.image(bitmap)
                            .size(cpui::Sizing::FILL, 96.0)
                            .alt(format!("{name} 的直播间封面"));
                    } else {
                        // Loading, failed, or no cover URL: a flat placeholder
                        // tinted by the room's current state.
                        ui.container(Style::row().w_fill().h(96.0).bg(cover_bg))
                            .children(|_| {});
                    }
                    // Scrim keeps badges and the title readable over any image.
                    ui.container(Style::default().absolute().inset(0.0).bg(theme::cover_scrim(&t)))
                        .children(|_| {});
                    ui.container(
                        Style::column().absolute().inset(0.0).p(8).gap(4),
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
                            if auto_record_badge(room) {
                                widgets::badge(ui, "自动录制", widgets::Tone::Success);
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
                                            format!("直播录制账户「{label}」"),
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
                                .font_semibold()
                                .text_color(theme::cover_foreground())
                                .w_fill()
                                .truncate();
                        });
                    });
                });
                if app.live.batch_mode {
                    let mut selected = app.live.batch_selection.contains(&room.room_id);
                    if ui.checkbox(&mut selected, "选择").changed() {
                        if selected {
                            app.live.batch_selection.insert(room.room_id);
                        } else {
                            app.live.batch_selection.remove(&room.room_id);
                        }
                    }
                }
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
                widgets::hint(ui, recording_summary);
                if !room.is_recording {
                    if let Some(retry) = &room.retry {
                        widgets::hint(ui, retry_summary_line(retry, chrono::Utc::now()));
                    }
                }
                if let Some(capture) = latest_session.filter(|s| !s.state.is_terminal())
                    .and_then(|s| s.danmaku_session.as_ref())
                    .and_then(|id| store.danmaku_sessions.iter().find(|d| &d.id == id))
                {
                    let stats = &capture.stats;
                    let last = stats.last_received_unix_ms
                        .and_then(chrono::DateTime::from_timestamp_millis)
                        .map(|t| format!(" · 最近 {}", t.with_timezone(&chrono::Local).format("%H:%M:%S")))
                        .unwrap_or_default();
                    widgets::hint(ui, format!("弹幕事件 {}{last}", stats.events_received));
                }
                ui.row().w_fill().gap(7).items_center().children(|ui| {
                    ui.avatar(&name).size(24.0).bg(theme::accent_soft(&t)).text_color(t.accent);
                    ui.column().w_fill().gap(3).children(|ui| {
                        ui.text(format!("{name} · {}", room.room_id)).text_sm().font_medium().truncate();
                        ui.row().w_fill().gap(4).items_center().children(|ui| {
                            widgets::badge(ui, "Bilibili", widgets::Tone::Neutral);
                            if !area.is_empty() {
                                widgets::badge(ui, area, widgets::Tone::Neutral);
                            }
                            if let Some(group) = prefs.group_of(room.room_id) {
                                widgets::badge(ui, group, widgets::Tone::Accent);
                            }
                            if prefs.is_pinned(room.room_id) {
                                widgets::badge(ui, "置顶", widgets::Tone::Neutral);
                            }
                        });
                    });
                });
                ui.container(Style::row().w_fill().h(1.0).bg(t.border)).children(|_| {});
                ui.row().w_fill().gap(4).items_center().children(|ui| {
                    ui.spacer();
                    // The card control is the recording switch: ON starts a
                    // manual recording, OFF stops the current one. It never
                    // changes the persisted auto-record switch; stopping while
                    // auto-record is on skips only the current live.
                    let mut recording = recording_switch_on(room);
                    if ui
                        .switch(&mut recording, "录制")
                        .aria_label(format!("录制开关：直播间 {}", room.room_id))
                        .changed()
                    {
                        match recording_switch_change(recording) {
                            RecordingSwitchChange::Start => {
                                *act = LiveAct::StartRoom(room.room_id);
                            }
                            RecordingSwitchChange::Stop => {
                                *act = LiveAct::StopRoom(room.room_id);
                            }
                        }
                    }
            // FFmpeg, mesio and the embedded engine all use the per-room managed
                    // supervisor, so inherited room configuration applies.
                    let can_cut = room.is_recording && app.backend.can_cut_recording(room.room_id);
                    if let Some(chosen) = room_more_menu(
                        ui,
                        room,
                        can_cut,
                        prefs.is_pinned(room.room_id),
                        &prefs.groups,
                        prefs.group_of(room.room_id),
                    ) {
                        prefs_menu = Some((room.room_id, chosen));
                    }
                });
            });
        }
    });
    }
    if let Some((room_id, action)) = prefs_menu {
        let changed = match action {
            RoomMenuAction::Pin(value) => prefs.set_pinned(room_id, value),
            RoomMenuAction::Move(offset) => {
                let mut ordered = recorder.rooms.clone();
                prefs.sort_rooms(&mut ordered);
                let ordered: Vec<u32> = ordered.into_iter().map(|room| room.room_id).collect();
                prefs.move_room(room_id, offset, &ordered)
            }
            RoomMenuAction::SetGroup(group) => prefs.set_group(room_id, group.as_deref()),
            other => {
                apply_room_menu_action(room_id, other, act);
                false
            }
        };
        if changed {
            prefs_dirty = true;
        }
    }
    if prefs_dirty {
        if let Err(err) = store_room_prefs(&data_dir, &prefs) {
            app.async_rt.toast("保存直播间视图设置失败", err, ToastTone::Danger);
        }
    }
}

pub(super) fn completed_video_date(file: &MediaFile) -> Option<NaiveDate> {
    if file.kind != MediaFileKind::Video
        || file.state != MediaFileState::Closed
        || file.size_bytes == 0
    {
        return None;
    }
    file.closed_at.map(|time| time.with_timezone(&Local).date_naive())
}

fn history_tab(
    ui: &mut Ui<'_>,
    store: &RecordingStore,
    live: &mut LiveForm,
    runtime: &AsyncRuntime,
    act: &mut LiveAct,
) {
    let selected_paths: Vec<_> = store.media_files.iter().filter(|file| {
        live.history_selected.contains(&file.id) && file.kind == MediaFileKind::Video
            && file.state == MediaFileState::Closed && is_non_empty_file(&file.path)
    }).map(|file| file.path.clone()).collect();
    widgets::card(ui, |ui| {
        ui.flow().gap(8).items_center().children(|ui| {
            let count = selected_paths.len();
            if ui.button(format!("所选送去投稿 ({count})")).outline().small().disabled(count == 0).clicked() {
                *act = LiveAct::BatchUploadFiles(selected_paths.clone());
            }
            if ui.button(format!("所选送去工作台 ({count})")).outline().small().disabled(count == 0).clicked() {
                *act = LiveAct::BatchWorkbenchFiles(selected_paths.clone());
            }
            if ui.button("清空选择").ghost().small().disabled(live.history_selected.is_empty()).clicked() {
                live.history_selected.clear();
            }
        });
    });
    widgets::card(ui, |ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let mut date = live.history_date.and_then(|date| {
                cpui::Date::new(date.year(), date.month() as u8, date.day() as u8)
            });
            ui.text("视频关闭日期").text_sm().muted();
            ui.date_picker(&mut date).placeholder("全部日期").w(150);
            live.history_date = date.and_then(|date| {
                NaiveDate::from_ymd_opt(date.year(), date.month().into(), date.day().into())
            });
            if live.history_date.is_some() && ui.button("清除日期").ghost().small().clicked() {
                live.history_date = None;
            }
        });
    });

    let date = live.history_date;
    let mut sessions = history::history_sessions(store);
    if let Some(date) = date {
        let matching_ids: std::collections::HashSet<_> = store.media_files.iter()
            .filter(|file| completed_video_date(file) == Some(date))
            .map(|file| file.session_id.as_str())
            .collect();
        sessions.retain(|session| matching_ids.contains(session.id.as_str()));
    }
    let selected = sessions.iter().copied()
        .find(|session| Some(&session.id) == live.selected_session.as_ref())
        .or_else(|| sessions.first().copied());
    live.selected_session = selected.map(|session| session.id.clone());

    if sessions.is_empty() {
        if date.is_some() {
            widgets::inset(ui, |ui| widgets::hint(ui, "所选日期没有已关闭的视频记录。"));
            return;
        }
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
            for session in sessions.iter().take(if date.is_some() { sessions.len() } else { 80 }) {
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
                    ui.text(format!("全场 {} 个文件 · {} · {}", totals.videos, human_size(totals.bytes), widgets::ago(session.updated_at))).text_sm().muted();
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
            let mut videos = history::session_video_media(store, session);
            if let Some(date) = date {
                videos.retain(|file| completed_video_date(file) == Some(date));
            }
            let eligible: Vec<_> = videos.iter().copied().filter(|file| {
                file.state == MediaFileState::Closed
                    && bililiveloom_core::media::VIDEO_EXTENSIONS.contains(&extension_lower(&file.path).as_str())
                    && is_non_empty_file(&file.path)
            }).collect();
            widgets::card(ui, |ui| {
                ui.row().w_fill().items_start().gap(10).children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.heading(if session.title.trim().is_empty() { "（无标题直播）" } else { session.title.as_str() });
                        ui.text(format!("{} · 直播间 {}", session.room_name, session.room_id)).text_sm().muted();
                    });
                    widgets::badge(ui, history::session_state_label(session.state), session_state_tone(session.state));
                });
                if date.is_some() {
                    let bytes = videos.iter().fold(0u64, |bytes, file| bytes.saturating_add(file.size_bytes));
                    ui.text(format!("所选日期 · {} 个文件 · {}", videos.len(), human_size(bytes))).text_sm().muted();
                } else {
                    ui.row().w_fill().gap(20).children(|ui| {
                        widgets::stat_cell(ui, "文件", totals.videos, "", None);
                        widgets::stat_divider(ui);
                        widgets::stat_cell(ui, "体积", human_size(totals.bytes), "", None);
                        widgets::stat_divider(ui);
                        widgets::stat_cell(ui, "媒体时长", human_duration(totals.duration_seconds), "", None);
                        widgets::stat_divider(ui);
                        widgets::stat_cell(ui, "开始", widgets::short_time(session.started_at), "", None);
                    });
                }
                if attempts > 1 {
                    widgets::hint(ui, format!("这个场次包含 {attempts} 次录制尝试，下面按时间列出所有尝试产生的视频文件。"));
                }
                let upload_scope = if date.is_some() { "所选日期" } else { "本场" };
                if ui.button(format!("{upload_scope}可用视频送去投稿（{}）", eligible.len()))
                    .icon(IconName::Upload)
                    .outline()
                    .disabled(eligible.is_empty())
                    .clicked()
                {
                    *act = upload_from_recording(store, session, eligible.iter().copied());
                }
            });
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
                            if eligible.iter().any(|eligible| eligible.id == file.id) {
                                let mut marked = live.history_selected.contains(&file.id);
                                if ui.checkbox(&mut marked, "选择").changed() {
                                    if marked { live.history_selected.insert(file.id.clone()); }
                                    else { live.history_selected.remove(&file.id); }
                                }
                            }
                            if !exists && is_video && session.state.is_terminal() && file.closed_at.is_some()
                                && file.recovery.is_none()
                                && matches!(file.state, MediaFileState::Missing | MediaFileState::Closed)
                                && ui.button("重新定位…").outline().small().clicked()
                            {
                                *act = LiveAct::Relocate(file.id.clone());
                            }
                            if session.state.is_terminal()
                                && file.segment_index.is_some()
                                && matches!(file.state, MediaFileState::Failed | MediaFileState::Missing)
                                && matches!(ext.as_str(), "mp4" | "mkv" | "ts")
                                && !exists
                            {
                                let pending = runtime.is_pending(&format!("live.recover.{}", file.id));
                                if ui.button(if pending { "恢复中…" } else { "尝试恢复" })
                                    .icon(IconName::RotateCcw).outline().small().disabled(pending)
                                    .tooltip("寻找保留的 FLV 并重新封装，保留源文件")
                                    .clicked()
                                {
                                    *act = LiveAct::RecoverMedia(file.id.clone());
                                }
                                if ui.button("查看源 FLV").outline().small().clicked() {
                                    *act = LiveAct::OpenRecoverySource(file.id.clone());
                                }
                            }
                            if let Some(receipt) = &file.recovery {
                                let pending = runtime.is_pending(&format!("live.recycle.{}", file.id));
                                if ui.button("清理源 FLV…").outline().small().disabled(!exists || pending)
                                    .tooltip("核对已恢复的视频和原始分段后，将源文件移到应用回收站")
                                    .clicked() {
                                    *act = LiveAct::RecycleSource(file.id.clone(), receipt.source.clone());
                                }
                            }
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
                                if eligible.iter().any(|eligible| eligible.id == file.id)
                                    && ui.button("送去投稿").icon(IconName::Upload).outline().small().clicked()
                                {
                                    *act = upload_from_recording(store, session, [file]);
                                }
                            }
                        });
                    });
                });
            }
        });
    });
}

fn is_non_empty_file(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
}

fn upload_from_recording<'a>(
    store: &RecordingStore,
    session: &LiveSession,
    videos: impl IntoIterator<Item = &'a bililiveloom_core::recording::MediaFile>,
) -> LiveAct {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;

    let danmaku_stems: HashSet<_> = store.media_files.iter()
        .filter(|file| file.session_id == session.id && file.kind == MediaFileKind::Danmaku)
        .filter(|file| file.state == MediaFileState::Closed && is_non_empty_file(&file.path))
        .map(|file| Path::new(&file.path).with_extension(""))
        .collect();
    let mut files = Vec::new();
    let mut files_with_danmaku = HashMap::new();
    let mut sidecar_cover = None;
    for file in videos {
        let path = file.path.trim();
        if sidecar_cover.is_none() {
            let video = Path::new(path);
            let direct = video.with_extension("cover.jpg");
            let segment_base = file.segment_index.and_then(|index| {
                let (base, suffix) = video.file_stem()?.to_str()?.rsplit_once('_')?;
                let number = suffix.strip_prefix("part").or_else(|| suffix.strip_prefix("PART"))?;
                (number.parse::<u32>().ok()? == index)
                    .then(|| video.with_file_name(format!("{base}.cover.jpg")))
            });
            sidecar_cover = std::iter::once(direct)
                .chain(segment_base)
                .find_map(|path| path.to_str().filter(|path| is_non_empty_file(path)).map(str::to_owned));
        }
        let has_danmaku = danmaku_stems.contains(&Path::new(path).with_extension(""));
        if files_with_danmaku.insert(path.to_string(), has_danmaku).is_none() {
            files.push(path.to_string());
        }
    }
    let cover = store.media_files.iter()
        .filter(|file| file.session_id == session.id && file.kind == MediaFileKind::Cover)
        .filter(|file| file.state == MediaFileState::Closed && is_non_empty_file(&file.path))
        .min_by(|left, right| left.opened_at.cmp(&right.opened_at).then_with(|| left.id.cmp(&right.id)))
        .map(|file| file.path.clone())
        .or(sidecar_cover);
    LiveAct::UploadFrom {
        files,
        context: UploadRecordingContext {
            title: session.title.clone(),
            user: session.room_name.clone(),
            room_id: session.room_id,
            started_at: session.started_at,
            cover,
            use_cover: true,
            files_with_danmaku,
            file_scenes: Default::default(),
        },
    }
}

fn session_state_tone(state: bililiveloom_core::recording::LiveSessionState) -> widgets::Tone {
    match state {
        bililiveloom_core::recording::LiveSessionState::Live => widgets::Tone::Live,
        bililiveloom_core::recording::LiveSessionState::Ending => widgets::Tone::Warning,
        bililiveloom_core::recording::LiveSessionState::Ended => widgets::Tone::Neutral,
    }
}

fn attempts_tab(ui: &mut Ui<'_>, app: &mut DesktopApp) {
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
                if let Some(kind) = error.failure_kind() {
                    widgets::hint(ui, format!("失败类型：{}", kind.label()));
                }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverrideField {
    Engine,
    Quality,
    StreamFormat,
    StreamCodec,
    OutputFormat,
    SegmentMode,
    SegmentMinutes,
    SegmentSizeMb,
    SaveCover,
    QualityRetry,
    RecordRetryImmediately,
    OnlyAudio,
    DanmakuEnabled,
    DanmakuGift,
    DanmakuSuperchat,
    DanmakuGuard,
    DanmakuRoomChange,
    DanmakuServerTimestamp,
    DanmakuRaw,
    DanmakuAccount,
    CustomHost,
    TitleKeywords,
    HandleTimeStart,
    HandleTimeEnd,
    MonitorInterval,
}

fn option_label<T: Copy + PartialEq>(options: &[(T, &'static str)], value: T) -> &'static str {
    options
        .iter()
        .find(|(candidate, _)| *candidate == value)
        .map(|(_, label)| *label)
        .unwrap_or("未知")
}

fn on_off_label(value: bool) -> &'static str {
    if value { "启用" } else { "关闭" }
}

/// Overridden fields for the "仅显示修改项" view: label plus the effective room
/// value (the inherited value is shown under each control in the full form).
fn summarize_overrides(
    draft: &bililiveloom_core::recording::RoomOverrides,
    accounts: &[Account],
) -> Vec<(OverrideField, &'static str, String)> {
    let mut out: Vec<(OverrideField, &'static str, String)> = Vec::new();
    if let Some(v) = draft.engine {
        out.push((OverrideField::Engine, "录制引擎", option_label(&RecorderEngine::ALL, v).into()));
    }
    if let Some(v) = draft.quality {
        out.push((OverrideField::Quality, "录制画质 qn", v.to_string()));
    }
    if let Some(v) = draft.stream_format {
        out.push((OverrideField::StreamFormat, "直播流格式", option_label(&RecorderStreamFormat::ALL, v).into()));
    }
    if let Some(v) = draft.stream_codec {
        out.push((OverrideField::StreamCodec, "直播流编码", option_label(&RecorderStreamCodec::ALL, v).into()));
    }
    if let Some(v) = draft.output_format {
        out.push((OverrideField::OutputFormat, "输出容器", option_label(&RecorderOutputFormat::ALL, v).into()));
    }
    if let Some(v) = draft.segment_mode {
        out.push((OverrideField::SegmentMode, "分段方式", option_label(&RecorderSegmentMode::ALL, v).into()));
    }
    if let Some(v) = draft.segment_minutes {
        out.push((OverrideField::SegmentMinutes, "分段时长", format!("{v} 分钟")));
    }
    if let Some(v) = draft.segment_size_mb {
        out.push((OverrideField::SegmentSizeMb, "分段大小", format!("{v} MiB")));
    }
    if let Some(v) = draft.save_cover {
        out.push((OverrideField::SaveCover, "保存直播间封面", on_off_label(v).into()));
    }
    if let Some(v) = draft.quality_retry {
        out.push((OverrideField::QualityRetry, "获取直播流重试次数", v.to_string()));
    }
    if let Some(v) = draft.record_retry_immediately {
        out.push((OverrideField::RecordRetryImmediately, "录制结束后立即重试", on_off_label(v).into()));
    }
    if let Some(v) = draft.only_audio {
        out.push((OverrideField::OnlyAudio, "仅录制音频", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_enabled {
        out.push((OverrideField::DanmakuEnabled, "聊天（保存弹幕）", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_gift {
        out.push((OverrideField::DanmakuGift, "礼物", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_superchat {
        out.push((OverrideField::DanmakuSuperchat, "SuperChat", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_guard {
        out.push((OverrideField::DanmakuGuard, "舰长", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_room_change {
        out.push((OverrideField::DanmakuRoomChange, "房间变化", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_server_timestamp {
        out.push((OverrideField::DanmakuServerTimestamp, "服务器时间戳", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_raw {
        out.push((OverrideField::DanmakuRaw, "raw 原始消息", on_off_label(v).into()));
    }
    if let Some(v) = &draft.danmaku_account {
        let text = match v {
            DanmakuAccountSelection::Anonymous => "匿名".to_string(),
            DanmakuAccountSelection::Account(id) => accounts
                .iter()
                .find(|account| account.id == *id)
                .map(danmaku_account_label)
                .unwrap_or_else(|| format!("账户 {id}（当前不可用）")),
        };
        out.push((OverrideField::DanmakuAccount, "直播录制账户", text));
    }
    let text_value = |value: &str| {
        if value.trim().is_empty() { "（空）".to_string() } else { value.to_string() }
    };
    if let Some(v) = &draft.custom_host {
        out.push((OverrideField::CustomHost, "自定义直播流 CDN 主机", text_value(v)));
    }
    if let Some(v) = &draft.title_keywords {
        out.push((OverrideField::TitleKeywords, "标题关键词过滤", text_value(v)));
    }
    if let Some(v) = &draft.handle_time_start {
        out.push((OverrideField::HandleTimeStart, "处理时段开始", text_value(v)));
    }
    if let Some(v) = &draft.handle_time_end {
        out.push((OverrideField::HandleTimeEnd, "处理时段结束", text_value(v)));
    }
    if let Some(v) = draft.monitor_interval_secs {
        out.push((OverrideField::MonitorInterval, "直播间状态检查间隔", format!("{v} 秒")));
    }
    out
}

fn reset_override_field(
    draft: &mut bililiveloom_core::recording::RoomOverrides,
    field: OverrideField,
) {
    match field {
        OverrideField::Engine => draft.engine = None,
        OverrideField::Quality => draft.quality = None,
        OverrideField::StreamFormat => draft.stream_format = None,
        OverrideField::StreamCodec => draft.stream_codec = None,
        OverrideField::OutputFormat => draft.output_format = None,
        OverrideField::SegmentMode => draft.segment_mode = None,
        OverrideField::SegmentMinutes => draft.segment_minutes = None,
        OverrideField::SegmentSizeMb => draft.segment_size_mb = None,
        OverrideField::SaveCover => draft.save_cover = None,
        OverrideField::QualityRetry => draft.quality_retry = None,
        OverrideField::RecordRetryImmediately => draft.record_retry_immediately = None,
        OverrideField::OnlyAudio => draft.only_audio = None,
        OverrideField::DanmakuEnabled => draft.danmaku_enabled = None,
        OverrideField::DanmakuGift => draft.danmaku_gift = None,
        OverrideField::DanmakuSuperchat => draft.danmaku_superchat = None,
        OverrideField::DanmakuGuard => draft.danmaku_guard = None,
        OverrideField::DanmakuRoomChange => draft.danmaku_room_change = None,
        OverrideField::DanmakuServerTimestamp => draft.danmaku_server_timestamp = None,
        OverrideField::DanmakuRaw => draft.danmaku_raw = None,
        OverrideField::DanmakuAccount => draft.danmaku_account = None,
        OverrideField::CustomHost => draft.custom_host = None,
        OverrideField::TitleKeywords => draft.title_keywords = None,
        OverrideField::HandleTimeStart => draft.handle_time_start = None,
        OverrideField::HandleTimeEnd => draft.handle_time_end = None,
        OverrideField::MonitorInterval => draft.monitor_interval_secs = None,
    }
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
    let previous_error = app.live.room_config_error.clone();
    let mut save = false;
    let mut cancel = false;
    ui.sheet("room.config")
        .title(format!("房间配置 · {room_name}"))
        .description("未覆盖的字段逐项继承全局设置；这里只影响这个直播间。“自动录制”开关在房间卡片的“更多”菜单中单独设置。内容与录制选项在下一个新的录制会话开始时冻结并沿用整场（回退、重试不重新读取）；弹幕录制开关、内容覆盖与直播录制账户从下一次直播会话起生效；监控时段、标题关键词与检查间隔等调度设置仍即时生效。")
        .size(680.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    // Bind directly to the persistent form draft: CPUI is
                    // immediate-mode, so a per-frame local clone would discard
                    // every edit before Save can be pressed.
                    let mut only_modified = app.live.room_config_only_modified;
                    let draft = &mut app.live.room_overrides;
                    let selected_engine = draft.engine.unwrap_or(settings.recorder_engine);
                    let is_flv_only = selected_engine.is_flv_only();
                    let is_ffmpeg = selected_engine == RecorderEngine::Ffmpeg;
                    if let Some(err) = &previous_error {
                        widgets::inline_error(ui, err);
                    }
                    ui.separator();
                    ui.row().w_fill().items_center().children(|ui| {
                        widgets::hint(ui, "开关“覆盖”后该字段才使用房间值；关闭后恢复继承。");
                        ui.spacer();
                        if ui.checkbox(&mut only_modified, "仅显示修改项").changed() {
                            app.live.room_config_only_modified = only_modified;
                        }
                        if ui.button("全部恢复继承").ghost().small().clicked() {
                            *draft = bililiveloom_core::recording::RoomOverrides::default();
                        }
                    });
                    if only_modified {
                        let items = summarize_overrides(draft, &accounts);
                        if items.is_empty() {
                            widgets::hint(ui, "当前没有覆盖项，所有字段都继承全局设置。取消“仅显示修改项”可编辑全部字段。");
                        } else {
                            widgets::hint(ui, format!("已覆盖 {} 项；点击“还原继承”只清除该字段：", items.len()));
                            for (field, label, value) in items {
                                ui.row().w_fill().items_center().gap(8).children(|ui| {
                                    ui.text(format!("{label}：{value}")).text_sm();
                                    ui.spacer();
                                    if ui.button("还原继承").outline().small().clicked() {
                                        reset_override_field(draft, field);
                                    }
                                });
                            }
                        }
                    }
                    if !only_modified {
                    widgets::section_header(ui, "录制与封装", "");
                    override_select(
                        ui,
                        "录制引擎",
                        &mut draft.engine,
                        settings.recorder_engine,
                        &RecorderEngine::ALL,
                    );
                    widgets::hint(ui, "引擎是每个房间的首选项：缺失、不支持该房间的输出格式/仅音频/直播源，或引擎在直播仍进行时失败，会自动回退一次到 FFmpeg。");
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
                                widgets::hint(ui, "mesio 通过 -O stdout 输出 FLV，由宿主按关键帧轮转，支持录制中手动切割。HLS 源、仅音频等超出 mesio 能力时，回退 FFmpeg 并保留按大小分段。");
                            } else {
                                widgets::hint(ui, "FFmpeg 由宿主 FLV 管道按关键帧轮转，支持录制中手动切割。大小阈值按中间 FLV 的字节计算，实际分段可能更大。");
                            }
                        }
                        RecorderSegmentMode::TimeOrSize => {
                            widgets::hint(ui, "时长或大小先达到阈值时，在下一个可切分位置轮转。同一会话的重试和引擎回退保留两项阈值。");
                        }
                    }
                    if selected_segment_mode.uses_time_limit() {
                        override_u32(
                            ui,
                            "分段时长（1–1440 分钟）",
                            &mut draft.segment_minutes,
                            base.as_ref()
                                .map(|c| c.segment_minutes.value)
                                .unwrap_or(settings.recorder_segment_minutes),
                            1..=1440,
                        );
                    }
                    if selected_segment_mode.uses_size_limit() {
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
                    override_bool(
                        ui,
                        "保存直播间封面（继承/开/关）",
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
                    ui.separator();
                    widgets::section_header(ui, "弹幕录制", "");
                    widgets::hint(
                        ui,
                        "“聊天”是随录像保存弹幕的总开关；下面的内容开关决定哪些消息写入同名 XML。未覆盖时逐项继承全局“直播录制”设置。",
                    );
                    override_bool(
                        ui,
                        "聊天（随录像保存弹幕）",
                        &mut draft.danmaku_enabled,
                        base.as_ref().map(|c| c.danmaku_enabled.value).unwrap_or(settings.recorder_danmaku),
                    );
                    override_bool(
                        ui,
                        "礼物",
                        &mut draft.danmaku_gift,
                        base.as_ref().map(|c| c.danmaku_gift.value).unwrap_or(settings.recorder_danmaku_gift),
                    );
                    override_bool(
                        ui,
                        "SuperChat",
                        &mut draft.danmaku_superchat,
                        base.as_ref().map(|c| c.danmaku_superchat.value).unwrap_or(settings.recorder_danmaku_superchat),
                    );
                    override_bool(
                        ui,
                        "舰长",
                        &mut draft.danmaku_guard,
                        base.as_ref().map(|c| c.danmaku_guard.value).unwrap_or(settings.recorder_danmaku_guard),
                    );
                    override_bool(
                        ui,
                        "房间变化",
                        &mut draft.danmaku_room_change,
                        base.as_ref().map(|c| c.danmaku_room_change.value).unwrap_or(settings.recorder_danmaku_room_change),
                    );
                    override_bool(
                        ui,
                        "服务器时间戳",
                        &mut draft.danmaku_server_timestamp,
                        base.as_ref().map(|c| c.danmaku_server_timestamp.value).unwrap_or(settings.recorder_danmaku_server_timestamp),
                    );
                    override_bool(
                        ui,
                        "raw 原始消息",
                        &mut draft.danmaku_raw,
                        base.as_ref().map(|c| c.danmaku_raw.value).unwrap_or(settings.recorder_danmaku_raw),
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
                        ui.text("直播录制账户").text_sm().font_medium();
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
                            "当前选择的直播录制账户已不可用或已删除：该直播间下一次直播会话将改用匿名采集并标记为“已降级为匿名”（credential_unavailable），不会自动切换到全局账户或其他账户；请重新选择、改为匿名或恢复继承全局。",
                        );
                    } else if draft.danmaku_account.is_none() && global_account_unusable {
                        widgets::hint(
                            ui,
                            "继承的全局直播录制账户当前不可用或已删除：该直播间下一次直播会话将改用匿名采集并标记为“已降级为匿名”（credential_unavailable），不会自动切换到其他账户；可到全局设置重新选择，或在此改为匿名/指定账户。",
                        );
                    }
                    widgets::hint(
                        ui,
                        "直播录制账户：继承全局时跟随全局直播录制设置中的直播录制账户（当前值见上方括号）；也可为本直播间明确选择“匿名”（不读取任何 Cookie）或某个可用账户。所选账户与上传账户（“biliup_account”/biliup 当前 active 账户）完全无关，不会读取或修改上传账户。选择账户即明确同意：仅用该 biliup 命名账户的只读登录 Cookie 请求弹幕 token；Cookie 只在直播会话开始时读入内存，不写入录制数据、设置、日志或快照，会话结束即释放。账户在直播会话开始时冻结：保存后从下一次直播会话起生效，当前会话仍使用开始时读入的凭据直到结束；会话中修改全局/房间选择、删除或过期账户都不会改变当前会话。所选账户未知、不可用、已删除、UID 不符或凭据文件不可读时，下一次直播会话直接以匿名启动并标记“已降级为匿名”，不会回退到全局账户或其他账户。",
                    );
                    widgets::hint(
                        ui,
                        "弹幕随录制会话采集：FFmpeg、mesio 与内嵌录播姬都支持；没有录制会话就不采集。一个直播会话只建立一条弹幕 WebSocket，分段、重试与引擎回退都不会新开连接；只有被接受的有效视频分段才生成同名 .xml，空分段/无媒体尾部不生成。这里的启用/停用、内容开关覆盖与直播录制账户都逐房间生效，保存后从下一次直播会话起生效；全局默认在“设置 → 直播录制”。",
                    );
                    if selected_engine == RecorderEngine::Mesio {
                        widgets::hint(ui, "mesio 当前仅录制 FLV 视频，不支持仅音频；不满足时会尝试一次 FFmpeg 回退。");
                    } else if !is_ffmpeg {
                        widgets::hint(ui, "内嵌录播姬仅录制 FLV，支持仅音频。");
                    }
                    widgets::section_header(ui, "直播源", "");
                    override_text(
                        ui,
                        "自定义直播流 CDN 主机",
                        &mut draft.custom_host,
                        base.as_ref().map(|c| c.custom_host.value.as_str()).unwrap_or(settings.recorder_custom_host.as_str()),
                        "留空 = 使用 B 站返回的主机",
                    );
                    widgets::section_header(ui, "监控与调度", "");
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
                    }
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
        ui.close_dialog("room.config");
    }
    if save {
        let draft_overrides = app.live.room_overrides.clone();
        let stored_overrides = app.backend.room_overrides(room_id);
        let overrides_changed =
            stored_overrides.as_ref().map_or(true, |stored| *stored != draft_overrides);
        let mut saved_overrides = false;
        let mut save_error: Option<String> = None;
        if overrides_changed {
            match app.backend.set_room_overrides(room_id, draft_overrides) {
                Ok(()) => saved_overrides = true,
                Err(err) => save_error = Some(err),
            }
        }
        match save_error {
            Some(err) => {
                app.live.room_config_error = Some(err.clone());
                app.async_rt.toast("保存房间配置失败", err, ToastTone::Danger);
            }
            None => {
                let detail = if saved_overrides {
                    "内容与录制选项从下一个新的录制会话起生效；监控时段、标题关键词与检查间隔即时生效；弹幕录制开关、内容覆盖与直播录制账户从下一次直播会话生效"
                } else {
                    "没有需要保存的修改"
                };
                app.live.room_config_id = None;
                app.live.room_config_error = None;
                app.async_rt.toast("房间配置已保存", detail, ToastTone::Success);
                ui.close_dialog("room.config");
            }
        }
    }
}

fn room_batch_sheet(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    // Escape/scrim closes the CPUI dialog without a callback; drop the draft
    // flag so the next frame does not reopen it.
    if ui.dialog_dismissed("room.batch") {
        app.live.batch_config_open = false;
        app.live.batch_overrides = bililiveloom_core::recording::RoomOverrides::default();
    }
    if !app.live.batch_config_open {
        return;
    }
    if !ui.is_dialog_open("room.batch") {
        ui.open_dialog("room.batch");
    }
    let settings = app.snapshot.settings.clone();
    let base = bililiveloom_core::recording::resolve_effective_config(
        &settings,
        &bililiveloom_core::recording::RoomOverrides::default(),
    )
    .ok();
    let selected: Vec<u32> = app.live.batch_selection.iter().copied().collect();
    let mut apply = false;
    let mut cancel = false;
    ui.sheet("room.batch")
        .title(format!("批量配置 · 已选 {} 个直播间", selected.len()))
        .description("只把开启“覆盖”的字段写入所选直播间；未开启的字段保留各房间原有设置，也不会清除已有覆盖。")
        .size(620.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(10).children(|ui| {
                    let draft = &mut app.live.batch_overrides;
                    if selected.is_empty() {
                        widgets::inline_error(ui, "没有选中的直播间，请关闭本窗口后在列表中勾选。");
                    }
                    widgets::hint(ui, "未覆盖时继承值为全局设置；打开“覆盖”后该字段才会写入所选直播间。");
                    widgets::section_header(ui, "录制与封装", "");
                    override_select(ui, "录制引擎", &mut draft.engine, settings.recorder_engine, &RecorderEngine::ALL);
                    override_u32(
                        ui,
                        "录制画质 qn（80–30000）",
                        &mut draft.quality,
                        base.as_ref().map(|c| c.quality.value).unwrap_or(settings.recorder_quality),
                        80..=30000,
                    );
                    override_select(ui, "直播流格式", &mut draft.stream_format, settings.recorder_stream_format, &RecorderStreamFormat::ALL);
                    override_select(ui, "直播流编码", &mut draft.stream_codec, settings.recorder_stream_codec, &RecorderStreamCodec::ALL);
                    override_select(ui, "输出容器", &mut draft.output_format, settings.recorder_output_format, &RecorderOutputFormat::ALL);
                    override_select(ui, "分段方式", &mut draft.segment_mode, settings.recorder_segment_mode, &RecorderSegmentMode::ALL);
                    override_u32(ui, "分段时长（1–1440 分钟）", &mut draft.segment_minutes, settings.recorder_segment_minutes, 1..=1440);
                    override_u64(ui, "分段大小（16–1048576 MiB）", &mut draft.segment_size_mb, settings.recorder_segment_size_mb, 16..=1_048_576);
                    override_bool(ui, "保存直播间封面", &mut draft.save_cover, settings.recorder_save_cover);
                    override_u32(ui, "获取直播流重试次数（0–10）", &mut draft.quality_retry, settings.recorder_quality_retry, 0..=10);
                    override_bool(ui, "录制结束后立即重试", &mut draft.record_retry_immediately, settings.recorder_record_retry_immediately);
                    override_bool(ui, "仅录制音频", &mut draft.only_audio, settings.recorder_only_audio);
                    override_bool(ui, "聊天（随录像保存弹幕）", &mut draft.danmaku_enabled, settings.recorder_danmaku);
                    widgets::section_header(ui, "直播源", "");
                    override_text(ui, "自定义直播流 CDN 主机", &mut draft.custom_host, &settings.recorder_custom_host, "留空 = 使用 B 站返回的主机");
                    let has_patch = *draft != bililiveloom_core::recording::RoomOverrides::default();
                    match bililiveloom_core::recording::resolve_effective_config(&settings, draft) {
                        Ok(_) => widgets::hint(
                            ui,
                            if has_patch {
                                "将写入所选直播间开启“覆盖”的字段。若与某房间已有配置组合无效，整批都不会写入。"
                            } else {
                                "尚未开启任何字段的“覆盖”，没有什么可应用。"
                            },
                        ),
                        Err(errors) => {
                            for err in errors.iter().take(4) {
                                widgets::inline_error(ui, &err.to_string());
                            }
                        }
                    }
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("取消").outline().clicked() {
                    cancel = true;
                }
                let has_patch = app.live.batch_overrides != bililiveloom_core::recording::RoomOverrides::default();
                let valid = !selected.is_empty()
                    && has_patch
                    && bililiveloom_core::recording::resolve_effective_config(&settings, &app.live.batch_overrides).is_ok();
                if ui.button("应用到所选直播间").icon(IconName::Save).primary().disabled(!valid).clicked() {
                    apply = true;
                }
            });
        });
    if cancel {
        app.live.batch_config_open = false;
        app.live.batch_overrides = bililiveloom_core::recording::RoomOverrides::default();
        ui.close_dialog("room.batch");
    }
    if apply {
        let patch = app.live.batch_overrides.clone();
        let mut ids = selected;
        if !ids.is_empty() && patch != bililiveloom_core::recording::RoomOverrides::default() {
            ids.sort_unstable();
            app.async_rt.spawn(
                app.backend.clone(),
                "live.rooms.batch.config",
                false,
                Some("已把所选字段应用到所选直播间"),
                move |b| b.merge_rooms_overrides(&ids, &patch).map(|_| Payload::None),
            );
            app.live.batch_config_open = false;
            app.live.batch_overrides = bililiveloom_core::recording::RoomOverrides::default();
            ui.close_dialog("room.batch");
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
    use bililiveloom_core::backend::RoomAddStatus;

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
    let can_retry = app.live.add_results.iter().any(|result| result.status.can_retry());
    let mut add = false;
    let mut retry = false;
    let mut cancel = false;
    ui.sheet("room.add")
        .title("添加 B 站直播间")
        .description("粘贴房间号或 B 站直播链接，可用换行、空格、逗号或分号分隔。")
        .size(520.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    ui.field("直播间号或链接").children(|ui| {
                        if busy {
                            ui.text(app.live.add_room_input.trim()).w_fill();
                        } else {
                            ui.textarea(&mut app.live.add_room_input)
                                .w_fill()
                                .multiline(4)
                                .max_rows(8)
                                .autofocus()
                                .placeholder("例如 5440, https://live.bilibili.com/2233");
                        }
                    });
                    if busy {
                        widgets::hint(ui, "正在读取直播间信息，请稍候…");
                    } else {
                        ui.switch(&mut app.live.auto_record, "新房间开播后自动录制");
                    }
                    if !app.live.add_results.is_empty() {
                        ui.separator();
                        for result in &app.live.add_results {
                            let detail = match &result.status {
                                RoomAddStatus::Added(id) => format!("新增 · 房间 {id}"),
                                RoomAddStatus::AlreadyPresent(id) => format!("已存在 · 房间 {id}"),
                                RoomAddStatus::MetadataUnavailable { room_id, error } => {
                                    format!("待核验 · 房间 {room_id} 已登记 · {error}")
                                }
                                RoomAddStatus::Failed(error) => format!("失败 · {error}"),
                            };
                            ui.column().w_fill().gap(3).children(|ui| {
                                ui.text(&result.reference).w_fill();
                                widgets::hint(ui, detail);
                            });
                        }
                    }
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                if ui.button("关闭").outline().disabled(busy).clicked() {
                    cancel = true;
                }
                if can_retry && ui.button("重试待核验和失败项").outline().disabled(busy).clicked() {
                    retry = true;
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
    if add || retry {
        app.add_live_room(retry);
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
        widgets::hint(ui, format!("未覆盖时继承：{}", if inherited.trim().is_empty() { "空" } else { inherited }));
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
        widgets::hint(ui, format!("未覆盖时继承：{}", if inherited { "启用" } else { "关闭" }));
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
        widgets::hint(ui, format!("未覆盖时继承：{inherited}"));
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
        widgets::hint(ui, format!("未覆盖时继承：{inherited}"));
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
    let inherited_label = options
        .iter()
        .find(|(candidate, _)| *candidate == inherited)
        .map(|(_, label)| *label)
        .unwrap_or("全局设置");
    if let Some(value) = value.as_mut() {
        ui.select(value, options).w_fill();
        widgets::hint(ui, format!("未覆盖时继承：{inherited_label}"));
    } else {
        widgets::hint(ui, format!("继承：{inherited_label}"));
    }
}

#[cfg(test)]
mod recording_switch_tests {
    use super::*;

    fn card(is_recording: bool, auto_record: bool) -> RecorderRoom {
        RecorderRoom { is_recording, auto_record, ..RecorderRoom::default() }
    }

    #[test]
    fn recording_switch_is_independent_from_the_auto_record_badge() {
        // Live but not recording, auto-record on: the switch is OFF and the
        // auto-record badge is still shown.
        let idle = card(false, true);
        assert!(!recording_switch_on(&idle));
        assert!(auto_record_badge(&idle));
        assert_eq!(recording_switch_change(false), RecordingSwitchChange::Stop);

        // Right after the user stops the recording switch while auto-record is
        // on: switch OFF, auto-record badge STAYS ON (the next live records
        // automatically again).
        let stopped = card(false, true);
        assert!(!recording_switch_on(&stopped));
        assert!(auto_record_badge(&stopped));

        // Recording with auto-record on: both the switch and the badge are ON.
        let recording = card(true, true);
        assert!(recording_switch_on(&recording));
        assert!(auto_record_badge(&recording));
        assert_eq!(recording_switch_change(true), RecordingSwitchChange::Start);

        // Manual recording with auto-record off: switch ON, badge OFF.
        let manual = card(true, false);
        assert!(recording_switch_on(&manual));
        assert!(!auto_record_badge(&manual));
        assert_eq!(recording_switch_change(false), RecordingSwitchChange::Stop);
    }

    #[test]
    fn override_summary_lists_only_modified_fields_and_reset_clears_one_field() {
        let mut draft = bililiveloom_core::recording::RoomOverrides::default();
        assert!(summarize_overrides(&draft, &[]).is_empty(), "no overrides, no summary rows");
        draft.engine = Some(RecorderEngine::Mesio);
        draft.quality = Some(6000);
        draft.save_cover = Some(true);
        draft.custom_host = Some(String::new());
        draft.monitor_interval_secs = Some(45);
        let items = summarize_overrides(&draft, &[]);
        let labels: Vec<&str> = items.iter().map(|(_, label, _)| *label).collect();
        assert_eq!(
            labels,
            vec!["录制引擎", "录制画质 qn", "保存直播间封面", "自定义直播流 CDN 主机", "直播间状态检查间隔"]
        );
        assert!(items[0].2.contains("mesio"), "{:?}", items[0]);
        assert_eq!(items[3].2, "（空）");
        let field = items[1].0;
        reset_override_field(&mut draft, field);
        assert_eq!(draft.quality, None);
        assert_eq!(draft.engine, Some(RecorderEngine::Mesio), "only the reset field clears");
        assert_eq!(draft.save_cover, Some(true));
        assert_eq!(draft.monitor_interval_secs, Some(45));
        assert_eq!(summarize_overrides(&draft, &[]).len(), 4);
    }

    #[test]
    fn retry_summary_shows_kind_count_and_next_time() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-30T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let retry = bililiveloom_core::models::RecorderRoomRetry {
            attempts: 3,
            next_retry_at: Some(now + chrono::Duration::seconds(45)),
            failure_kind: "network".into(),
            message: "connection reset".into(),
            failed_at: Some(now),
        };
        let line = retry_summary_line(&retry, now);
        assert!(line.contains("网络异常"), "{line}");
        assert!(line.contains("连续失败 3 次"), "{line}");
        assert!(line.contains("下次重试"), "{line}");

        // A due or already-started retry has no future timestamp to show.
        let due = bililiveloom_core::models::RecorderRoomRetry {
            next_retry_at: Some(now),
            ..retry.clone()
        };
        assert!(retry_summary_line(&due, now).contains("即将重试"));
        let running = bililiveloom_core::models::RecorderRoomRetry {
            next_retry_at: None,
            ..retry.clone()
        };
        assert!(retry_summary_line(&running, now).contains("重试中"));

        // Unknown or legacy codes fall back to a neutral label instead of panicking.
        let unknown = bililiveloom_core::models::RecorderRoomRetry {
            failure_kind: "interrupted".into(),
            next_retry_at: None,
            ..retry
        };
        assert!(retry_summary_line(&unknown, now).contains("未知原因"));
    }
}
