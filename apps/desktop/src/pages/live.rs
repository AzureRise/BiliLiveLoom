use crate::app::DesktopApp;
use crate::async_rt::Payload;
use crate::forms::{LiveTab, ToolsTab};
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{IconName, Style, Ui};

enum LiveAct {
    None,
    AddRoom,
    RefreshAll,
    Auto(u32, bool),
    StartRoom(u32),
    StopRoom(u32),
    RefreshRoom(u32),
    RemoveRoom(u32),
    OpenSession(String),
    OpenPath(String),
    CreateFrom { video: String, subtitle: Option<String> },
    ToolFrom(ToolsTab, String),
    UploadFrom(String),
    SwitchTab(LiveTab),
}

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let recorder = app.snapshot.recorder.clone();
    let infos = app.snapshot.room_cache.clone();
    let sessions = {
        let mut s = app.snapshot.live.sessions.clone();
        s.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        s
    };
    if app.live.selected_session.is_none()
        || !sessions.iter().any(|s| Some(&s.id) == app.live.selected_session.as_ref())
    {
        app.live.selected_session = sessions.first().map(|s| s.id.clone());
    }
    let selected_session = sessions
        .iter()
        .find(|s| Some(&s.id) == app.live.selected_session.as_ref())
        .cloned();
    let add_busy = app.async_rt.is_pending("live.add_room");
    let mut act = LiveAct::None;

    pages::page_scroll(ui, |ui| {
        let on_rooms = app.live.tab == LiveTab::Rooms;
        pages::page_header(ui, "直播录制", app.page.subtitle(), |ui| {
            if !on_rooms && ui.button("返回直播间").icon(IconName::ArrowLeft).ghost().clicked() {
                act = LiveAct::SwitchTab(LiveTab::Rooms);
            }
            let add_open = app.live.add_open;
            if ui.button(if add_open { "收起添加" } else { "添加直播间" }).icon(IconName::Plus).primary().clicked() {
                app.live.add_open = !add_open;
            }
        });

        if on_rooms && app.live.add_open {
            widgets::card(ui, |ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut app.live.add_room_input).placeholder("输入 B 站直播间号或 https://live.bilibili.com/5440").w_fill();
                    ui.switch(&mut app.live.auto_record, "自动录制");
                    if ui.button(if add_busy { "添加中…" } else { "确认添加" }).icon(IconName::Plus).primary().disabled(add_busy).clicked() {
                        act = LiveAct::AddRoom;
                    }
                    if ui.button("取消").ghost().clicked() {
                        app.live.add_open = false;
                    }
                });
            });
        }

        match app.live.tab {
            LiveTab::Rooms => rooms_tab(ui, app, &recorder, &infos, &sessions, &mut act),
            LiveTab::History => history_tab(ui, &sessions, selected_session.as_ref(), &mut act),
            LiveTab::Monitor => monitor_tab(ui, &recorder, &infos, &mut act),
        }
    });

    apply_live_action(app, act);
    let _ = add_busy;
}

fn apply_live_action(app: &mut DesktopApp, act: LiveAct) {
    match act {
        LiveAct::None => {}
        LiveAct::AddRoom => app.add_live_room(),
        LiveAct::RefreshAll => app.refresh_live(),
        LiveAct::Auto(room_id, auto) => {
            let key = format!("live.room.auto.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some(if auto { "已开启自动录制" } else { "已关闭自动录制" }), move |b| {
                b.set_room_auto_record(room_id, auto).map(|_| Payload::None)
            });
        }
        LiveAct::StartRoom(room_id) => {
            let key = format!("live.room.start.{room_id}");
            app.async_rt.spawn(app.backend.clone(), key, false, Some("已请求开始录制"), move |b| {
                b.start_room_recording(room_id).map(|_| Payload::None)
            });
        }
        LiveAct::StopRoom(room_id) => app.confirm_stop_room = Some(room_id),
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
    }
}

fn room_info<'a>(infos: &'a [(u32, LiveRoomInfo)], room_id: u32) -> Option<&'a LiveRoomInfo> {
    infos.iter().find(|(id, _)| *id == room_id).map(|(_, info)| info)
}

fn rooms_tab(
    ui: &mut Ui<'_>,
    app: &mut DesktopApp,
    recorder: &RecorderCached,
    infos: &[(u32, LiveRoomInfo)],
    sessions: &[LiveSession],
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
        let live_now = room.is_streaming || info.is_some_and(|i| i.live_status == 1);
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
    rooms.sort_by_key(|r| (!r.is_recording, !r.is_streaming, !r.auto_record, r.room_id));

    if rooms.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::Video,
                if recorder.rooms.is_empty() { "还没有订阅直播间" } else { "没有符合条件的直播间" },
                "在上方输入 B 站直播间号添加，或调整筛选条件。开启“自动录制”后，引擎检测到开播会自动录制；关闭时仍可手动开始录制。",
                None,
            );
        });
        return;
    }

    ui.grid(210.0).w_fill().gap(12).children(|ui| {
        for room in &rooms {
            let info = room_info(infos, room.room_id);
            let live_now = room.is_streaming || info.is_some_and(|i| i.live_status == 1);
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
            let last_record = sessions
                .iter()
                .filter(|s| s.room_id == room.room_id)
                .max_by_key(|s| s.updated_at)
                .map(|s| format!("上次录制：{}", widgets::ago(s.updated_at)))
                .unwrap_or_else(|| "上次录制：暂无".into());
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
                        if room.auto_record {
                            widgets::badge(ui, "自动", widgets::Tone::Success);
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
                    let mut auto = room.auto_record;
                    if ui.switch(&mut auto, "自动录制").changed() {
                        *act = LiveAct::Auto(room.room_id, auto);
                    }
                    ui.spacer();
                    if room.is_recording {
                        if ui.button("停止").icon(IconName::Stop).outline().small().clicked() {
                            *act = LiveAct::StopRoom(room.room_id);
                        }
                    } else if ui.button("录制").icon(IconName::Play).outline().small().clicked() {
                        *act = LiveAct::StartRoom(room.room_id);
                    }
                    if ui.button("刷新").icon(IconName::Refresh).ghost().small().icon_only().tooltip("刷新直播间").clicked() {
                        *act = LiveAct::RefreshRoom(room.room_id);
                    }
                    if ui.button("移除").icon(IconName::Trash).ghost().small().icon_only().tooltip("移除直播间").clicked() {
                        *act = LiveAct::RemoveRoom(room.room_id);
                    }
                });
            });
        }
    });
}

fn history_tab(
    ui: &mut Ui<'_>,
    sessions: &[LiveSession],
    selected: Option<&LiveSession>,
    act: &mut LiveAct,
) {
    if sessions.is_empty() {
        widgets::inset(ui, |ui| {
            widgets::empty_block(
                ui,
                IconName::History,
                "还没有直播记录",
                "录制开始、打开输出文件、文件完成与直播结束时，WebHook 事件会按场次聚合到这里。也可以先在“自动化 → WebHook 事件”查看收到的原始事件。",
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
                widgets::action_card(ui, is_selected, |ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text(if session.room_name.trim().is_empty() { format!("直播间 {}", session.room_id) } else { session.room_name.clone() }).font_medium().w_fill().truncate();
                        if session.active {
                            widgets::badge(ui, "进行中", widgets::Tone::Live);
                        }
                        if ui.button(if is_selected { "当前" } else { "查看" }).small().ghost().clicked() {
                            *act = LiveAct::OpenSession(session.id.clone());
                        }
                    });
                    ui.text(title).text_sm().muted().truncate();
                    ui.text(format!("{} 个文件 · {} · {}", session.files.len(), human_size(session.total_bytes()), widgets::ago(session.updated_at))).text_sm().muted();
                });
            }
        });

        ui.column().w_fill().gap(12).children(|ui| {
            let Some(session) = selected else {
                widgets::hint(ui, "选择左侧一个场次查看文件。");
                return;
            };
            widgets::card(ui, |ui| {
                ui.row().w_fill().items_start().gap(10).children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.heading(if session.title.trim().is_empty() { "（无标题直播）" } else { session.title.as_str() });
                        ui.text(format!("{} · 直播间 {}", session.room_name, session.room_id)).text_sm().muted();
                    });
                    if session.active {
                        widgets::badge(ui, "进行中", widgets::Tone::Live);
                    } else {
                        widgets::badge(ui, "已结束", widgets::Tone::Neutral);
                    }
                });
                ui.row().w_fill().gap(20).children(|ui| {
                    widgets::stat_cell(ui, "文件", session.files.len(), "", None);
                    widgets::stat_divider(ui);
                    widgets::stat_cell(ui, "体积", human_size(session.total_bytes()), "", None);
                    widgets::stat_divider(ui);
                    widgets::stat_cell(ui, "媒体时长", human_duration(session.total_duration()), "", None);
                    widgets::stat_divider(ui);
                    widgets::stat_cell(ui, "开始", session.started_at.map(widgets::short_time).unwrap_or_else(|| "—".into()), "", None);
                });
            });
            for file in &session.files {
                let ext = extension_lower(&file.full_path);
                let is_video = bililiveloom_core::media::VIDEO_EXTENSIONS.contains(&ext.as_str());
                let exists = std::path::Path::new(&file.full_path).is_file();
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_start().children(|ui| {
                        ui.column().w_fill().gap(3).children(|ui| {
                            ui.row().gap(8).items_center().children(|ui| {
                                ui.text(file.relative_path.clone()).font_medium().truncate();
                                match file.status.as_str() {
                                    "recording" => widgets::badge(ui, "写入中", widgets::Tone::Live),
                                    "failed" => widgets::badge(ui, "写入失败", widgets::Tone::Danger),
                                    _ => widgets::badge(ui, "已关闭", widgets::Tone::Success),
                                }
                                if !exists {
                                    widgets::badge(ui, "盘上未找到", widgets::Tone::Warning);
                                }
                            });
                            ui.text(file.full_path.clone()).text_sm().mono().muted().truncate();
                            ui.text(format!("{} · {}", human_size(file.size_bytes), file.duration_seconds.map(human_duration).unwrap_or_else(|| "时长未知".into()))).text_sm().muted();
                        });
                        ui.flow().gap(6).children(|ui| {
                            if ui.button("打开位置").icon(IconName::FolderOpen).outline().small().disabled(!exists).clicked() {
                                *act = LiveAct::OpenPath(file.full_path.clone());
                            }
                            if is_video && exists {
                                if ui.button("压制成片").icon(IconName::Film).primary().small().clicked() {
                                    let sub = find_subtitle_for(&file.full_path);
                                    *act = LiveAct::CreateFrom { video: file.full_path.clone(), subtitle: sub };
                                }
                                if ui.button("转码").icon(IconName::Refresh).outline().small().clicked() {
                                    *act = LiveAct::ToolFrom(ToolsTab::Transcode, file.full_path.clone());
                                }
                                if ui.button("上传").icon(IconName::Upload).outline().small().clicked() {
                                    *act = LiveAct::UploadFrom(file.full_path.clone());
                                }
                            }
                        });
                    });
                });
            }
        });
    });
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
            widgets::empty_block(ui, IconName::Monitor, "监控室还是空的", "先在直播录制页卡片区添加 B 站直播间，这里会用状态卡同屏展示开播、录制与自动录制状态。", None);
        });
        return;
    }
    ui.grid(300.0).w_fill().gap(12).children(|ui| {
        for room in &recorder.rooms {
            let info = room_info(infos, room.room_id);
            let live_now = room.is_streaming || info.is_some_and(|i| i.live_status == 1);
            let name = if !room.name.trim().is_empty() { room.name.clone() } else if let Some(i) = info { i.uname.clone() } else { room.display_name() };
            widgets::card(ui, |ui| {
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let t = ui.theme();
                    widgets::dot(ui, if room.is_recording { theme::live_color(&t) } else if live_now { theme::calm_color(&t) } else { t.muted_foreground }, 9.0);
                    ui.text(name.clone()).font_semibold().w_fill().truncate();
                    if room.is_recording {
                        widgets::badge(ui, "录制中", widgets::Tone::Live);
                    } else if live_now {
                        widgets::badge(ui, "直播中", widgets::Tone::Accent);
                    } else {
                        widgets::badge(ui, "未开播", widgets::Tone::Neutral);
                    }
                });
                ui.text(format!("直播间 {} · {}", room.room_id, if room.auto_record { "自动录制" } else { "手动录制" })).text_sm().muted();
                let title = info.map(|i| i.title.clone()).filter(|s| !s.is_empty()).unwrap_or_else(|| room.title.clone());
                ui.text(if title.is_empty() { "尚未取得直播标题".into() } else { title }).w_fill();
                if let Some(i) = info {
                    let mut meta = Vec::new();
                    if !i.area.is_empty() { meta.push(i.area.clone()); }
                    if i.online > 0 { meta.push(format!("人气 {}", i.online)); }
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
