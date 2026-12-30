use crate::app::{DesktopApp, Page};
use crate::async_rt::{Payload, ToastTone};
use crate::forms::SettingsTab;
use crate::pages;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, IconName, Style, Ui};

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let saved = app.snapshot.settings.clone();
    let dirty = app.settings.draft != saved;
    let probe_pending = app.async_rt.is_pending("settings.probe");
    let mut save = false;
    let mut reset = false;
    let mut probe = false;
    let mut test_notify = false;
    let mut nav: Option<(Page, Option<SettingsTab>)> = None;

    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, "设置", app.page.subtitle(), |ui| {
            if dirty && ui.button("放弃修改").icon(IconName::RotateCcw).ghost().clicked() {
                reset = true;
            }
            if ui.button("保存并应用").icon(IconName::Save).primary().disabled(!dirty).clicked() {
                save = true;
            }
        });
        ui.row().w_fill().gap(20).items_start().children(|ui| {
            ui.column().w(156.0).gap(5).children(|ui| {
                ui.text_input(&mut app.settings_search).w_fill().placeholder("搜索设置");
                let query = app.settings_search.trim().to_lowercase();
                let mut matched = false;
                if !query.is_empty() {
                    for (label, terms, tab) in [
                        ("任务通知标题模板", "通知模板 任务模板 变量 标题模板", SettingsTab::Notifications),
                        ("并发任务数", "并发 性能 队列", SettingsTab::Performance),
                        ("启用弹幕采集", "弹幕 采集", SettingsTab::Recorder),
                        ("复制脱敏环境诊断", "诊断 环境 脱敏", SettingsTab::Backup),
                    ] {
                        if (label.contains(&query) || terms.contains(&query)) && ui.button(label).w_fill().ghost().clicked() {
                            app.settings.tab = tab;
                            app.settings_search = label.to_owned();
                            if tab == SettingsTab::Recorder { app.settings.recorder_tab = 0; }
                        }
                        matched |= label.contains(&query) || terms.contains(&query);
                    }
                    for (index, label, terms) in [
                        (0, "录制 · 基础设置", "目录 保存文件夹 文件命名 封面 默认引擎 分段 时长 大小 输出容器 重试 监控时段 关键词 过滤 仅音频 通知 间隔 并发 等待 cdn host"),
                        (0, "录制 · 弹幕", "弹幕 采集 礼物 聊天 醒目留言 superchat 舰长 原始消息 时间戳 房间变化"),
                        (1, "录制 · B站", "b站 哔哩哔哩 bilibili 画质 原画 流格式 流编码 直播录制账户 账号 匿名 自定义host 检查间隔 并发 等待"),
                    ] {
                        if !terms.contains(&query) { continue; }
                        matched = true;
                        if ui.button(label).w_fill().ghost().clicked() {
                            app.settings.tab = SettingsTab::Recorder;
                            app.settings.recorder_tab = index;
                            if label == "录制 · 弹幕" {
                                app.settings_search = "弹幕".into();
                            } else {
                                app.settings_search.clear();
                            }
                        }
                    }
                }
                for (tab, label, icon, keywords) in [
                    (SettingsTab::General, "常规", IconName::Settings, "外观 主题 启动 后台 托盘 文件目录"),
                    (SettingsTab::Performance, "性能", IconName::Zap, "并发 任务 队列"),
                    (SettingsTab::Recorder, "直播录制", IconName::Video, "基础设置"),
                    (SettingsTab::Tools, "工具与引擎", IconName::FileBinary, "二进制 ffmpeg mesio biliup 录播姬"),
                    (SettingsTab::Notifications, "通知渠道", IconName::Bell, "消息 邮件 webhook 模板 变量 成员 提醒"),
                    (SettingsTab::Backup, "备份与恢复", IconName::Download, "配置 导入 导出 诊断"),
                ] {
                    if !label.contains(&query) && !keywords.to_lowercase().contains(&query) {
                        continue;
                    }
                    matched = true;
                    if settings_nav_item(ui, icon, label, app.settings.tab == tab) {
                        app.settings.tab = tab;
                    }
                }
                if !matched {
                    widgets::hint(ui, "没有匹配的分类");
                }
            });
            ui.column().w_fill().gap(16).children(|ui| {
        show_focused_setting(app, ui);
        match app.settings.tab {
            SettingsTab::General => {
                ui.column().w_fill().gap(10).children(|ui| {
                    ui.text("常规").text_size(17.0).font_semibold();
                    argus_row(ui, IconName::Palette, "外观", "主题在保存后应用；不影响排队与运行中的任务", |ui| {
                        ui.select(&mut app.settings.draft.appearance, &AppearancePref::ALL).w(180);
                    });
                    let mut enabled = app.settings.autostart_enabled;
                    let mut silent = app.settings.draft.autostart_silent;
                    argus_row(ui, IconName::Power, "开机自动启动", "登录 Windows 后自动启动 BiliLiveLoom", |ui| {
                        ui.switch(&mut enabled, "");
                    });
                    argus_row(ui, IconName::Power, "静默自启", "启动后只驻留后台，不显示主窗口", |ui| {
                        ui.switch(&mut silent, "");
                    });
                    let changed_enabled = enabled != app.settings.autostart_enabled;
                    let changed_silent = silent != app.settings.draft.autostart_silent;
                    if changed_enabled || changed_silent {
                        app.settings.draft.autostart_silent = silent;
                        match bililiveloom_core::autostart::set_enabled_with_silent(enabled, silent) {
                            Ok(()) => {
                                app.settings.autostart_enabled = enabled;
                                app.settings.autostart_notice = Some(if enabled {
                                    if silent { "已写入静默开机自启项（--silent）".into() } else { "已写入当前用户开机自启项".into() }
                                } else { "已移除开机自启项".into() });
                            }
                            Err(err) => {
                                app.settings.autostart_notice = Some(format!("操作失败：{err}"));
                                app.settings.autostart_enabled = bililiveloom_core::autostart::enabled();
                            }
                        }
                    }
                    argus_row(ui, IconName::Monitor, "关闭主窗口时", "", |ui| {
                        ui.select(&mut app.settings.draft.close_behavior, &bililiveloom_core::models::CloseBehavior::ALL).w(300);
                    });
                    argus_row(ui, IconName::Monitor, "最小化时", "", |ui| {
                        ui.select(&mut app.settings.draft.minimize_behavior, &bililiveloom_core::models::MinimizeBehavior::ALL).w(240);
                    });
                    argus_row(ui, IconName::Folder, "成片输出目录", "", |ui| {
                        ui.container(Style::row().w(360.0)).children(|ui| {
                            widgets::path_picker(ui, &mut app.settings.draft.output_dir, "选择默认输出目录", "settings.output_dir", FileDialog::open_folder().title("选择默认输出目录"), "选择输出目录");
                        });
                    });
                    argus_row(ui, IconName::Folder, "录制工作目录", "", |ui| {
                        ui.container(Style::row().w(360.0)).children(|ui| {
                            widgets::path_picker(ui, &mut app.settings.draft.records_dir, "选择录制工作目录", "settings.records_dir", FileDialog::open_folder().title("选择录制工作目录"), "选择录制目录");
                        });
                    });
                    argus_row(ui, IconName::Folder, "下载保存目录", "", |ui| {
                        ui.container(Style::row().w(360.0)).children(|ui| {
                            widgets::path_picker(ui, &mut app.settings.draft.downloads_dir, "选择下载保存目录", "settings.downloads_dir", FileDialog::open_folder().title("选择下载目录"), "选择下载目录");
                        });
                    });
                    if let Some(notice) = app.settings.autostart_notice.clone() {
                        if notice.starts_with("操作失败") {
                            widgets::inline_error(ui, &notice);
                        } else {
                            widgets::hint(ui, &notice);
                        }
                    }
                });
            }
            SettingsTab::Performance => {
                ui.column().w_fill().gap(10).children(|ui| {
                    ui.text("性能").text_size(17.0).font_semibold();
                    argus_row(ui, IconName::Zap, "最大并发任务数", "限制同时运行的后台任务数（1–16）", |ui| {
                        ui.number_input(&mut app.settings.draft.max_concurrent, 1_usize..=16).w(120);
                    });
                });
            }
            SettingsTab::Recorder => {
                ui.column().w_fill().gap(14).children(|ui| {
                    ui.column().gap(3).children(|ui| {
                        ui.text("录制配置").text_size(18.0).font_semibold();
                        widgets::hint(ui, "保存并应用后生效，运行中的录制引擎会按能力自动重启应用");
                    });
                    ui.segmented(&mut app.settings.recorder_tab).children(|group| {
                        group.item(0, "基础设置");
                        group.item(1, "B站");
                    });

                    if app.settings.recorder_tab == 0 {
                        let focus_danmaku = app.settings_search.trim() == "弹幕";
                        if focus_danmaku && ui.button("显示全部基础设置").small().ghost().clicked() {
                            app.settings_search.clear();
                        }
                        if !focus_danmaku {
                        widgets::card(ui, |ui| {
                            let d = &mut app.settings.draft;
                            recorder_field(ui, "保存文件夹", |ui| {
                                widgets::path_picker(
                                    ui,
                                    &mut d.records_dir,
                                    "选择录制保存目录",
                                    "settings.recorder.records_dir",
                                    FileDialog::open_folder().title("选择录制保存目录"),
                                    "选择目录",
                                );
                            });
                            recorder_field(ui, "文件命名规则", |ui| {
                                ui.column().w_fill().gap(6).children(|ui| {
                                    ui.text_input(&mut d.recorder_name_rule).w_fill().placeholder("{owner}/{year}-{month}-{date} {hour}-{min}-{sec}-{title}");
                                    ui.flow().w_fill().gap(5).items_center().children(|ui| {
                                        for token in ["[platform]", "[channelId]", "[owner]", "[remarks]", "[title]", "[year]", "[month]", "[date]", "[hour]", "[min]", "[sec]", "[ms]"] {
                                            if ui.button(token).outline().small().clicked() {
                                                d.recorder_name_rule.push_str(token);
                                            }
                                        }
                                    });
                                });
                            });
                            recorder_field(ui, "录制检查间隔", |ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.number_input(&mut d.monitor_interval_secs, 5_u64..=3600).w(140);
                                    ui.text("秒").text_sm().muted();
                                });
                            });
                            recorder_field(ui, "并发数", |ui| {
                                ui.number_input(&mut d.recorder_max_concurrent, 1_u32..=16).w(140);
                            });
                            recorder_field(ui, "等待时间", |ui| {
                                ui.row().gap(8).items_center().children(|ui| {
                                    ui.number_input(&mut d.recorder_wait_ms, 0_u64..=10000).w(140);
                                    ui.text("毫秒").text_sm().muted();
                                });
                            });
                            recorder_field(ui, "保存直播间封面", |ui| {
                                ui.switch(&mut d.recorder_save_cover, "");
                            });
                            recorder_field(ui, "视频格式", |ui| {
                                let flv_only = d.recorder_engine.is_flv_only();
                                if flv_only
                                    && !matches!(d.recorder_stream_format, RecorderStreamFormat::Auto | RecorderStreamFormat::Flv | RecorderStreamFormat::FlvOnly)
                                {
                                    d.recorder_stream_format = RecorderStreamFormat::Auto;
                                }
                                let flv_formats = [
                                    (RecorderStreamFormat::Auto, "自动（FLV 优先）"),
                                    (RecorderStreamFormat::Flv, "优先 FLV"),
                                    (RecorderStreamFormat::FlvOnly, "强制 FLV"),
                                ];
                                let formats: &[(RecorderStreamFormat, &str)] = if flv_only {
                                    &flv_formats
                                } else {
                                    &RecorderStreamFormat::ALL
                                };
                                ui.select(&mut d.recorder_stream_format, formats).w(240);
                                if flv_only {
                                    widgets::hint(ui, "当前引擎只输出 FLV；自动会优先选择 FLV 源，若只能解析到其他格式则按回退策略处理。");
                                }
                            });
                            recorder_field(ui, "默认录制引擎", |ui| {
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.select(&mut d.recorder_engine, &RecorderEngine::ALL).w(240);
                                    widgets::hint(ui, "未在房间配置中覆盖引擎的直播间使用此默认值；修改后从下一次录制尝试起生效，不会打断正在录制的房间。");
                                });
                            });
                            recorder_field(ui, "输出容器", |ui| {
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.select(&mut d.recorder_output_format, &RecorderOutputFormat::ALL).w(240);
                                    widgets::hint(ui, "自动 = 跟随直播源容器。FFmpeg 可转封装为 FLV/TS/MKV/MP4；mesio 与内嵌录播姬只输出 FLV（选择其他容器时按房间回退策略处理）。");
                                });
                            });
                            recorder_field(ui, "分段方式", |ui| {
                                ui.column().w_fill().gap(4).children(|ui| {
                                    ui.select(&mut d.recorder_segment_mode, &RecorderSegmentMode::ALL).w(240);
                                    let caps = bililiveloom_core::engine::capabilities(d.recorder_engine);
                                    match d.recorder_segment_mode {
                                        RecorderSegmentMode::Off => {
                                            widgets::hint(ui, "关闭分段：FFmpeg/mesio 写入单个文件；内嵌录播姬仍以引擎的 _PART000.flv 作为最终文件名。");
                                        }
                                        RecorderSegmentMode::Time => {
                                            widgets::hint(ui, "按时间轮转：FFmpeg/mesio 输出 <base>_partNNN.<ext>；内嵌录播姬使用 <base>_PARTnnn.flv。设置从下一次录制尝试开始生效。");
                                        }
                                        RecorderSegmentMode::Size => {
                                            if caps.size_segmentation {
                                                widgets::hint(ui, "按大小轮转：阈值按关键帧对齐（不是硬上限——当前分段达到阈值后，在下一个关键帧才切换）；非 FLV 容器按中间 FLV 的字节衡量（TS 通常更大，MP4/MKV 略小）。FFmpeg 与 mesio 由宿主 FLV 管道拆分（mesio 经 -O stdout），输出 <base>_partNNN.<ext>；内嵌录播姬仍输出 _PARTnnn.flv。FFmpeg/mesio 没有手动切割；设置从下一次录制尝试开始生效。");
                                            } else {
                                                widgets::hint(ui, "当前引擎不支持原生按大小分段；在允许 FFmpeg 回退时会回退到 FFmpeg 并由宿主 FLV 管道继续按大小分段（Size 保留，不降级为单文件）。");
                                            }
                                        }
                                        RecorderSegmentMode::TimeOrSize => {
                                            widgets::hint(ui, "时长或大小先达到阈值时，在下一个可切分位置轮转。大小按 FLV 字节计算；两项阈值随新录制会话生效。");
                                        }
                                    }
                                });
                            });
                            if d.recorder_segment_mode.uses_time_limit() {
                                recorder_field(ui, "分段时长（1–1440 分钟）", |ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.number_input(&mut d.recorder_segment_minutes, 1_u32..=1440).w(140);
                                        ui.text("分钟").text_sm().muted();
                                    });
                                });
                            }
                            if d.recorder_segment_mode.uses_size_limit() {
                                recorder_field(ui, "分段大小（16–1048576 MiB）", |ui| {
                                    ui.row().gap(8).items_center().children(|ui| {
                                        ui.number_input(&mut d.recorder_segment_size_mb, 16_u64..=1_048_576).w(160);
                                        ui.text("MiB").text_sm().muted();
                                    });
                                });
                            }
                            recorder_field(ui, "流匹配重试次数", |ui| {
                                ui.number_input(&mut d.recorder_quality_retry, 0_u32..=10).w(140);
                            });
                            recorder_field(ui, "录制结束立即重试", |ui| {
                                ui.switch(&mut d.recorder_record_retry_immediately, "");
                            });
                        });
                        }

                        widgets::card(ui, |ui| {
                            widgets::section_header(ui, "弹幕（随录制会话采集）", "无录制会话就不采集");
                            let d = &mut app.settings.draft;
                            ui.column().w_fill().gap(8).children(|ui| {
                                recorder_field(ui, "启用弹幕采集", |ui| {
                                    ui.switch(&mut d.recorder_danmaku, "随录制会话采集弹幕（默认匿名）；没有录制会话就不采集");
                                });
                                widgets::hint(ui, "这是全局开关，并被没有在房间配置中覆盖“聊天（随录像保存弹幕）”的直播间继承；房间可单独设为继承/开/关。采集随直播录制会话启动/结束，没有录制会话就不采集，不能单独手动启停。");
                                if !d.recorder_danmaku {
                                    widgets::hint(ui, "全局“启用弹幕采集”当前关闭：此设置仅对在房间配置中单独开启“聊天（随录像保存弹幕）”的直播间生效。");
                                }
                                widgets::hint(ui, "一个直播会话只建立一条弹幕 WebSocket（匿名或所选账户），分段、重试与引擎回退都不会新开连接；只有被接受的有效视频分段才生成同名 .xml，空分段/无媒体尾部不生成。");
                                widgets::hint(ui, "下面的内容开关是全局默认值，可在房间配置的“弹幕录制”中逐项继承或覆盖（继承/开/关）；修改后从下一次直播会话起生效。直播录制账户在“B站”分栏中选择，也可在房间配置中按房间覆盖。");
                                ui.flow().w_fill().gap(16).items_center().children(|ui| {
                                    ui.switch(&mut d.recorder_danmaku_gift, "礼物（默认开）");
                                    ui.switch(&mut d.recorder_danmaku_superchat, "SuperChat（默认开）");
                                    ui.switch(&mut d.recorder_danmaku_guard, "舰长/提督/总督（默认开）");
                                    ui.switch(&mut d.recorder_danmaku_room_change, "房间标题/分区变化（默认开）");
                                    ui.switch(&mut d.recorder_danmaku_server_timestamp, "服务器时间戳（默认开）");
                                    ui.switch(&mut d.recorder_danmaku_raw, "保留原始 JSON raw（默认关）");
                                });
                            });
                        });

                        if focus_danmaku { return; }
                        widgets::card(ui, |ui| {
                            widgets::section_header(ui, "录制内容与过滤", "");
                            let d = &mut app.settings.draft;
                            ui.column().w_fill().gap(8).children(|ui| {
                                ui.switch(&mut d.recorder_only_audio, "仅录制音频（FFmpeg / 内嵌录播姬）");
                                if d.recorder_only_audio
                                    && d.recorder_output_format != RecorderOutputFormat::Auto
                                {
                                    widgets::hint(ui, "仅录制音频只支持“自动（跟随源容器）”输出；请把输出容器改回自动，或关闭仅录制音频（保存前会校验）。");
                                }
                            });
                            recorder_field(ui, "禁止自动录制的标题关键词", |ui| {
                                ui.text_input(&mut d.recorder_title_keywords).w_fill().placeholder("例如：回放,录播,重播，或 /回放|录播/i");
                            });
                        });
                        widgets::card(ui, |ui| {
                            widgets::section_header(ui, "监控时段", "");
                            let d = &mut app.settings.draft;
                            ui.grid(240.0).w_fill().gap(12).children(|ui| {
                                recorder_field(ui, "录制监控时段开始（HH:MM，可空）", |ui| {
                                    ui.text_input(&mut d.recorder_handle_time_start).w_fill().placeholder("例如 06:00");
                                });
                                recorder_field(ui, "录制监控时段结束（HH:MM，可空）", |ui| {
                                    ui.text_input(&mut d.recorder_handle_time_end).w_fill().placeholder("例如 01:00，支持跨夜");
                                });
                            });
                            recorder_field(ui, "自定义 CDN Host（FFmpeg / mesio / 内嵌录播姬）", |ui| {
                                ui.text_input(&mut d.recorder_custom_host).w_fill().placeholder("例如：cn-jsyz-ct-03-32.bilivideo.com");
                            });
                        });
                        widgets::card(ui, |ui| {
                            widgets::section_header(ui, "录制通知", "");
                            let d = &mut app.settings.draft;
                            ui.column().w_fill().gap(8).children(|ui| {
                                ui.switch(&mut d.recorder_notify_start, "录制开始时通知");
                                ui.switch(&mut d.recorder_notify_end, "录制文件完成时通知");
                            });
                        });
                    } else {
                        widgets::card(ui, |ui| {
                            let d = &mut app.settings.draft;
                            recorder_field(ui, "画质", |ui| {
                                ui.select(&mut d.recorder_quality, &[
                                    (25000_u32, "原画真彩（25000）"), (10000, "原画（10000）"), (30000, "杜比（30000）"),
                                    (20000, "4K（20000）"), (15000, "2K（15000）"), (400, "蓝光（400）"),
                                    (250, "超清（250）"), (150, "高清（150）"), (80, "流畅（80）"),
                                ]).w(280);
                            });
                            recorder_field(ui, "流格式", |ui| {
                                ui.select(&mut d.recorder_stream_format, &RecorderStreamFormat::ALL).w(280);
                            });
                            recorder_field(ui, "流编码", |ui| {
                                ui.select(&mut d.recorder_stream_codec, &RecorderStreamCodec::ALL).w(280);
                            });
                            recorder_field(ui, "自定义Host", |ui| {
                                ui.text_input(&mut d.recorder_custom_host).w(280).placeholder("例如：cn-jsyz-ct-03-32.bilivideo.com");
                            });
                            recorder_field(ui, "录制检查间隔", |ui| {
                                let global = d.monitor_interval_secs;
                                inherit_stepper(ui, &mut d.bili_monitor_interval_secs, global, 5, 3600, 1, "秒");
                            });
                            recorder_field(ui, "并发数", |ui| {
                                let global = d.recorder_max_concurrent as u64;
                                let mut v = d.bili_recorder_max_concurrent as u64;
                                inherit_stepper(ui, &mut v, global, 1, 16, 1, "");
                                d.bili_recorder_max_concurrent = v as u32;
                            });
                            recorder_field(ui, "等待时间", |ui| {
                                let global = d.recorder_wait_ms;
                                inherit_stepper(ui, &mut d.bili_recorder_wait_ms, global, 1, 10000, 100, "毫秒");
                            });
                            ui.separator();
                            recorder_account_field(app, ui);
                        });
                    }

                });
            }
            SettingsTab::Tools => {
                widgets::card(ui, |ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let tools = &app.snapshot.tools;
                        let available = tools.tools.iter().filter(|t| t.available).count();
                        ui.column().w_fill().gap(2).children(|ui| {
                            ui.heading("工具与引擎");
                            ui.text(format!("{available} / {} 个引擎可启动 · 当前探测时间 {}", tools.tools.len(), tools.probed_at.map(widgets::full_time).unwrap_or_else(|| "未探测".into()))).text_sm().muted();
                        });
                        if ui.button(if probe_pending { "探测中…" } else { "重新探测" }).icon(IconName::Refresh).outline().disabled(probe_pending).clicked() {
                            probe = true;
                        }
                    });
                    if !app.snapshot.tools.ffmpeg_encoders.is_empty() {
                        ui.text(format!("FFmpeg 已探测编码器/滤镜：{}", app.snapshot.tools.ffmpeg_encoders.join(" · "))).text_sm().muted().w_fill();
                    }
                });
                let tool_keys = [
                    ("ffmpeg", "FFmpeg", "settings.ffmpeg", "转码、压制、音频、切片、合并、转封装"),
                    ("ffprobe", "FFprobe", "settings.ffprobe", "读取时长、编码、分辨率等媒体信息"),
                    ("danmaku", "DanmakuFactory", "settings.danmaku", "XML 弹幕转 ASS 与压制前转换"),
                    ("mesio", "mesio CLI", "settings.mesio", "直播 FLV 录制（实验性引擎）与 FLV 修复；需配置 mesio 0.9.x 可执行文件"),
                    ("bililive_engine", "内嵌录播姬引擎", "settings.bililive_engine", "直播 FLV 录制与 FLV 修复（进程内嵌）；NativeAOT 或 hostfxr + 随附运行时，路径只读"),
                    ("biliup", "biliup CLI", "settings.biliup", "B 站账户登录、上传、下载"),
                ];
                for (key, label, dialog_key, purpose) in tool_keys {
                    let info = app.snapshot.tools.get(key).cloned().unwrap_or_default();
                    let embedded = key == "bililive_engine";
                    widgets::card(ui, |ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(label).font_medium();
                            widgets::badge(ui, if info.available { "可用" } else { "缺失" }, if info.available { widgets::Tone::Success } else { widgets::Tone::Warning });
                            if !info.version.is_empty() {
                                ui.text(info.version.clone()).text_sm().muted().truncate();
                            }
                            ui.spacer();
                            ui.text(purpose).text_sm().muted();
                        });
                        if embedded {
                            // The embedded engine directory is resolved by
                            // packaging/dev tooling (or the CI/dev env override),
                            // not edited here: show the actual resolution
                            // read-only instead of a file-replacement picker.
                            if info.available {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text(format!("布局：{}", info.version.trim_end_matches(" 布局"))).text_sm().muted();
                                    ui.text(format!("当前使用：{}", info.path)).text_sm().mono().muted().w_fill().truncate();
                                });
                                if !info.detail.is_empty() {
                                    widgets::hint(ui, format!("来源：{}（由应用打包或开发/CI 环境解析，不在此处替换文件）", info.detail));
                                }
                            } else {
                                widgets::inline_error(ui, &format!("{}：{}", label, info.detail));
                            }
                            widgets::hint(ui, "内嵌引擎随应用分发，或由开发/CI 环境变量 BILILIVELOOM_NATIVE_ENGINE_DIR 指定；这里只显示解析结果。");
                        } else {
                            let draft_path = match key {
                                "ffmpeg" => &mut app.settings.draft.ffmpeg_path,
                                "ffprobe" => &mut app.settings.draft.ffprobe_path,
                                "danmaku" => &mut app.settings.draft.danmaku_factory_path,
                                "mesio" => &mut app.settings.draft.mesio_path,
                                _ => &mut app.settings.draft.biliup_path,
                            };
                            widgets::path_picker(
                                ui,
                                draft_path,
                                "留空自动查找，或填写完整的 .exe 路径",
                                dialog_key,
                                FileDialog::open_file().title(format!("选择 {label}")).filter("可执行文件", &["exe"]),
                                "选择可执行文件",
                            );
                            if !info.available {
                                widgets::inline_error(ui, &format!("{}：{}", label, info.detail));
                            } else if !info.path.is_empty() {
                                ui.text(format!("当前使用：{}", info.path)).text_sm().mono().muted().w_fill().truncate();
                            }
                        }
                    });
                }
            }
            SettingsTab::Notifications => {
                notification_channels_card(app, ui, &mut test_notify);
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "旧版出站 WebHook（可选）", "");
                    ui.field("出站 WebHook URL（可选）").children(|ui| {
                        ui.text_input(&mut app.settings.draft.notify_webhook_url).w_fill().placeholder("https://example.com/hooks/blt");
                    });
                });
            }
            SettingsTab::Backup => {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "设置备份与恢复", "");
                    widgets::hint(ui, "新版备份不含通知渠道和登录凭据，导入时保留本机已保存的渠道。旧版备份可能包含密钥，请妥善保管。");
                    ui.flow().gap(8).children(|ui| {
                        if ui.button("导出设置备份…").icon(IconName::Download).outline().clicked() {
                            ui.show_file_dialog(
                                "settings.backup_export",
                                FileDialog::save_file().title("导出设置备份").file_name("bili-live-tools-settings.json").filter("JSON 备份", &["json"]),
                            );
                        }
                        if ui.button("导入设置备份…").icon(IconName::Upload).outline().clicked() {
                            ui.show_file_dialog(
                                "settings.backup_import",
                                FileDialog::open_file().title("导入设置备份").filter("JSON 备份", &["json"]),
                            );
                        }
                    });
                    if !app.settings.backup_message.is_empty() {
                        ui.alert(app.settings.backup_message.clone()).title("备份状态").success();
                    }
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "本机数据", "");
                    if ui.button("复制脱敏环境诊断").icon(IconName::Copy).outline().small().clicked() {
                        ui.copy_text(environment_diagnostics(&app.snapshot));
                    }
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(app.snapshot.data_dir.clone()).text_sm().mono().w_fill();
                        if ui.button("打开数据目录").icon(IconName::FolderOpen).outline().small().clicked() {
                            let _ = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&app.snapshot.data_dir));
                        }
                        if ui.button("复制路径").icon(IconName::Copy).ghost().small().clicked() {
                            ui.copy_text(app.snapshot.data_dir.clone());
                        }
                    });
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "恢复草稿", "");
                    ui.row().gap(8).children(|ui| {
                        if ui.button("从已保存设置重新载入").icon(IconName::RotateCcw).outline().disabled(!dirty).clicked() {
                            reset = true;
                        }
                        if ui.button("去二进制文件检查工具").icon(IconName::Wrench).ghost().clicked() {
                            app.settings.tab = SettingsTab::Tools;
                        }
                        if ui.button("查看自动化规则").icon(IconName::Zap).ghost().clicked() {
                            nav = Some((Page::Automation, None));
                        }
                    });
                });
            }
        }
            });
        });

        let validation = bililiveloom_core::validate_settings(&app.settings.draft);
        if let Err(err) = &validation {
            ui.alert(err.clone()).title("当前草稿还不能保存").warning();
        } else if dirty {
        }
    });

    if reset {
        app.settings.load(&app.snapshot.settings);
        app.async_rt.toast("已放弃未保存的修改", "", ToastTone::Info);
    }
    if probe {
        app.async_rt.spawn(app.backend.clone(), "settings.probe", false, Some("工具探测完成"), |b| {
            b.refresh_tools();
            Ok(Payload::None)
        });
    }
    if test_notify {
        let legacy = app.settings.draft.notify_webhook_url.clone();
        let channels = app.settings.draft.notification_channels.clone();
        app.async_rt.spawn(app.backend.clone(), "settings.notify_test", false, None, move |b| {
            b.test_notifications(&legacy, &channels).map(|count| Payload::Text(count.to_string()))
        });
    }
    if save {
        match app.backend.save_settings(app.settings.draft.clone()) {
            Ok(()) => {
                app.settings.backup_message.clear();
                if app.settings.autostart_enabled {
                    // The silent switch is persisted in Settings; keep the
                    // HKCU Run command in sync after save/import too.
                    if let Err(err) = bililiveloom_core::autostart::set_enabled_with_silent(true, app.settings.draft.autostart_silent) {
                        app.async_rt.toast("自启动参数更新失败", err, ToastTone::Warning);
                    }
                }
                app.async_rt.toast("设置已保存并应用", "", ToastTone::Success);
            }
            Err(err) => app.async_rt.toast("保存设置失败", err, ToastTone::Danger),
        }
    }
    if let Some((page, tab)) = nav {
        if let Some(tab) = tab {
            if page == Page::Settings {
                app.settings.tab = tab;
            }
        }
        app.navigate(page);
    }
}

fn display_host(url: &str) -> String {
    let trimmed = url.trim();
    match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{host}")
        }
        None => String::new(),
    }
}

/// Global live-recording account picker (B站 subtab of 直播录制). The same
/// selector is per-room in the room config sheet; this value is what rooms
/// without an override inherit.
fn recorder_account_field(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    // Normalize like the backend does so a whitespace-padded saved value
    // matches its option.
    let padded = app.settings.draft.recorder_danmaku_account_id.clone();
    let trimmed = padded.trim().to_string();
    if trimmed != padded {
        app.settings.draft.recorder_danmaku_account_id = trimmed;
    }
    let mut account_options: Vec<(String, String)> =
        vec![(String::new(), "匿名（默认）".to_string())];
    for account in app
        .snapshot
        .accounts
        .accounts
        .iter()
        .filter(|account| bililiveloom_core::danmaku_capture_account_eligible(account))
    {
        let uid = account.uid.map(|uid| format!(" · UID {uid}")).unwrap_or_default();
        account_options.push((account.id.clone(), format!("{}{}", account.display_name(), uid)));
    }
    let selected_account_id = app.settings.draft.recorder_danmaku_account_id.trim().to_string();
    let selected_unusable = !selected_account_id.is_empty()
        && !account_options.iter().any(|(id, _)| id == &selected_account_id);
    if selected_unusable {
        // Keep the explicit selection visible even after the account was
        // deleted/expired; never auto-switch.
        let label = app
            .snapshot
            .accounts
            .accounts
            .iter()
            .find(|account| account.id == selected_account_id)
            .map(|account| format!("{}（当前不可用）", account.display_name()))
            .unwrap_or_else(|| "已删除的账户".to_string());
        account_options.push((selected_account_id.clone(), label));
    }
    let d = &mut app.settings.draft;
    ui.column().w_fill().gap(8).children(|ui| {
        recorder_field(ui, "直播录制账户", |ui| {
            ui.select(&mut d.recorder_danmaku_account_id, &account_options).w(300);
        });
        if !d.recorder_danmaku {
            widgets::hint(ui, "全局“启用弹幕采集”当前关闭：此账户选择仅对在房间配置中单独开启“聊天（随录像保存弹幕）”的直播间生效。");
        }
        if selected_unusable {
            widgets::hint(ui, "当前选择的直播录制账户已不可用或已删除：下一次直播会话将改用匿名采集并标记为“已降级为匿名”，不会自动切换到其他账户；请重新选择或刷新账户。");
        }
        widgets::hint(ui, "直播录制账户是录制器使用的 B 站账号，仅用于采集弹幕。选择“匿名（默认）”时不读取任何登录 Cookie。选择某个账户即明确同意：仅用该 biliup 命名账户的只读登录 Cookie 请求弹幕 token；Cookie 只在直播会话开始时读入内存，不写入录制数据、设置、日志或快照，会话结束即释放。");
        widgets::hint(ui, "账户与上传账户（biliup 的默认账户 / “biliup_account”）完全无关，不会读取或修改上传账户。所选账户未知、不可用、已删除或登录失效时，下一次直播会话直接以匿名采集启动并标记“已降级为匿名”，不会回退到其他账户；会话中修改或删除账户从下一次直播会话起生效，当前会话仍使用开始时读入的凭据直到结束。可在房间配置中按房间覆盖（继承/匿名/指定账户）。");
        if account_options.len() == 1 {
            widgets::hint(ui, "还没有可用的 biliup 账户：请先到“账户”页面登录并刷新，再回到这里选择；现在保持匿名采集即可。");
        }
    });
}

fn channel_summary(channel: &NotificationChannel) -> String {
    match channel.kind {
        NotificationChannelKind::Webhook => format!("JSON POST → {}", display_host(&channel.url)),
        NotificationChannelKind::Telegram => format!("Chat ID {}", channel.target),
        NotificationChannelKind::ServerChan => "SendKey 已填写".into(),
        NotificationChannelKind::Ntfy => format!("{} · topic {}", display_host(&channel.url), channel.target),
        NotificationChannelKind::Wecom => format!("群机器人 → {}", display_host(&channel.url)),
        NotificationChannelKind::Dingtalk => format!("钉钉机器人 → {}{}", display_host(&channel.url), if channel.token.trim().is_empty() { "" } else { " · 已配置加签" }),
        NotificationChannelKind::Bark => format!("Bark → {}", if channel.url.trim().is_empty() { "https://api.day.app".into() } else { display_host(&channel.url) }),
        NotificationChannelKind::Email => format!("SMTP {} → {}", display_host(&channel.url), channel.target),
    }
}

fn notify_url_label(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Webhook => "Webhook 地址（必填）",
        NotificationChannelKind::Telegram => "API 地址（可留空使用官方地址）",
        NotificationChannelKind::ServerChan => "发送地址（可留空使用 Server 酱官方地址）",
        NotificationChannelKind::Ntfy => "服务器地址（必填）",
        NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk => "群机器人 Webhook 地址（必填）",
        NotificationChannelKind::Bark => "Bark 服务器地址（可留空使用官方地址）",
        NotificationChannelKind::Email => "SMTP 服务器（必填；smtps://隐式 TLS 或 smtp://STARTTLS）",
    }
}

fn notify_url_placeholder(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Webhook => "https://example.com/hooks/blt",
        NotificationChannelKind::Telegram => "留空使用官方 https://api.telegram.org",
        NotificationChannelKind::ServerChan => "留空使用官方地址；也可填写含 {token} 的自建地址",
        NotificationChannelKind::Ntfy => "https://ntfy.sh",
        NotificationChannelKind::Wecom => "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=…",
        NotificationChannelKind::Dingtalk => "https://oapi.dingtalk.com/robot/send?access_token=…",
        NotificationChannelKind::Bark => "留空使用官方 https://api.day.app",
        NotificationChannelKind::Email => "smtps://smtp.qq.com:465 或 smtp://smtp.example.com:587",
    }
}

fn notify_token_label(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Webhook => "密钥 / Token（通常不需要）",
        NotificationChannelKind::Telegram => "Bot Token（必填）",
        NotificationChannelKind::ServerChan => "SendKey（必填）",
        NotificationChannelKind::Ntfy => "访问 Token（可留空）",
        NotificationChannelKind::Wecom => "密钥 / Token（不需要，key 在地址里）",
        NotificationChannelKind::Dingtalk => "加签密钥（可选，SEC…；白名单机器人留空）",
        NotificationChannelKind::Bark => "设备 key（必填）",
        NotificationChannelKind::Email => "SMTP 密码 / 授权码（必填）",
    }
}

fn notify_token_placeholder(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Telegram => "例如：123456:ABC-DEF…",
        NotificationChannelKind::ServerChan => "例如：SCTxxxxx…",
        NotificationChannelKind::Ntfy => "可留空；需要鉴权时填写",
        NotificationChannelKind::Bark => "例如：AbCdEf123456",
        NotificationChannelKind::Dingtalk => "可选：SECxxxx…；仅“加签”安全设置机器人填写",
        NotificationChannelKind::Email => "QQ/163 邮箱通常填写授权码，而非登录密码",
        _ => "",
    }
}

fn notify_target_label(kind: NotificationChannelKind) -> &'static str {
    match kind {
        NotificationChannelKind::Telegram => "Chat ID（必填）",
        NotificationChannelKind::Ntfy => "Topic（必填）",
        NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk => "提醒成员手机号（可选，逗号分隔）",
        NotificationChannelKind::Email => "收件邮箱（必填，多个用逗号分隔，最多 16 个）",
        _ => "目标 / Chat ID / Topic",
    }
}

fn show_focused_setting(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let field = app.settings_search.as_str();
    let tab = app.settings.tab;
    let found = matches!((field, tab),
        ("任务通知标题模板", SettingsTab::Notifications)
        | ("并发任务数", SettingsTab::Performance)
        | ("启用弹幕采集", SettingsTab::Recorder)
        | ("复制脱敏环境诊断", SettingsTab::Backup));
    if !found { return; }
    widgets::card(ui, |ui| {
        widgets::section_header(ui, field, "");
        match tab {
            SettingsTab::Notifications => {
                ui.text_input(&mut app.settings.draft.notify_task_title_template).w_fill()
                    .placeholder("留空使用任务结果").max_length(100);
            }
            SettingsTab::Performance => {
                ui.number_input(&mut app.settings.draft.max_concurrent, 1_usize..=16).w(160);
            }
            SettingsTab::Recorder => {
                ui.switch(&mut app.settings.draft.recorder_danmaku, "随录制会话采集弹幕");
            }
            SettingsTab::Backup => {
                if ui.button("复制诊断").outline().clicked() {
                    ui.copy_text(environment_diagnostics(&app.snapshot));
                }
            }
            _ => {}
        }
    });
}

fn environment_diagnostics(snapshot: &AppSnapshot) -> String {
    let tools = snapshot.tools.tools.iter().map(|tool| {
        serde_json::json!({"key": tool.key, "available": tool.available})
    }).collect::<Vec<_>>();
    serde_json::json!({
        "schema": "bililiveloom/environment",
        "version": env!("CARGO_PKG_VERSION"),
        "platform": std::env::consts::OS,
        "architecture": std::env::consts::ARCH,
        "tools": tools,
        "encoders_detected": snapshot.tools.ffmpeg_encoders.len(),
        "tasks": {
            "queued": snapshot.stats.queued,
            "running": snapshot.stats.running,
            "failed": snapshot.stats.failed,
        },
        "recorder_running": snapshot.recorder.running
    }).to_string()
}

fn notification_channels_card(app: &mut DesktopApp, ui: &mut Ui<'_>, test_notify: &mut bool) {
    let pending = app.async_rt.is_pending("settings.notify_test");
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "通知渠道", "");
        ui.switch(&mut app.settings.draft.notify_task_finished, "任务结束时发送通知（写入收件箱 + 启用渠道）");
        if app.settings.draft.notify_task_finished {
            let draft = &mut app.settings.draft;
            ui.field("任务通知标题模板").children(|ui| {
                ui.text_input(&mut draft.notify_task_title_template).w_fill()
                    .placeholder("留空使用任务结果").max_length(100);
            });
            ui.field("任务通知正文模板").children(|ui| {
                ui.textarea(&mut draft.notify_task_body_template).w_fill().multiline(2)
                    .placeholder("留空使用任务标题与错误摘要");
            });
            let vars = bililiveloom_core::notifications::TASK_TEMPLATE_VARIABLES;
            widgets::hint(ui, format!("可用变量 {}", vars.join("  ")));
            if !draft.notify_task_title_template.is_empty() || !draft.notify_task_body_template.is_empty() {
                let values = ["任务完成", "直播回放", "转码", "示例任务", ""];
                let render = bililiveloom_core::notifications::render_task_template;
                ui.text(render(&draft.notify_task_title_template, values)).text_sm().muted();
                ui.text(render(&draft.notify_task_body_template, values)).text_sm().muted();
            }
        }
        if app.settings.draft.notify_task_finished {
            ui.flow().w_fill().gap(16).items_center().children(|ui| {
                ui.text("发送哪些结果").text_sm().muted();
                ui.switch(&mut app.settings.draft.notify_task_success, "成功");
                ui.switch(&mut app.settings.draft.notify_task_failure, "失败");
                ui.switch(&mut app.settings.draft.notify_task_cancelled, "取消");
            });
            let any_result = app.settings.draft.notify_task_success || app.settings.draft.notify_task_failure || app.settings.draft.notify_task_cancelled;
            let kind_count = app.settings.draft.notify_task_kinds.len();
            if kind_count == 0 {
            } else if !any_result {
            } else {
            }
        } else {
        }
        ui.flow().w_fill().gap(16).items_center().children(|ui| {
            ui.switch(&mut app.settings.draft.notify_live_start, "检测到直播间开播时发送通知（需应用保持运行）");
            ui.switch(&mut app.settings.draft.notify_subscription_new, "订阅发现新稿时发送通知");
        });
        if app.settings.draft.notification_channels.is_empty() {
        } else {
            let mut remove: Option<usize> = None;
            for (i, channel) in app.settings.draft.notification_channels.iter_mut().enumerate() {
                ui.container(Style::row().w_fill().gap(8).items_center().px(10).py(6).bg(ui.theme().muted).rounded(ui.theme().radius)).children(|ui| {
                    ui.column().w(136.0).items_start().children(|ui| {
                        widgets::badge(ui, channel.kind.label(), widgets::Tone::Accent);
                    });
                    ui.column().w_fill().gap(1).children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.text(&channel.name).font_medium().truncate();
                            if !channel.enabled {
                                widgets::badge(ui, "停用", widgets::Tone::Neutral);
                            }
                        });
                        ui.text(channel_summary(channel)).text_sm().muted().w_fill().truncate();
                    });
                    let mut enabled = channel.enabled;
                    if ui.switch(&mut enabled, "").aria_label(format!("启用通知渠道：{}", channel.name)).changed() {
                        channel.enabled = enabled;
                    }
                    if ui.button("移除渠道").icon(IconName::Trash).ghost().small().aria_label(format!("移除通知渠道：{}", channel.name)).clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                app.settings.draft.notification_channels.remove(i);
            }
        }
        ui.separator();
        let name_placeholder = if app.settings.notify_new_kind == NotificationChannelKind::Email { "例如：邮件告警" } else { "例如：主力 Telegram" };
        ui.grid(240.0).w_fill().gap(10).children(|ui| {
            ui.field("渠道类型").children(|ui| {
                if ui.select(&mut app.settings.notify_new_kind, &NotificationChannelKind::ALL).w_fill().changed() {
                    // URL, tokens and recipient IDs belong to the previous kind.
                    // Never carry an old Bot Token into an SMTP password or an
                    // old Chat ID into email recipients.
                    app.settings.notify_new_url.clear();
                    app.settings.notify_new_token.clear();
                    app.settings.notify_new_target.clear();
                    app.settings.notify_new_username.clear();
                }
            });
            ui.field("显示名称（必填）").children(|ui| {
                ui.text_input(&mut app.settings.notify_new_name).w_fill().placeholder(name_placeholder);
            });
        });
        let kind = app.settings.notify_new_kind;
        let uses_token = matches!(kind, NotificationChannelKind::Telegram | NotificationChannelKind::ServerChan | NotificationChannelKind::Ntfy | NotificationChannelKind::Bark | NotificationChannelKind::Dingtalk | NotificationChannelKind::Email);
        let uses_target = matches!(kind, NotificationChannelKind::Telegram | NotificationChannelKind::Ntfy | NotificationChannelKind::Email | NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk);
        if !uses_token {
            app.settings.notify_new_token.clear();
        }
        if !uses_target {
            app.settings.notify_new_target.clear();
        }
        if kind != NotificationChannelKind::Email {
            app.settings.notify_new_username.clear();
        }
        ui.field(notify_url_label(kind)).children(|ui| {
            ui.text_input(&mut app.settings.notify_new_url).w_fill().placeholder(notify_url_placeholder(kind));
        });
        if kind == NotificationChannelKind::Email {
            ui.field("发件邮箱 / SMTP 用户名（必填，需为邮箱地址并作为 From）").children(|ui| {
                ui.text_input(&mut app.settings.notify_new_username).w_fill().placeholder("例如：alerts@example.com");
            });
        }
        if uses_token || uses_target {
            ui.grid(240.0).w_fill().gap(10).children(|ui| {
                if uses_token {
                    ui.field(notify_token_label(kind)).children(|ui| {
                        ui.text_input(&mut app.settings.notify_new_token).password().w_fill().placeholder(notify_token_placeholder(kind));
                    });
                }
                if uses_target {
                    ui.field(notify_target_label(kind)).children(|ui| {
                    ui.text_input(&mut app.settings.notify_new_target).w_fill().placeholder(if matches!(kind, NotificationChannelKind::Wecom | NotificationChannelKind::Dingtalk) { "例如 13800000000,13900000000" } else if kind == NotificationChannelKind::Telegram { "例如：123456789" } else if kind == NotificationChannelKind::Email { "例如：you@example.com, friend@example.com" } else { "例如：blt-alerts" });
                    });
                }
            });
        }
        let mut candidate = NotificationChannel::create(
            app.settings.notify_new_kind,
            &app.settings.notify_new_name,
            &app.settings.notify_new_url,
            &app.settings.notify_new_token,
            &app.settings.notify_new_target,
        );
        candidate.username = if kind == NotificationChannelKind::Email { app.settings.notify_new_username.trim().to_string() } else { String::new() };
        let candidate_validation = candidate.validate().and_then(|_| {
            if app.settings.draft.notification_channels.iter().any(|c| c.name.trim().eq_ignore_ascii_case(candidate.name.trim())) {
                Err("已有同名通知渠道，请换一个名称（用于区分读屏和错误信息）".to_string())
            } else {
                Ok(())
            }
        });
        if let Err(err) = &candidate_validation {
            widgets::hint(ui, &format!("填写完整后可添加到草稿：{err}"));
        }
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if ui.button("添加通知渠道").icon(IconName::Plus).outline().disabled(candidate_validation.is_err()).clicked() {
                let added_name = app.settings.notify_new_name.trim().to_string();
                app.settings.draft.notification_channels.push(candidate);
                app.settings.notify_new_name.clear();
                app.settings.notify_new_url.clear();
                app.settings.notify_new_token.clear();
                app.settings.notify_new_target.clear();
                app.settings.notify_new_username.clear();
                app.async_rt.toast("已加入通知渠道草稿", format!("{added_name} · 请点击右上角“保存并应用”"), ToastTone::Info);
            }
            if ui.button(if pending { "发送中…" } else { "发送测试通知" }).icon(IconName::Send).outline().disabled(pending).clicked() {
                *test_notify = true;
            }
            ui.text("发送测试会给当前草稿里所有启用渠道和已填写的旧版 WebHook 各发一条；不要求先保存。").text_sm().muted().w_fill().truncate();
        });
        ui.column().w_fill().gap(6).children(|ui| {
            let selected_kinds = app.settings.draft.notify_task_kinds.len();
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text(format!("任务结束通知包含哪些任务类型（已选 {selected_kinds}/{}；只影响任务结束通知，不影响自动化规则）", TaskKind::ALL.len())).text_sm().muted().w_fill();
                if ui.button("全选").small().ghost().clicked() {
                    app.settings.draft.notify_task_kinds = TaskKind::ALL.to_vec();
                }
                if ui.button("清空").small().ghost().clicked() {
                    app.settings.draft.notify_task_kinds.clear();
                }
            });
            ui.flow().w_fill().gap(6).items_center().children(|ui| {
                for kind in TaskKind::ALL {
                    let on = app.settings.draft.notify_task_kinds.contains(&kind);
                    let button = ui.button(if on { format!("✓ {}", kind.label()) } else { kind.label().to_string() }).small();
                    let button = if on { button.primary() } else { button.outline() };
                    let button = button.aria_label(format!("任务类型：{}（{}）", kind.label(), if on { "已选" } else { "未选" }));
                    if button.clicked() {
                        let kinds = &mut app.settings.draft.notify_task_kinds;
                        if let Some(pos) = kinds.iter().position(|k| *k == kind) {
                            kinds.remove(pos);
                        } else {
                            kinds.push(kind);
                        }
                    }
                }
            });
            if app.settings.draft.notify_task_kinds.is_empty() {
            }
        });
    });
}

fn settings_nav_item(ui: &mut Ui<'_>, icon: IconName, label: &str, active: bool) -> bool {
    let t = ui.theme();
    let accent = t.accent;
    let style = Style::row()
        .w_fill()
        .px(12)
        .py(10)
        .gap(10)
        .items_center()
        .bg(if active { crate::theme::nav_active_bg(&t) } else { t.muted.alpha(0.0) })
        .rounded(t.radius);
    let (_, response) = ui
        .container(style)
        .hover(|s| s.bg(t.muted))
        .children_with_response(|ui| {
            ui.canvas(3.0, 20.0).paint(move |p| {
                if active {
                    p.rounded(cpui::Rect::new(0.0, 0.0, 3.0, 20.0), 1.5, accent);
                }
            });
            ui.icon(icon).size(18.0).text_color(if active { t.accent } else { t.muted_foreground });
            ui.text(label)
                .text_sm()
                .font_medium()
                .text_color(if active { t.foreground } else { t.muted_foreground });
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response.clicked()
}

/// Argus-style setting row: icon + label/description on the left, control on the right.
fn argus_row(
    ui: &mut Ui<'_>,
    icon: IconName,
    title: &str,
    description: &str,
    right: impl FnOnce(&mut Ui<'_>),
) {
    let t = ui.theme();
    ui.container(
        Style::row()
            .w_fill()
            .p(11)
            .gap(10)
            .items_center()
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(|ui| {
        ui.icon(icon).size(20.0).text_color(t.muted_foreground);
        ui.column().w_fill().gap(2).children(|ui| {
            ui.text(title).font_medium();
            if !description.is_empty() {
                ui.text(description).text_sm().muted();
            }
        });
        ui.spacer();
        ui.row().gap(8).items_center().children(right);
    });
}

/// Left-aligned field label with the control on the right, matching the
/// bililive-tools recorder configuration layout.
fn recorder_field(ui: &mut Ui<'_>, label: &str, f: impl FnOnce(&mut Ui<'_>)) {
    ui.row().w_fill().gap(12).items_center().children(|ui| {
        ui.text(label).text_sm().muted().w(150).truncate();
        f(ui);
    });
}

/// Optional per-B站 override: 0 means inherit from the global setting.
/// Renders an inherited label with -/+ steppers matching the reference design.
fn inherit_stepper(
    ui: &mut Ui<'_>,
    value: &mut u64,
    global: u64,
    min: u64,
    max: u64,
    step: u64,
    unit: &str,
) {
    let t = ui.theme();
    ui.row().gap(5).items_center().children(|ui| {
        ui.container(
            Style::row()
                .w(150.0)
                .h(30.0)
                .px(9.0)
                .items_center()
                .bg(crate::theme::inset_bg(&t))
                .border(1, t.border)
                .rounded(t.radius_sm),
        )
        .children(|ui| {
            if *value == 0 {
                ui.text("默认从全局继承").text_sm().muted();
            } else if unit.is_empty() {
                ui.text(value.to_string()).text_sm();
            } else {
                ui.text(format!("{} {}", value, unit)).text_sm();
            }
        });
        if ui.button("-").outline().small().clicked() {
            if *value == 0 {
                *value = global.max(min).min(max);
            } else if *value <= min {
                *value = 0;
            } else {
                *value = (*value - step).max(min);
            }
        }
        if ui.button("+").outline().small().clicked() {
            if *value == 0 {
                *value = global.max(min).min(max);
            } else {
                *value = (*value + step).min(max);
            }
        }
    });
}
