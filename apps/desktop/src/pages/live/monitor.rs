use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use crate::widgets;
#[cfg(windows)]
use bililiveloom_core::ffmpeg_recorder::{fetch_play_info, parse_stream_choice};
use bililiveloom_core::models::{LiveRoomInfo, RecorderRoom};
use bililiveloom_core::preview_danmaku::{PreviewDanmakuFeed, PreviewDanmakuSnapshot};
#[cfg(windows)]
use bililiveloom_core::models::{RecorderStreamCodec, RecorderStreamFormat};
use cpui::{IconName, Ui, Waker};
use layout::{Grid, Layout, Span};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

mod layout;
#[cfg(windows)]
mod window;

pub(super) const DIALOG: &str = "live.monitor";
/// Preview quality choices (qn) shown in the monitor sidebar. Preview quality
/// is independent of the recording quality setting.
const PREVIEW_QUALITIES: [(u32, &str); 5] = [
    (80, "流畅"),
    (150, "高清"),
    (250, "超清"),
    (400, "蓝光"),
    (10000, "原画"),
];

fn preview_quality_of(app: &DesktopApp) -> u32 {
    let quality = app.snapshot.settings.monitor_preview_quality;
    PREVIEW_QUALITIES
        .iter()
        .map(|(qn, _)| *qn)
        .find(|qn| *qn == quality)
        .unwrap_or(150)
}
const MAX_PREVIEWS: usize = 9;
static MPV: OnceLock<Option<PathBuf>> = OnceLock::new();
thread_local! {
    static ROOM_SEARCH: RefCell<String> = const { RefCell::new(String::new()) };
    static SELECTED_ROOMS: RefCell<BTreeSet<u32>> = const { RefCell::new(BTreeSet::new()) };
    /// Viewing-only danmaku feeds for rooms currently shown in the monitor
    /// window, keyed by room id. Never tied to recording sessions.
    static DANMAKU_FEEDS: RefCell<BTreeMap<u32, PreviewDanmakuFeed>> = const { RefCell::new(BTreeMap::new()) };
}

const SAVE_LAYOUT: &str = "live.monitor.save-layout";
const RESTORE_LAYOUT: &str = "live.monitor.restore-layout";
const BATCH_PLAY: &str = "live.monitor.batch-play";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PreviewFormat {
    Flv,
    Hls,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Preview {
    room_id: u32,
    format: PreviewFormat,
    #[serde(default)]
    span: Span,
    /// Preview volume 0–100; saved with the layout.
    #[serde(default = "default_preview_volume")]
    volume: u8,
    /// Per-room mute; previews start muted until the user unmutes them.
    #[serde(default = "default_preview_muted")]
    muted: bool,
}

fn default_preview_volume() -> u8 {
    100
}

fn default_preview_muted() -> bool {
    true
}

impl Preview {
    fn new(room_id: u32, format: PreviewFormat) -> Self {
        Self {
            room_id,
            format,
            span: Span::default(),
            volume: default_preview_volume(),
            muted: default_preview_muted(),
        }
    }
}

/// Window-level monitor state shared by the preview window and this UI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MonitorStatus {
    pub(super) all_muted: bool,
    pub(super) solo: Option<u32>,
    pub(super) maximized: Option<u32>,
}

/// Effective mute for one preview: the master mute, the room's own mute, or
/// another room being played solo.
#[cfg(any(windows, test))]
fn effective_preview_muted(room_id: u32, room_muted: bool, all_muted: bool, solo: Option<u32>) -> bool {
    all_muted || room_muted || solo.is_some_and(|solo| solo != room_id)
}

/// Stop every viewing-only danmaku feed (monitor dialog closed).
fn stop_danmaku_feeds() {
    DANMAKU_FEEDS.with(|feeds| {
        let mut feeds = feeds.borrow_mut();
        for (_, mut feed) in std::mem::take(&mut *feeds) {
            feed.stop();
        }
    });
}

/// Keep one read-only danmaku feed per room shown in the monitor window:
/// start missing feeds and stop feeds of rooms that left the window. Feeds are
/// independent of recording sessions and write nothing to disk.
fn sync_danmaku_feeds(active: &[ActivePreview], waker: Waker) {
    let wanted: BTreeSet<u32> = active.iter().map(|tile| tile.preview.room_id).collect();
    DANMAKU_FEEDS.with(|feeds| {
        let mut feeds = feeds.borrow_mut();
        let stale: Vec<u32> = feeds
            .keys()
            .copied()
            .filter(|id| !wanted.contains(id))
            .collect();
        for id in stale {
            if let Some(mut feed) = feeds.remove(&id) {
                feed.stop();
            }
        }
        for id in wanted {
            if feeds.contains_key(&id) {
                continue;
            }
            let waker = waker.clone();
            if let Ok(feed) = PreviewDanmakuFeed::start(id, move || waker.wake()) {
                feeds.insert(id, feed);
            }
        }
    });
}

fn danmaku_snapshot(room_id: u32) -> Option<PreviewDanmakuSnapshot> {
    DANMAKU_FEEDS.with(|feeds| feeds.borrow().get(&room_id).map(|feed| feed.snapshot()))
}

fn monitor_status() -> MonitorStatus {
    #[cfg(windows)]
    return window::status();
    #[cfg(not(windows))]
    MonitorStatus::default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActivePreview {
    id: u64,
    preview: Preview,
    playing: bool,
}

pub(super) fn add_room(app: &mut DesktopApp, ui: &mut Ui<'_>, room_id: u32) {
    ui.open_dialog(DIALOG);
    let Some(executable) = MPV.get_or_init(find_player) else {
        return;
    };
    let (grid, active) = active_players();
    if active.iter().any(|tile| tile.preview.room_id == room_id) {
        #[cfg(windows)]
        window::show_window();
        return;
    }
    if app.async_rt.is_pending(RESTORE_LAYOUT) || app.async_rt.is_pending(BATCH_PLAY) {
        return;
    }
    let specs: Vec<_> = active.iter().map(|tile| tile.preview).collect();
    let preview = Preview::new(room_id, PreviewFormat::Flv);
    if !fits_additions(grid, &specs, [preview]) {
        app.async_rt
            .toast("无法加入监控室", "当前布局没有空位。", ToastTone::Warning);
        return;
    }
    queue_player(app, executable, preview, ui.waker());
}

fn fits_additions(
    grid: Grid,
    current: &[Preview],
    additions: impl IntoIterator<Item = Preview>,
) -> bool {
    let mut specs = current.to_vec();
    for preview in additions {
        if specs
            .iter()
            .any(|existing| existing.room_id == preview.room_id)
        {
            return false;
        }
        specs.push(preview);
    }
    grid.fits(&specs)
}

fn queue_player(app: &mut DesktopApp, path: &Path, preview: Preview, waker: Waker) {
    let key = request_key(preview.room_id);
    if !app.async_rt.is_pending(&key) {
        let path = path.to_path_buf();
        let quality = preview_quality_of(app);
        app.async_rt
            .spawn(app.backend.clone(), key, false, None, move |_| {
                open_player(&path, preview, quality, waker).map(|_| Payload::None)
            });
    }
}

pub(super) fn show(
    app: &mut DesktopApp,
    ui: &mut Ui<'_>,
    rooms: &[RecorderRoom],
    infos: &[(u32, LiveRoomInfo)],
) {
    if !ui.is_dialog_open(DIALOG) {
        stop_danmaku_feeds();
        return;
    }
    let player = MPV.get_or_init(find_player).as_deref();
    let (grid, active) = active_players();
    sync_danmaku_feeds(&active, ui.waker());
    let audio_status = monitor_status();
    let preview_quality = preview_quality_of(app);
    #[cfg(windows)]
    window::set_preview_quality(preview_quality);
    let specs: Vec<_> = active.iter().map(|tile| tile.preview).collect();
    let room_for_more = fits_additions(grid, &specs, [Preview::new(0, PreviewFormat::Flv)]);
    let layout_path = (!app.snapshot.data_dir.is_empty())
        .then(|| Path::new(&app.snapshot.data_dir).join("monitor-layout.json"));
    let restoring = app.async_rt.is_pending(RESTORE_LAYOUT);
    let batching = app.async_rt.is_pending(BATCH_PLAY);
    let pending_play = batching
        || rooms
            .iter()
            .any(|room| app.async_rt.is_pending(&request_key(room.room_id)));
    let mut selected = SELECTED_ROOMS.with(|rooms| rooms.borrow().clone());
    selected.retain(|id| {
        rooms.iter().any(|room| room.room_id == *id)
            && !active.iter().any(|tile| tile.preview.room_id == *id)
            && !app.async_rt.is_pending(&request_key(*id))
    });
    let mut rooms: Vec<_> = rooms.iter().collect();
    rooms.sort_by_key(|room| {
        (
            active
                .iter()
                .position(|tile| tile.preview.room_id == room.room_id)
                .unwrap_or(MAX_PREVIEWS),
            room.room_id,
        )
    });
    let mut play = None;
    let mut stop = None;
    let mut close = false;
    let mut show_window = false;
    let mut close_window = false;
    let mut save = false;
    let mut restore = false;
    let mut move_preview = None;
    let mut change_grid = None;
    let mut change_span = None;
    let mut refresh = None;
    let mut batch = false;
    let mut quality_change: Option<u32> = None;
    let mut audio_change: Option<(u32, Option<u8>, Option<bool>)> = None;
    let mut all_muted_change: Option<bool> = None;
    let mut solo_change: Option<Option<u32>> = None;
    let mut maximize_change: Option<Option<u32>> = None;
    let mut search = ROOM_SEARCH.with(|query| query.borrow().clone());
    let diagnostic = match player {
        Some(path) => format!("已找到 mpv · {}", path.display()),
        None if cfg!(windows) => concat!(
            "找不到 mpv.exe。请检查应用程序旁的 tools 文件夹，",
            "或把 mpv 所在的目录加入 PATH，然后重新启动应用。"
        )
        .to_owned(),
        None => "当前平台没有启用独立预览播放器。".to_owned(),
    };
    ui.sheet(DIALOG)
        .title("监控室")
        .description("选择房间和格式，将预览加入同一监控室窗口。关闭预览窗口会停止全部预览。")
        .size(650.0)
        .children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().gap(12).children(|ui| {
                    widgets::hint(ui, &diagnostic);
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        widgets::hint(ui, "预览画质");
                        let mut quality = preview_quality;
                        let options: Vec<(u32, &str)> = PREVIEW_QUALITIES.to_vec();
                        if ui.select(&mut quality, &options).w(96).small().changed() {
                            quality_change = Some(quality);
                        }
                        save = ui
                            .button("保存布局")
                            .outline()
                            .small()
                            .disabled(
                                active.is_empty()
                                    || restoring
                                    || layout_path.is_none()
                                    || app.async_rt.is_pending(SAVE_LAYOUT),
                            )
                            .clicked();
                        if !selected.is_empty() || batching {
                            let label = if batching {
                                "正在批量加入…".into()
                            } else {
                                format!("批量加入 {} 路（FLV）", selected.len())
                            };
                            batch = ui
                                .button(label)
                                .outline()
                                .small()
                                .disabled(
                                    restoring
                                        || pending_play
                                        || player.is_none()
                                        || !fits_additions(
                                            grid,
                                            &specs,
                                            selected
                                                .iter()
                                                .map(|&id| Preview::new(id, PreviewFormat::Flv)),
                                        ),
                                )
                                .clicked();
                        }
                        restore = ui
                            .button(if restoring {
                                "正在恢复…"
                            } else {
                                "恢复布局"
                            })
                            .outline()
                            .small()
                            .disabled(
                                restoring
                                    || pending_play
                                    || !active.is_empty()
                                    || player.is_none()
                                    || !layout_path.as_ref().is_some_and(|path| path.is_file()),
                            )
                            .clicked();
                    });
                    if !active.is_empty() {
                        ui.row().w_fill().gap(6).children(|ui| {
                            for (option, label) in Grid::OPTIONS {
                                let button = ui.button(label).small().disabled(
                                    restoring || (option != grid && !option.fits(&specs)),
                                );
                                let button = if option == grid {
                                    button.primary()
                                } else {
                                    button.outline()
                                };
                                if button.clicked() && option != grid {
                                    change_grid = Some(option);
                                }
                            }
                        });
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            let all_label = if audio_status.all_muted {
                                "取消全部静音"
                            } else {
                                "全部静音"
                            };
                            if ui
                                .button(all_label)
                                .outline()
                                .small()
                                .disabled(restoring)
                                .clicked()
                            {
                                all_muted_change = Some(!audio_status.all_muted);
                            }
                            if let Some(solo) = audio_status.solo
                                && ui
                                    .button(format!("取消只听 #{solo}"))
                                    .outline()
                                    .small()
                                    .disabled(restoring)
                                    .clicked()
                            {
                                solo_change = Some(None);
                            }
                            if audio_status.maximized.is_some()
                                && ui
                                    .button("退出全屏")
                                    .outline()
                                    .small()
                                    .disabled(restoring)
                                    .clicked()
                            {
                                maximize_change = Some(None);
                            }
                        });
                        widgets::hint(ui, "预览默认静音。每路可单独静音、调音量或「只听这路」；音量与静音随布局保存。「全部静音」只影响本次预览。「全屏」把该路铺满预览窗口。预览画面悬停时按 M 可快速切换该路静音（Ctrl+M 暂未启用）。侧栏弹幕与醒目留言为只读预览，不写入录制或历史。");
                    }
                    ui.text_input(&mut search)
                        .w_fill()
                        .placeholder("搜索房间号、主播或标题");
                    if !room_for_more {
                        widgets::hint(ui, "当前布局没有空位。可切换布局、缩小占格或停止一路预览。");
                    }
                    if rooms.is_empty() {
                        widgets::hint(ui, "录制池中还没有直播间。");
                    }
                    let query = search.trim().trim_start_matches('#').to_lowercase();
                    let mut visible = false;
                    for room in &rooms {
                        let id = room.room_id;
                        let info = super::room_info(infos, id);
                        if !matches_room(room, info, &query) {
                            continue;
                        }
                        visible = true;
                        let name = info
                            .filter(|info| {
                                room.name.trim().is_empty() && !info.uname.trim().is_empty()
                            })
                            .map_or_else(|| room.display_name(), |info| info.uname.clone());
                        let status = if room.is_streaming {
                            "直播中"
                        } else {
                            info.map_or("状态未知", LiveRoomInfo::live_label)
                        };
                        let position = active.iter().position(|tile| tile.preview.room_id == id);
                        let pending = app.async_rt.is_pending(&request_key(id));
                        widgets::card(ui, |ui| {
                            ui.column().w_fill().gap(6).children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.column().w_fill().gap(4).children(|ui| {
                                        ui.text(name).truncate();
                                        widgets::hint(ui, format!("#{id} · {status}"));
                                    });
                                    if let Some(position) = position {
                                        let tile = active[position];
                                        let playback = if pending {
                                            "正在打开…"
                                        } else if tile.playing {
                                            "播放中"
                                        } else {
                                            "等待画面"
                                        };
                                        widgets::hint(
                                            ui,
                                            format!("第 {} 路 · {playback}", position + 1),
                                        );
                                    } else if pending {
                                        widgets::hint(ui, "正在打开…");
                                    } else {
                                        let disabled = restoring
                                            || batching
                                            || player.is_none()
                                            || !room_for_more;
                                        let mut marked = selected.contains(&id);
                                        let can_select =
                                            !disabled
                                                && fits_additions(
                                                    grid,
                                                    &specs,
                                                    selected.iter().copied().chain([id]).map(
                                                        |id| Preview::new(id, PreviewFormat::Flv),
                                                    ),
                                                );
                                        if (marked || can_select)
                                            && ui.checkbox(&mut marked, "批量").changed()
                                        {
                                            if marked {
                                                selected.insert(id);
                                            } else {
                                                selected.remove(&id);
                                            }
                                        }
                                        for (label, format) in [
                                            ("FLV", PreviewFormat::Flv),
                                            ("HLS", PreviewFormat::Hls),
                                        ] {
                                            if ui
                                                .button(label)
                                                .icon(IconName::Play)
                                                .outline()
                                                .small()
                                                .disabled(disabled)
                                                .clicked()
                                            {
                                                play = Some((id, format));
                                            }
                                        }
                                    }
                                });
                                if let Some(position) = position {
                                    let tile = active[position];
                                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                                        if grid == Grid::Custom {
                                            let mut span = tile.preview.span;
                                            let mut candidate = specs.clone();
                                            let disabled: Vec<_> = Span::OPTIONS
                                                .into_iter()
                                                .filter_map(|(option, _)| {
                                                    candidate[position].span = option;
                                                    (!grid.fits(&candidate)).then_some(option)
                                                })
                                                .collect();
                                            if ui
                                                .select(&mut span, &Span::OPTIONS)
                                                .disabled_options(&disabled)
                                                .small()
                                                .w(84)
                                                .changed()
                                                && !restoring
                                            {
                                                change_span = Some((id, span));
                                            }
                                        }
                                        if ui
                                            .button("前移")
                                            .outline()
                                            .small()
                                            .disabled(restoring || position == 0)
                                            .clicked()
                                        {
                                            move_preview = Some((id, -1));
                                        }
                                        if ui
                                            .button("后移")
                                            .outline()
                                            .small()
                                            .disabled(restoring || position + 1 == active.len())
                                            .clicked()
                                        {
                                            move_preview = Some((id, 1));
                                        }
                                        if ui
                                            .button("刷新单路")
                                            .outline()
                                            .small()
                                            .disabled(restoring || pending)
                                            .clicked()
                                        {
                                            refresh = Some(tile);
                                        }
                                        if ui
                                            .button("停止预览")
                                            .outline()
                                            .small()
                                            .disabled(restoring)
                                            .clicked()
                                        {
                                            stop = Some(id);
                                        }
                                    });
                                    let preview = tile.preview;
                                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                                        if ui
                                            .button(if preview.muted { "取消静音" } else { "静音" })
                                            .icon(if preview.muted {
                                                IconName::VolumeOff
                                            } else {
                                                IconName::Volume
                                            })
                                            .outline()
                                            .small()
                                            .disabled(restoring)
                                            .clicked()
                                        {
                                            audio_change = Some((id, None, Some(!preview.muted)));
                                        }
                                        let mut volume = preview.volume.min(100);
                                        if ui
                                            .slider(&mut volume, 0..=100)
                                            .w(120)
                                            .disabled(restoring)
                                            .changed()
                                        {
                                            audio_change = Some((id, Some(volume), None));
                                        }
                                        widgets::hint(ui, format!("音量 {volume}%"));
                                        let solo_here = audio_status.solo == Some(id);
                                        if ui
                                            .button(if solo_here { "取消只听" } else { "只听这路" })
                                            .outline()
                                            .small()
                                            .disabled(restoring)
                                            .clicked()
                                        {
                                            solo_change = Some(if solo_here { None } else { Some(id) });
                                        }
                                        let max_here = audio_status.maximized == Some(id);
                                        if ui
                                            .button(if max_here { "还原画面" } else { "全屏" })
                                            .outline()
                                            .small()
                                            .disabled(restoring)
                                            .clicked()
                                        {
                                            maximize_change =
                                                Some(if max_here { None } else { Some(id) });
                                        }
                                    });
                                    if let Some(snapshot) = danmaku_snapshot(id) {
                                        ui.column().w_fill().gap(2).children(|ui| {
                                            let mut status_line = format!(
                                                "{} · 已接收 {} 条",
                                                snapshot.state_label(),
                                                snapshot.received
                                            );
                                            if snapshot.state != "connected"
                                                && let Some(err) = &snapshot.last_error
                                            {
                                                status_line.push_str(&format!(" · {err}"));
                                            }
                                            widgets::hint(ui, status_line);
                                            if let Some(sc) = snapshot.super_chats.last() {
                                                ui.text(format!(
                                                    "醒目留言 ¥{} · {}：{}",
                                                    sc.price_cny, sc.user, sc.text
                                                ))
                                                .text_sm()
                                                .font_medium()
                                                .w_fill()
                                                .truncate();
                                            }
                                            let chats: Vec<_> = snapshot
                                                .items
                                                .iter()
                                                .filter(|item| !item.is_super_chat())
                                                .collect();
                                            for item in chats.iter().rev().take(2).rev() {
                                                let line = if item.is_guard() {
                                                    format!("{} {}", item.user, item.text)
                                                } else {
                                                    format!("{}：{}", item.user, item.text)
                                                };
                                                ui.text(line)
                                                    .text_sm()
                                                    .muted()
                                                    .w_fill()
                                                    .truncate();
                                            }
                                        });
                                    }
                                }
                            });
                        });
                    }
                    if !visible && !rooms.is_empty() {
                        widgets::hint(ui, "没有匹配的直播间。");
                    }
                });
            });
            ui.separator();
            ui.row().w_fill().gap(8).justify_end().children(|ui| {
                show_window = ui
                    .button("显示预览窗口")
                    .outline()
                    .disabled(active.is_empty() && !pending_play && !restoring)
                    .clicked();
                close_window = ui
                    .button("关闭全部预览")
                    .outline()
                    .disabled(active.is_empty() && !pending_play && !restoring)
                    .clicked();
                close = ui.button("关闭选房").outline().clicked();
            });
        });
    ROOM_SEARCH.with(|query| *query.borrow_mut() = search);
    if close {
        ui.close_dialog(DIALOG);
    }
    #[cfg(windows)]
    if let Some((room_id, volume, muted)) = audio_change {
        window::set_audio(room_id, volume, muted);
    }
    #[cfg(windows)]
    if let Some(all_muted) = all_muted_change {
        window::set_all_muted(all_muted);
    }
    #[cfg(windows)]
    if let Some(solo) = solo_change {
        window::set_solo(solo);
    }
    #[cfg(windows)]
    if let Some(room) = maximize_change {
        window::set_maximized(room);
    }
    #[cfg(windows)]
    if let Some(id) = stop {
        window::stop(id);
    }
    #[cfg(windows)]
    if show_window {
        window::show_window();
    }
    #[cfg(windows)]
    if close_window {
        window::close_window();
    }
    #[cfg(windows)]
    if let Some((id, offset)) = move_preview {
        window::move_preview(id, offset);
    }
    #[cfg(windows)]
    if let Some(grid) = change_grid {
        window::set_grid(grid);
    }
    #[cfg(windows)]
    if let Some((id, span)) = change_span {
        window::set_span(id, span);
    }
    if let Some(path) = layout_path {
        if save {
            app.async_rt.spawn(
                app.backend.clone(),
                SAVE_LAYOUT,
                false,
                Some("已保存监控室布局"),
                move |_| {
                    layout::save(
                        &path,
                        Layout {
                            grid,
                            previews: specs,
                        },
                    )
                    .map(|_| Payload::None)
                },
            );
        } else if restore && let Some(executable) = player {
            let executable = executable.to_path_buf();
            let room_ids: Vec<_> = rooms.iter().map(|room| room.room_id).collect();
            let waker = ui.waker();
            app.async_rt.spawn(
                app.backend.clone(),
                RESTORE_LAYOUT,
                false,
                None,
                move |_| {
                    let layout = layout::load(&path)?;
                    restore_players(&executable, layout, &room_ids, preview_quality, waker).map(|_| Payload::None)
                },
            );
        }
    }
    if let Some(quality) = quality_change {
        let mut next = app.snapshot.settings.clone();
        next.monitor_preview_quality = quality;
        app.async_rt.spawn(
            app.backend.clone(),
            "live.monitor.quality",
            false,
            Some("监控室预览画质已更新"),
            move |b| b.save_settings(next).map(|_| Payload::None),
        );
        #[cfg(windows)]
        window::set_preview_quality(quality);
    }
    if let (Some((id, format)), Some(path)) = (play, player) {
        queue_player(app, path, Preview::new(id, format), ui.waker());
    }
    if batch && let Some(path) = player {
        let previews: Vec<_> = selected
            .iter()
            .map(|&id| Preview::new(id, PreviewFormat::Flv))
            .collect();
        let path = path.to_path_buf();
        let waker = ui.waker();
        app.async_rt
            .spawn(app.backend.clone(), BATCH_PLAY, false, None, move |_| {
                open_batch(&path, previews, preview_quality, waker).map(|_| Payload::None)
            });
        selected.clear();
    }
    SELECTED_ROOMS.with(|rooms| *rooms.borrow_mut() = selected);
    #[cfg(windows)]
    if let Some(tile) = refresh {
        app.async_rt.spawn(
            app.backend.clone(),
            request_key(tile.preview.room_id),
            false,
            None,
            move |_| restart_player(tile, preview_quality).map(|_| Payload::None),
        );
    }
}

fn matches_room(room: &RecorderRoom, info: Option<&LiveRoomInfo>, query: &str) -> bool {
    query.is_empty()
        || room.room_id.to_string().contains(query)
        || (room.short_id != 0 && room.short_id.to_string().contains(query))
        || room.name.to_lowercase().contains(query)
        || room.title.to_lowercase().contains(query)
        || info.is_some_and(|info| {
            (info.short_id != 0 && info.short_id.to_string().contains(query))
                || info.uname.to_lowercase().contains(query)
                || info.title.to_lowercase().contains(query)
        })
}

fn request_key(room_id: u32) -> String {
    format!("live.monitor.play.{room_id}")
}

fn find_player() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let adjacent = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    let path = std::env::var_os("PATH").unwrap_or_default();
    adjacent
        .into_iter()
        .flat_map(|dir| [dir.join("tools"), dir])
        .chain(std::env::split_paths(&path))
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("mpv.exe"))
        .find(|exe| exe.is_file())
}

fn active_players() -> (Grid, Vec<ActivePreview>) {
    #[cfg(windows)]
    return window::active();
    #[cfg(not(windows))]
    (Grid::Auto, Vec::new())
}

#[cfg(not(windows))]
fn open_player(_executable: &Path, _preview: Preview, _quality: u32, _waker: Waker) -> Result<(), String> {
    Err("当前平台没有启用独立预览播放器。".to_owned())
}

#[cfg(windows)]
fn open_player(executable: &Path, preview: Preview, quality: u32, waker: Waker) -> Result<(), String> {
    let generation = window::prepare(waker)?;
    let tiles = window::reserve(executable.to_path_buf(), vec![preview], generation)?;
    restart_player(tiles[0], quality)
}

#[cfg(windows)]
fn open_batch(executable: &Path, previews: Vec<Preview>, quality: u32, waker: Waker) -> Result<(), String> {
    let generation = window::prepare(waker)?;
    let tiles = window::reserve(executable.to_path_buf(), previews, generation)?;
    let waiting = play_reserved(tiles, generation, quality)?;
    if waiting.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "已保留占格、等待画面的房间：{}",
            waiting.join("、")
        ))
    }
}

#[cfg(not(windows))]
fn open_batch(_executable: &Path, _previews: Vec<Preview>, _quality: u32, _waker: Waker) -> Result<(), String> {
    Err("当前平台没有启用独立预览播放器。".to_owned())
}

#[cfg(windows)]
fn restart_player(tile: ActivePreview, quality: u32) -> Result<(), String> {
    let url = fetch_preview_url(tile.preview, quality)?;
    window::play(tile.id, url)
}

#[cfg(windows)]
fn fetch_preview_url(preview: Preview, quality: u32) -> Result<String, String> {
    let Preview {
        room_id, format, ..
    } = preview;
    let data = fetch_play_info(room_id, quality)
        .map_err(|_| format!("无法读取直播间 {room_id} 的公开播放信息，请稍后重试。"))?;
    let choose =
        |format| parse_stream_choice(&data, quality, format, RecorderStreamCodec::Avc);
    let choice = match format {
        PreviewFormat::Flv => choose(RecorderStreamFormat::FlvOnly),
        PreviewFormat::Hls => choose(RecorderStreamFormat::HlsOnly)
            .or_else(|_| choose(RecorderStreamFormat::Fmp4Only)),
    }
    .map_err(|_| format!("直播间 {room_id} 没有提供该格式的公开直播流。"))?;
    if !is_https_playlist_entry(&choice.url) {
        return Err("直播平台没有返回有效的 HTTPS 播放地址。".to_owned());
    }
    Ok(choice.url)
}

#[cfg(windows)]
fn restore_players(
    executable: &Path,
    mut layout: Layout,
    room_ids: &[u32],
    quality: u32,
    waker: Waker,
) -> Result<(), String> {
    let mut removed = Vec::new();
    layout.previews.retain(|preview| {
        let present = room_ids.contains(&preview.room_id);
        if !present {
            removed.push(preview.room_id.to_string());
        }
        present
    });
    if layout.previews.is_empty() {
        return Err("保存的房间都已从录制池移除。".to_owned());
    }
    let generation = window::prepare(waker)?;
    let tiles = window::restore(executable.to_path_buf(), layout, generation)?;
    let waiting = play_reserved(tiles, generation, quality)?;
    let mut notes = Vec::new();
    if !removed.is_empty() {
        notes.push(format!("已从录制池移除的房间：{}", removed.join("、")));
    }
    if !waiting.is_empty() {
        notes.push(format!(
            "已保留占格、等待画面的房间：{}",
            waiting.join("、")
        ));
    }
    if !notes.is_empty() {
        return Err(notes.join("。"));
    }
    Ok(())
}

#[cfg(windows)]
fn play_reserved(tiles: Vec<ActivePreview>, generation: u64, quality: u32) -> Result<Vec<String>, String> {
    let mut waiting = Vec::new();
    for tile in tiles {
        if !window::is_current(generation) {
            return Err("监控室窗口已关闭。".to_owned());
        }
        if restart_player(tile, quality).is_err() {
            waiting.push(tile.preview.room_id.to_string());
        }
    }
    Ok(waiting)
}

#[cfg(not(windows))]
fn restore_players(
    _executable: &Path,
    _layout: Layout,
    _room_ids: &[u32],
    _quality: u32,
    _waker: Waker,
) -> Result<(), String> {
    Err("当前平台没有启用独立预览播放器。".to_owned())
}

#[cfg(any(windows, test))]
fn is_https_playlist_entry(url: &str) -> bool {
    if url.len() >= 4096
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_add_respects_grid_capacity_and_existing_rooms() {
        let preview = |id| Preview::new(id, PreviewFormat::Flv);
        assert!(fits_additions(Grid::Dual, &[preview(1)], [preview(2)]));
        assert!(!fits_additions(
            Grid::Dual,
            &[preview(1)],
            [preview(2), preview(3)]
        ));
        assert!(!fits_additions(Grid::Nine, &[preview(1)], [preview(1)]));
        assert!(!fits_additions(Grid::Nine, &[], [preview(2), preview(2)]));
    }

    #[test]
    fn effective_mute_combines_master_room_and_solo_state() {
        // Each preview starts muted; unmuting only affects that room.
        assert!(effective_preview_muted(1, true, false, None));
        assert!(!effective_preview_muted(1, false, false, None));
        // Master mute silences every room regardless of its own switch.
        assert!(effective_preview_muted(1, false, true, None));
        // Solo silences all other rooms and leaves the soloed room's own state.
        assert!(!effective_preview_muted(1, false, false, Some(1)));
        assert!(effective_preview_muted(2, false, false, Some(1)));
        assert!(effective_preview_muted(1, true, false, Some(1)));
        assert!(effective_preview_muted(2, false, true, Some(1)));
    }

    #[test]
    fn new_previews_start_muted_at_full_volume() {
        let preview = Preview::new(42, PreviewFormat::Flv);
        assert_eq!(preview.volume, 100);
        assert!(preview.muted, "previews default to muted until the user unmutes");
    }

    #[test]
    fn playlist_accepts_one_https_url_without_credentials() {
        assert!(is_https_playlist_entry(
            "https://cdn.example/live.m3u8?key=abc&part=1"
        ));
        for invalid in [
            "http://cdn.example/live.flv",
            "file:///C:/private.txt",
            "https:///missing-host",
            "https://user@cdn.example/live.flv",
            "https://cdn.example/live.flv\nfile:///C:/private.txt",
            "https://cdn.example\\live.flv",
        ] {
            assert!(!is_https_playlist_entry(invalid));
        }
    }
}
