use crate::app::{DesktopApp, Page};
use crate::async_rt::Payload;
use crate::forms::{LiveTab, SettingsTab, ToolsTab};
use crate::pages;
use crate::theme;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{IconName, Ui};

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
    let settings = app.snapshot.settings.clone();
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
    let events_count = app.snapshot.live.events.len();
    let recorder_tool = app
        .snapshot
        .tools
        .get("recorder")
        .map(|t| (t.available, t.detail.clone()))
        .unwrap_or((false, "未探测".into()));
    let live_sync_error = app.live_sync_error.clone();
    let add_busy = app.async_rt.is_pending("live.add_room");
    let sync_busy = app.async_rt.is_pending("live.sync");
    let mut act = LiveAct::None;
    let mut navigate: Option<Page> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "直播录制", app.page.subtitle(), |ui| {
            let refresh_busy = app.async_rt.is_pending("live.sync");
            if ui.button(if refresh_busy { "刷新中…" } else { "刷新状态" }).icon(IconName::Refresh).outline().disabled(refresh_busy || !recorder.running).clicked() {
                act = LiveAct::RefreshAll;
            }
        });
        let engine = settings.recorder_engine;
        let ffmpeg_tool = app.snapshot.tools.get("ffmpeg").map(|t| (t.available, t.detail.clone())).unwrap_or((false, "未探测".into()));
        let (engine_label, engine_available, engine_detail) = match engine {
            RecorderEngine::Bililive => ("录播姬 v2 引擎", recorder_tool.0, format!("录播姬 v2 CLI（BililiveRecorder.Cli.exe）：{}", recorder_tool.1)),
            RecorderEngine::Ffmpeg => ("FFmpeg 录制引擎", ffmpeg_tool.0, format!("FFmpeg：{}", ffmpeg_tool.1)),
        };
        if !engine_available {
            ui.alert(format!("{engine_detail}。选定引擎会自动启动，但引擎路径当前不可用；请在“设置 → 工具与引擎”配置路径，或把工具放到程序旁的 tools 目录。")).title("录制引擎未就绪").warning();
            if ui.button("打开工具设置").icon(IconName::Wrench).outline().small().clicked() {
                app.settings.tab = SettingsTab::Tools;
                navigate = Some(Page::Settings);
            }
        }
        if let Some(err) = recorder.error.clone() {
            ui.alert(&err).title("录播姬提示").warning();
        }
        if let Some(err) = &live_sync_error {
            ui.alert(err).title("最近一次直播状态刷新未完全成功").warning();
        }

        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                let t = ui.theme();
                widgets::dot(ui, if recorder.running { t.success } else { t.muted_foreground }, 9.0);
                ui.heading(engine_label);
                if recorder.running {
                    widgets::badge(ui, "运行中", widgets::Tone::Success);
                    match engine {
                        RecorderEngine::Bililive => { ui.text(format!("{} · PID {} · 本地端口 {}", recorder.version, recorder.pid.unwrap_or(0), settings.recorder_api_port)).text_sm().muted(); }
                        RecorderEngine::Ffmpeg => { ui.text(format!("{} · {} 个直播间 · 检查间隔 {} 秒", recorder.version, recorder.rooms.len(), settings.monitor_interval_secs)).text_sm().muted(); }
                    }
                } else {
                    widgets::badge(ui, if recorder.error.is_some() { "启动失败" } else { "自动启动中" }, if recorder.error.is_some() { widgets::Tone::Danger } else { widgets::Tone::Neutral });
                    ui.text("选定引擎后由应用自动启动，无需手动点启动开关").text_sm().muted();
                }
                ui.spacer();
                let webhook = app.snapshot.webhook.clone();
                if webhook.running {
                    widgets::badge(ui, "WebHook 监听中", widgets::Tone::Accent);
                } else {
                    widgets::badge(ui, "WebHook 未监听", widgets::Tone::Warning);
                }
            });
            ui.row().w_fill().gap(14).items_center().children(|ui| {
                ui.text("录制工作目录").text_sm().muted();
                ui.text(settings.records_dir.clone()).text_sm().mono().truncate().w_fill();
                if ui.button("打开目录").icon(IconName::FolderOpen).ghost().small().clicked() {
                    act = LiveAct::OpenPath(settings.records_dir.clone());
                }
                if ui.button("录制设置").icon(IconName::Settings).ghost().small().clicked() {
                    app.settings.tab = SettingsTab::Recorder;
                    navigate = Some(Page::Settings);
                }
            });
            let hook = app.snapshot.webhook.address.clone();
            widgets::hint(ui, match (engine, recorder.running) {
                (RecorderEngine::Bililive, true) => format!("录播姬本地接口 127.0.0.1:{} · WebHook {} · 轮询间隔 {} 秒 · 已记录 {} 个事件", settings.recorder_api_port, hook, settings.monitor_interval_secs, events_count),
                (RecorderEngine::Bililive, false) => format!("正在自动启动录播姬 v2 并把本机 WebHook 追加到其 webHookUrls（保留其它端点）；WebHook 端口 {} · 已记录 {} 个事件", settings.webhook_port, events_count),
                (RecorderEngine::Ffmpeg, true) => format!("后台自动检查间隔 {} 秒 · WebHook {} · 已记录 {} 个事件 · 房间列表保存在应用数据目录", settings.monitor_interval_secs, hook, events_count),
                (RecorderEngine::Ffmpeg, false) => format!("正在自动启动 FFmpeg 录制引擎（后台按 {} 秒间隔检查）· WebHook 端口 {} · 已记录 {} 个事件", settings.monitor_interval_secs, settings.webhook_port, events_count),
            });
        });

        ui.tabs(
            &mut app.live.tab,
            &[(LiveTab::Rooms, "直播间"), (LiveTab::History, "直播记录"), (LiveTab::Monitor, "监控室")],
        );

        if app.live.tab == LiveTab::Rooms {
            widgets::card(ui, |ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text_input(&mut app.live.add_room_input).placeholder("输入 B 站直播间号或 https://live.bilibili.com/5440").w_fill();
                    ui.switch(&mut app.live.auto_record, "自动录制");
                    if ui.button(if add_busy { "添加中…" } else { "添加直播间" }).icon(IconName::Plus).primary().disabled(add_busy).clicked() {
                        act = LiveAct::AddRoom;
                    }
                });
                widgets::hint(ui, match engine {
                    RecorderEngine::Bililive => "添加时会把直播间写入录播姬，并通过 B 站公开接口补全主播名、标题和开播状态；自动录制/立即录制由录播姬执行。直播录制只支持 B 站。",
                    RecorderEngine::Ffmpeg => "添加后直播间保存在应用数据目录；后台检查发现开播且“自动录制”开启时由 FFmpeg 录制，关闭自动录制仍可手动立即录制。直播录制只支持 B 站。",
                });
            });
        }

        match app.live.tab {
            LiveTab::Rooms => rooms_tab(ui, &recorder, &infos, &mut act),
            LiveTab::History => history_tab(ui, &sessions, selected_session.as_ref(), &mut act),
            LiveTab::Monitor => monitor_tab(ui, &recorder, &infos, &mut act),
        }
    });

    if let Some(page) = navigate {
        app.navigate(page);
    }
    apply_live_action(app, act);
    let _ = (sync_busy, add_busy);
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
    recorder: &RecorderCached,
    infos: &[(u32, LiveRoomInfo)],
    act: &mut LiveAct,
) {
    if recorder.rooms.is_empty() {
        let mut empty = false;
        widgets::inset(ui, |ui| {
            empty = widgets::empty_block(
                ui,
                IconName::Video,
                if recorder.running { "还没有订阅直播间" } else { "正在自动启动录制引擎…" },
                "在上方输入 B 站直播间号添加。开启“自动录制”后，引擎检测到开播会自动录制；关闭时仍可手动开始录制。",
                None,
            );
            let _ = empty;
        });
        return;
    }
    let mut rooms = recorder.rooms.clone();
    rooms.sort_by_key(|r| (!r.is_recording, !r.is_streaming, !r.auto_record, r.room_id));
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
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| room.title.clone());
        let busy_auto = false;
        let busy_start = false;
        let busy_stop = false;
        let _ = (busy_auto, busy_start, busy_stop);
        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(12).items_start().children(|ui| {
                let t = ui.theme();
                ui.column().gap(8).items_center().w(18.0).children(|ui| {
                    widgets::dot(ui, if room.is_recording { theme::live_color(&t) } else if live_now { theme::calm_color(&t) } else { t.muted_foreground }, 9.0);
                });
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.heading(name.clone());
                        ui.text(format!("房间 {}", room.room_id)).text_sm().muted();
                        if room.is_recording {
                            widgets::badge(ui, "录制中", widgets::Tone::Live);
                        } else if live_now {
                            widgets::badge(ui, "直播中", widgets::Tone::Accent);
                        } else {
                            widgets::badge(ui, "未开播", widgets::Tone::Neutral);
                        }
                        if room.auto_record {
                            widgets::badge(ui, "自动录制开", widgets::Tone::Success);
                        }
                    });
                    ui.text(if title.is_empty() { "尚未获取标题；录播姬刷新房间后会更新".into() } else { title }).muted().truncate();
                    let mut meta = Vec::new();
                    if let Some(i) = info {
                        if !i.area.is_empty() { meta.push(i.area.clone()); }
                        if i.online > 0 { meta.push(format!("人气 {}", i.online)); }
                    }
                    if let Some(area) = room.parent_area_name.as_ref().filter(|s| !s.is_empty()) {
                        if info.is_none_or(|i| !i.area.contains(area)) {
                            meta.push(area.clone());
                        }
                    }
                    if room.short_id > 0 { meta.push(format!("短号 {}", room.short_id)); }
                    if room.uid > 0 { meta.push(format!("UID {}", room.uid)); }
                    if !meta.is_empty() {
                        ui.text(meta.join(" · ")).text_sm().muted().truncate();
                    }
                    ui.flow().gap(8).items_center().children(|ui| {
                        let mut auto = room.auto_record;
                        if ui.switch(&mut auto, "自动录制").changed() {
                            *act = LiveAct::Auto(room.room_id, auto);
                        }
                        if room.is_recording {
                            if ui.button("停止录制").icon(IconName::Stop).outline().small().clicked() {
                                *act = LiveAct::StopRoom(room.room_id);
                            }
                        } else if ui.button("开始录制").icon(IconName::Play).outline().small().clicked() {
                            *act = LiveAct::StartRoom(room.room_id);
                        }
                        if ui.button("刷新").icon(IconName::Refresh).ghost().small().clicked() {
                            *act = LiveAct::RefreshRoom(room.room_id);
                        }
                        if ui.button("查看监控").icon(IconName::Monitor).ghost().small().clicked() {
                            *act = LiveAct::SwitchTab(LiveTab::Monitor);
                        }
                        if ui.button("移除").icon(IconName::Trash).ghost().small().clicked() {
                            *act = LiveAct::RemoveRoom(room.room_id);
                        }
                    });
                });
            });
        });
    }
    widgets::hint(ui, "提示：在“查看监控”切换到“监控室”页签可同屏看所有直播间的开播状态。移除直播间不会删除已录制文件。");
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
                "录播姬开始录制、打开输出文件、文件完成与直播结束时，WebHook 事件会按场次聚合到这里。也可以先在“自动化 → WebHook 事件”查看收到的原始事件。",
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
                ui.row().w_fill().gap(24).children(|ui| {
                    widgets::stat_cell(ui, "文件", session.files.len(), "", None);
                    widgets::stat_cell(ui, "体积", human_size(session.total_bytes()), "", None);
                    widgets::stat_cell(ui, "媒体时长", human_duration(session.total_duration()), "", None);
                    widgets::stat_cell(ui, "开始", session.started_at.map(widgets::short_time).unwrap_or_else(|| "—".into()), "", None);
                });
            });
            if session.files.is_empty() {
                widgets::card(ui, |ui| {
                    widgets::hint(ui, "这场直播没有文件事件。文件事件来自录播姬的 recording.output.opened / closed；如果录制未启动或 WebHook 未送达，请查看“WebHook 事件”和录播姬设置。");
                });
            }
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
            widgets::empty_block(ui, IconName::Monitor, "监控室还是空的", "先在“直播间”页签添加 B 站直播间并启动录播姬，这里会用状态卡同屏展示开播、录制与自动录制状态。", None);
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
                    widgets::hint(ui, "尚未取得 B 站资料。点“刷新”获取主播名、标题和开播状态。");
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
