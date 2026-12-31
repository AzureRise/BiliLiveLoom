use crate::app::DesktopApp;
use crate::async_rt::{AsyncRuntime, Payload, ToastTone};
use crate::forms::{LiveForm, LiveTab, ToolsTab, UploadRecordingContext};
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use bililiveloom_core::recording::{
    history, AttemptState, RecordingAccountSelection, EngineKind, LiveSession, MediaFile, MediaFileKind,
    MediaFileState, RecordingStore,
};
use chrono::{Datelike, Local, NaiveDate};
use cpui::{IconName, Style, Ui};
use bililiveloom_core::room_prefs::{RoomPrefs, RoomView};
use std::cell::RefCell;
use std::path::Path;


enum LiveAct {
    None,
    RefreshAll,
    SetAutoRecord(u32, bool),
    StartRoom(u32),
    StopRoom(u32),
    CutRoom(u32),
    RefreshRoom(u32),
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
    BatchSyncFiles(Vec<String>, Vec<MediaFile>),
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
    Detail(u32),
}

/// Actions chosen from a room's "更多" menu. Presentation-level actions
/// (pin, order, group) stay in the desktop prefs; the rest map to `LiveAct`.
enum RoomMenuAction {
    Cut,
    Detail,
    Config,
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
            LiveTab::Rooms => {
                // Temporarily split the immutable render inputs from desktop actions.
                // A one-second statistics repaint must not clone the recording history.
                let recorder = std::mem::take(&mut app.snapshot.recorder);
                let infos = std::mem::take(&mut app.snapshot.room_cache);
                let store = std::mem::take(&mut app.snapshot.recording);
                rooms_tab(ui, app, &recorder, &infos, &store, &mut act);
                app.snapshot.recording = store;
                app.snapshot.room_cache = infos;
                app.snapshot.recorder = recorder;
            }
            LiveTab::History => history_tab(ui, &app.snapshot.recording, &mut app.live, &app.async_rt, &mut act),
            LiveTab::Attempts => attempts_tab(ui, app),
        }
    });

    apply_live_action(app, ui, act);
    // Seed from the saved room layer before the first autosave pass, including
    // the frame that opens the sheet from the card menu.
    if app.sheet_room_open {
        app.sheet_room_open = false;
        app.live.room_editor = RoomEditor::new(app.live.room_overrides.clone());
        ui.open_dialog("room.config");
    }
    editor::show(app, ui);
    room_detail_sheet(app, ui);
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
        LiveAct::BatchSyncFiles(files, covers) => {
            app.async_rt.spawn(app.backend.clone(), "live.sync_history", false, None,
                move |_| checked_history_sync(files, covers));
        }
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
            let saved = app.backend.room_overrides(room_id);
            app.live.room_config_error = saved.is_none().then(|| "该房间已移除，请刷新直播间。".into());
            app.live.room_overrides = saved.unwrap_or_default();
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
        LiveAct::Detail(id) => {
            app.live.room_detail = Some(id);
            ui.open_dialog("room.detail");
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

mod cards;
use cards::room_detail_sheet;

fn recording_identity_hint(ui: &mut Ui<'_>, store: &RecordingStore, session: Option<&LiveSession>) {
    let Some(session) = session.filter(|s| !s.state.is_terminal()) else { return; };
    let config = store.attempts.iter().rev()
        .find(|a| a.session_id == session.id && a.state == AttemptState::Running)
        .and_then(|a| a.config.as_ref());
    if config.is_some_and(|c| c.recording_degradation.is_some()) {
        widgets::badge(ui, "已降级为匿名", widgets::Tone::Warning);
    }
}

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
        if ui.menu_item("房间详情").clicked() {
            return Some(RoomMenuAction::Detail);
        }
        if ui.menu_item("房间设置").clicked() {
            return Some(RoomMenuAction::Config);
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
        RoomMenuAction::Detail => *act = LiveAct::Detail(room_id),
        RoomMenuAction::Config => *act = LiveAct::ConfigRoom(room_id),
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
                let summary = cards::summary(room, latest_session, store);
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
                    cards::status(ui, room, live_now);
                    recording_identity_hint(ui, store, latest_session);
                    widgets::hint(ui, if room.auto_record { "自动录制 · 开" } else { "自动录制 · 关" });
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
                        widgets::hint(ui, &summary);
                        cards::warning(ui, room, latest_session, store, act);
                    });
                    let (rate, total) = cards::metrics(&app.live, id);
                    if app.live.show_rate {
                        ui.text(if room.is_recording { &rate } else { "" }).w(90).text_sm();
                    }
                    if app.live.show_size {
                        ui.text(if room.is_recording { &total } else { "" }).w(106).text_sm();
                    }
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
    cards::sample(ui, app, recorder);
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
            if prefs.view == RoomView::List {
                ui.checkbox(&mut app.live.show_rate, "码率");
                ui.checkbox(&mut app.live.show_size, "已录体积");
            }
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
    if !app.live.batch_config_open {
        app.live.batch_selection.retain(|id| pool_ids.contains(id));
    }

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
    let compact = app.snapshot.settings.compact_room_cards;
    let show_cover = app.snapshot.settings.show_room_covers;
    let cover_height = if compact { 82.0 } else { 112.0 };
    if rooms.iter().any(|r| r.retry.is_some()) {
        ui.request_repaint_after(std::time::Duration::from_secs(1));
    }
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
                    if ui.button("批量设置…").outline().small().disabled(none).clicked() {
                        app.live.room_editor = Default::default();
                        app.live.batch_config_open = true;
                    }
                });
                widgets::hint(ui, "添加要修改的设置项，预览每个房间的变化后再应用。");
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
    ui.grid(if compact { 252.0 } else { 280.0 }).w_fill().gap(if compact { 8 } else { 12 }).children(|ui| {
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
            let latest_session = history::latest_session_for_room(store, room.room_id);
            let recording_summary = cards::summary(room, latest_session, store);
            let cover_url = info.map(|i| i.cover.as_str())
                .filter(|s| !s.trim().is_empty()).unwrap_or(&room.cover);
            let cover_bitmap = app.live.cover_bitmap(room.room_id).cloned();
            let avatar_url = info.map(|i| i.avatar.trim()).unwrap_or_default();
            let avatar = app.live.avatars.avatar(avatar_url).cloned();
            let cover_bg = if room.is_recording {
                theme::live_bg(&t)
            } else if live_now {
                theme::accent_soft(&t)
            } else {
                theme::inset_bg(&t)
            };
            let live_fg = theme::live_color(&t);
            let (_, card) = ui.container(
                Style::column()
                    .w_fill()
                    .p(8)
                    .gap(8)
                    .bg(t.surface)
                    .border(1, if room.is_recording { live_fg } else { t.border })
                    .rounded(t.radius_lg),
            )
            .children_with_response(|ui| {
                if show_cover {
                    let (_, cover) = ui.container(
                        Style::stack().w_fill().h(cover_height).bg(cover_bg)
                            .rounded(t.radius).overflow_hidden(),
                    ).children_with_response(|ui| {
                        if let Some(bitmap) = &cover_bitmap {
                            ui.image(bitmap).size(cpui::Sizing::FILL, cover_height)
                                .alt(format!("{name} 的直播间封面"));
                        }
                        ui.container(Style::default().absolute().inset(0.0).bg(theme::cover_scrim(&t)))
                            .children(|_| {});
                        ui.container(Style::column().absolute().inset(0.0).p(8).gap(4)).children(|ui| {
                            cards::status(ui, room, live_now);
                            recording_identity_hint(ui, store, latest_session);
                            ui.spacer();
                            ui.text(&title).text_sm().font_semibold().text_color(theme::cover_foreground()).w_fill().truncate();
                        });
                    });
                    if !cover_url.is_empty() {
                        if cover.hovered() {
                            ui.set_cursor(cpui::CursorIcon::Pointer);
                            ui.tooltip(&cover, "预览封面");
                        }
                        if cover.clicked() {
                            app.open_room_cover(cover_url);
                        }
                    }
                } else {
                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                        cards::status(ui, room, live_now);
                        recording_identity_hint(ui, store, latest_session);
                        ui.text(&title).text_sm().w_fill().truncate();
                    });
                }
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
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let side = if compact { 24.0 } else { 30.0 };
                    if let Some(bitmap) = &avatar {
                        ui.image(bitmap).size(side, side).alt(format!("{name} 的头像"));
                    } else {
                        ui.avatar(&name).size(side);
                    }
                    if prefs.is_pinned(room.room_id) { widgets::badge(ui, "置顶", widgets::Tone::Neutral); }
                    ui.text(&name).w_fill().font_medium().truncate();
                    widgets::hint(ui, room.room_id);
                });
                ui.row().w_fill().gap(4).items_center().children(|ui| {
                    ui.text(&recording_summary).text_sm();
                    if room.is_recording {
                        let (rate, total) = cards::metrics(&app.live, room.room_id);
                        ui.spacer();
                        ui.text(rate).text_sm().tooltip("近 10 秒平均写入码率");
                        ui.spacer();
                        ui.text(total).text_sm().tooltip("本场累计视频体积");
                    }
                });
                cards::warning(ui, room, latest_session, store, act);
                ui.container(Style::row().w_fill().h(1.0).bg(t.border)).children(|_| {});
                ui.row().w_fill().gap(4).items_center().children(|ui| {
                    widgets::hint(ui, if auto_record_badge(room) { "自动录制 · 开" } else { "自动录制 · 关" });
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
            if show_cover || !avatar_url.is_empty() {
                // CPUI exposes the preceding layout in logical window pixels.
                // Wait for layout rather than fetching the entire room pool.
                let rect = card.rect();
                if rect.h <= 0.0 {
                    ui.request_repaint();
                } else if rect.y + rect.h >= -rect.h && rect.y <= ui.window_size().1 + rect.h {
                    if show_cover { app.ensure_room_image(room.room_id, cover_url, false); }
                    app.ensure_room_image(room.room_id, avatar_url, true);
                }
            }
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

fn manual_sync_covers(files: &[MediaFile], selected: &[&MediaFile]) -> Vec<MediaFile> {
    use std::collections::HashSet;
    let sessions: HashSet<_> = selected.iter().map(|f| f.session_id.as_str())
        .filter(|id| !id.is_empty()).collect();
    let mut seen = HashSet::new();
    files.iter()
        .filter(|f| f.kind == MediaFileKind::Cover && f.state == MediaFileState::Closed
            && sessions.contains(f.session_id.as_str()))
        .filter(|f| bililiveloom_core::media::IMAGE_EXTENSIONS.contains(&extension_lower(&f.path).as_str()))
        .filter(|f| seen.insert(&f.path))
        .cloned().collect()
}

fn checked_history_sync(mut files: Vec<String>, covers: Vec<MediaFile>) -> Result<Payload, String> {
    let mut skipped_covers = 0;
    for cover in covers {
        if bililiveloom_core::flows::assets::validate_recorded_cover(
            Path::new(&cover.path), cover.size_bytes, cover.cover_digest,
        ) {
            files.push(cover.path);
        } else {
            skipped_covers += 1;
        }
    }
    if files.is_empty() {
        return Err("没有可用的直播封面，请检查原文件".into());
    }
    Ok(Payload::HistorySync { files, skipped_covers })
}

fn history_tab(
    ui: &mut Ui<'_>,
    store: &RecordingStore,
    live: &mut LiveForm,
    runtime: &AsyncRuntime,
    act: &mut LiveAct,
) {
    let selected: Vec<_> = store.media_files.iter().filter(|file| {
        live.history_selected.contains(&file.id) && file.kind == MediaFileKind::Video
            && file.state == MediaFileState::Closed && is_non_empty_file(&file.path)
    }).collect();
    let selected_paths: Vec<_> = selected.iter().map(|file| file.path.clone()).collect();
    widgets::card(ui, |ui| {
        ui.flow().gap(8).items_center().children(|ui| {
            let count = selected_paths.len();
            if ui.button(format!("所选送去投稿 ({count})")).outline().small().disabled(count == 0).clicked() {
                *act = LiveAct::BatchUploadFiles(selected_paths.clone());
            }
            if ui.button(format!("所选送去工作台 ({count})")).outline().small().disabled(count == 0).clicked() {
                *act = LiveAct::BatchWorkbenchFiles(selected_paths.clone());
            }
            let pending = runtime.is_pending("live.sync_history");
            let sync = ui.button(if pending { "核对素材中…".into() } else { format!("所选送去同步 ({count})") })
                .outline().small().disabled(pending || count == 0).response();
            ui.dropdown_menu(&sync).children(|ui| {
                let covers = manual_sync_covers(&store.media_files, &selected);
                if ui.menu_item("只添加所选视频").clicked() {
                    *act = LiveAct::BatchSyncFiles(selected_paths.clone(), vec![]);
                }
                if ui.menu_item(format!("视频和同场直播封面（{} 张）", covers.len()))
                    .disabled(covers.is_empty()).clicked() {
                    *act = LiveAct::BatchSyncFiles(selected_paths.clone(), covers.clone());
                }
                if ui.menu_item("只添加同场直播封面").disabled(covers.is_empty()).clicked() {
                    *act = LiveAct::BatchSyncFiles(vec![], covers);
                }
            });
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
                "这里显示录制存储中的场次与视频文件：本机 FFmpeg、mesio 与内嵌录播姬的录制，以及外部录播姬通过 WebHook 上报的记录。DDTV / oneLiveRec 等其他 WebHook 事件只用于幂等去重，不会出现在这里；升级前旧版 live.json 的场次会一次性导入。",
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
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
    DanmakuChat,
    DanmakuGift,
    DanmakuSuperchat,
    DanmakuGuard,
    DanmakuRoomChange,
    DanmakuServerTimestamp,
    DanmakuRaw,
    RecordingAccount,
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
    if let Some(v) = draft.danmaku_chat {
        out.push((OverrideField::DanmakuChat, "普通弹幕", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_gift {
        out.push((OverrideField::DanmakuGift, "礼物", on_off_label(v).into()));
    }
    if let Some(v) = draft.danmaku_superchat {
        out.push((OverrideField::DanmakuSuperchat, "醒目留言", on_off_label(v).into()));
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
        out.push((OverrideField::DanmakuRaw, "保留原始消息", on_off_label(v).into()));
    }
    if let Some(v) = &draft.recording_account {
        let text = match v {
            RecordingAccountSelection::Anonymous => "匿名".to_string(),
            RecordingAccountSelection::Account(id) => accounts
                .iter()
                .find(|account| account.id == *id)
                .map(recording_account_label)
                .unwrap_or_else(|| format!("账户 {id}（当前不可用）")),
        };
        out.push((OverrideField::RecordingAccount, "录制账户", text));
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
        OverrideField::DanmakuChat => draft.danmaku_chat = None,
        OverrideField::DanmakuGift => draft.danmaku_gift = None,
        OverrideField::DanmakuSuperchat => draft.danmaku_superchat = None,
        OverrideField::DanmakuGuard => draft.danmaku_guard = None,
        OverrideField::DanmakuRoomChange => draft.danmaku_room_change = None,
        OverrideField::DanmakuServerTimestamp => draft.danmaku_server_timestamp = None,
        OverrideField::DanmakuRaw => draft.danmaku_raw = None,
        OverrideField::RecordingAccount => draft.recording_account = None,
        OverrideField::CustomHost => draft.custom_host = None,
        OverrideField::TitleKeywords => draft.title_keywords = None,
        OverrideField::HandleTimeStart => draft.handle_time_start = None,
        OverrideField::HandleTimeEnd => draft.handle_time_end = None,
        OverrideField::MonitorInterval => draft.monitor_interval_secs = None,
    }
}

mod editor;
pub use editor::{RoomEditor, flush_room_edits, poll_room_edits};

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

/// Non-secret recording account label.
fn recording_account_label(account: &Account) -> String {
    let label = match account.uid {
        Some(uid) => format!("{} · UID {uid}", account.display_name()),
        None => account.display_name().to_string(),
    };
    if bililiveloom_core::eligible_for_recording(account) { label } else { format!("{label}（不可用）") }
}

#[cfg(test)]
mod recording_switch_tests {
    use super::*;

    #[test]
    fn manual_sync_history_includes_only_closed_same_session_covers_once() {
        let path = std::env::temp_dir().join(format!("sync-cover-{}.png", bililiveloom_core::flows::new_id()));
        image::RgbImage::new(2, 2).save(&path).unwrap();
        let video = MediaFile { session_id: "session".into(), ..Default::default() };
        let second = MediaFile { segment_index: Some(1), ..video.clone() };
        let cover = MediaFile {
            path: path.to_string_lossy().into_owned(), kind: MediaFileKind::Cover,
            size_bytes: std::fs::metadata(&path).unwrap().len(),
            state: MediaFileState::Closed, ..video.clone()
        };
        let mut files = vec![
            MediaFile { session_id: "other".into(), ..cover.clone() },
            MediaFile { state: MediaFileState::Writing, ..cover.clone() },
        ];
        let chosen = [&video, &second];
        assert!(manual_sync_covers(&files, &chosen).is_empty());
        files.extend([cover.clone(), cover.clone()]);
        let selected = manual_sync_covers(&files, &chosen);
        assert_eq!(selected, vec![cover.clone()]);
        assert!(checked_history_sync(vec![], selected.clone()).is_ok());
        let invalid = MediaFile { cover_digest: Some([0; 32]), ..cover.clone() };
        assert!(checked_history_sync(vec![], vec![invalid]).is_err());
        std::fs::remove_file(path).unwrap();
        assert!(checked_history_sync(vec![], selected.clone()).is_err());
        assert!(matches!(checked_history_sync(vec!["video.flv".into()], selected),
            Ok(Payload::HistorySync { files, skipped_covers: 1 }) if files == ["video.flv"]));
    }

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
