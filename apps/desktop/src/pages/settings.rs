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
        ui.tabs(&mut app.settings.tab, &SettingsTab::ALL);
        if dirty {
            widgets::hint(ui, "你有尚未保存的修改。切换页面不会丢失草稿；点击右上角“保存并应用”后写入配置并生效。");
        }

        match app.settings.tab {
            SettingsTab::General => {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "外观与性能", "主题在保存后应用；不影响排队与运行中的任务");
                    ui.grid(240.0).w_fill().gap(12).children(|ui| {
                        ui.field("外观").children(|ui| {
                            ui.select(&mut app.settings.draft.appearance, &AppearancePref::ALL).w_fill();
                        });
                        ui.field("最大并发任务数").children(|ui| {
                            ui.number_input(&mut app.settings.draft.max_concurrent, 1_usize..=16).w_fill();
                        });
                    });
                    widgets::hint(ui, "并发数只限制同时运行的任务；FFmpeg、biliup 等外部进程各自消耗 CPU/网络。直播状态检查间隔与录制引擎设置已移至“直播录制”页签。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "开机自动启动", "仅当前用户，免管理员权限；立即生效，不需要点击“保存并应用”");
                    let mut enabled = app.settings.autostart_enabled;
                    let mut silent = app.settings.draft.autostart_silent;
                    let changed_enabled = ui.switch(&mut enabled, "登录 Windows 后自动启动 BiliLiveLoom").changed();
                    let changed_silent = ui.switch(&mut silent, "静默自启：启动后只驻留系统托盘/后台，不显示主窗口").changed();
                    if changed_enabled || changed_silent {
                        app.settings.draft.autostart_silent = silent;
                        if enabled || changed_enabled {
                            match bililiveloom_core::autostart::set_enabled_with_silent(enabled, silent) {
                                Ok(()) => {
                                    app.settings.autostart_enabled = enabled;
                                    app.settings.autostart_notice = Some(if enabled {
                                        if silent { "已写入静默开机自启项（--silent）；下次登录 Windows 后台启动，不显示主窗口。点击“保存并应用”保存静默偏好。".into() }
                                        else { "已写入当前用户开机自启项；下次登录 Windows 正常显示主窗口。".into() }
                                    } else { "已移除开机自启项；静默偏好保留。".into() });
                                }
                                Err(err) => {
                                    app.settings.autostart_notice = Some(format!("操作失败：{err}"));
                                    app.settings.autostart_enabled = bililiveloom_core::autostart::enabled();
                                }
                            }
                        } else {
                            app.settings.autostart_notice = Some("静默自启偏好已更新；点击“保存并应用”持久化，开启开机自启动后生效。".into());
                        }
                    }
                    if let Some(notice) = app.settings.autostart_notice.clone() {
                        if notice.starts_with("操作失败") {
                            widgets::inline_error(ui, &notice);
                        } else {
                            widgets::hint(ui, &notice);
                        }
                    }
                    widgets::hint(ui, "只写当前用户 HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run 的 BiliLiveLoom 字符串值（exe 路径加引号；静默自启追加 --silent）；不安装服务/计划任务、不提权。登录启动后仍会按当前引擎设置自动启动 FFmpeg/录播姬 v2 与 WebHook；静默自启以隐藏窗口启动，只显示托盘图标，不闪现主窗口。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "窗口与后台运行", "关闭主窗口/最小化时是退出、留在任务栏还是隐藏到系统托盘；保存后生效");
                    ui.field("点击主窗口关闭按钮时").children(|ui| {
                        ui.select(&mut app.settings.draft.close_behavior, &bililiveloom_core::models::CloseBehavior::ALL).w_fill();
                    });
                    ui.field("点击最小化按钮时").children(|ui| {
                        ui.select(&mut app.settings.draft.minimize_behavior, &bililiveloom_core::models::MinimizeBehavior::ALL).w_fill();
                    });
                    widgets::hint(ui, "默认：关闭=直接退出，最小化=最小化到任务栏。“隐藏到系统托盘并后台运行”只隐藏主窗口，录制引擎、WebHook、通知与后台任务继续运行；托盘左键/双击或菜单“显示主窗口”恢复，托盘菜单“退出”才真正退出。任何真正退出都会先取消任务、优雅停止录制器与子进程，并在进程级 Job Object 关闭时兜底清理。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "工作目录", "路径可以是绝对路径；保存时自动创建不存在的目录");
                    ui.field("成片 / 媒体工具输出目录").children(|ui| {
                        widgets::path_picker(
                            ui,
                            &mut app.settings.draft.output_dir,
                            "选择默认输出目录",
                            "settings.output_dir",
                            FileDialog::open_folder().title("选择默认输出目录"),
                            "选择输出目录",
                        );
                    });
                    ui.field("录制工作目录（录播姬 workspace 与录制文件）").children(|ui| {
                        widgets::path_picker(
                            ui,
                            &mut app.settings.draft.records_dir,
                            "选择录制工作目录",
                            "settings.records_dir",
                            FileDialog::open_folder().title("选择录制工作目录"),
                            "选择录制目录",
                        );
                    });
                    widgets::hint(ui, "两个录制引擎共用此录制根目录：FFmpeg 在这里按命名规则创建子目录与文件；录播姬 v2 的 config.json、监听与录制文件也在这里。若旧版本留下 v3 配置，首次启动会备份为 config.v3-backup-*.json 后建立 v2 工作区，不删除已有录制文件。");
                    ui.field("下载保存目录").children(|ui| {
                        widgets::path_picker(
                            ui,
                            &mut app.settings.draft.downloads_dir,
                            "选择下载保存目录",
                            "settings.downloads_dir",
                            FileDialog::open_folder().title("选择下载目录"),
                            "选择下载目录",
                        );
                    });
                });
            }
            SettingsTab::Recorder => {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "录制引擎", "录制器使用 FFmpeg 或录播姬 v2；选定即自动运行，应用启动/保存设置后启动所选引擎，无需全局“启动”开关");
                    ui.select(&mut app.settings.draft.recorder_engine, &RecorderEngine::ALL).w_fill();
                    let engine = app.settings.draft.recorder_engine;
                    widgets::hint(ui, match engine {
                        RecorderEngine::Bililive => "录播姬 v2（BililiveRecorder CLI）：应用启动整个 v2 工具目录并连接其本机 GraphQL/HTTP 接口；统一录制参数启动时写入 v2 全局配置，WebHook 追加到 v2 的 webHookUrls，不覆盖其它工具端点。旧版 v3 brec 已移除，首次启动会备份旧 v3 工作区配置。",
                        RecorderEngine::Ffmpeg => "FFmpeg 内置引擎：后台按检查间隔查询直播间，开播且“自动录制”开启时复制码流录制；开始/结束事件进入 WebHook 与自动化规则。HLS 重连、分段和标题过滤由本应用管理。",
                    });
                    widgets::hint(ui, "下方“统一录制参数”对两引擎同时生效（由各引擎能力映射）；标有引擎说明的选项仅对应引擎实际执行，不会把未实现能力伪装为生效。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "统一录制参数 · 基础", "保存后若录制引擎在运行，会自动重启并应用；后台检查不依赖打开直播页");
                    ui.field("录制保存目录（两引擎共用根目录）").children(|ui| {
                        widgets::path_picker(ui, &mut app.settings.draft.records_dir, "选择录制保存目录", "settings.recorder.records_dir", FileDialog::open_folder().title("选择录制保存目录"), "选择目录");
                    });
                    ui.field("文件命名规则").children(|ui| {
                        ui.text_input(&mut app.settings.draft.recorder_name_rule).w_fill().placeholder("{owner}/{year}-{month}-{date} {hour}-{min}-{sec}-{title}");
                    });
                    widgets::hint(ui, "两引擎共用单花括号占位符：{platform} {channelId} {remarks} {owner} {title} {year} {month} {date} {hour} {min} {sec} {ms}。FFmpeg 直接安全展开并创建子目录、替换非法字符；录播姬 v2 自动翻译为同义 Liquid 模板（含日期过滤器，自动补 .flv）。");
                    ui.grid(220.0).w_fill().gap(12).children(|ui| {
                        ui.field("直播状态检查间隔（秒）").children(|ui| { ui.number_input(&mut app.settings.draft.monitor_interval_secs, 5_u64..=3600).w_fill(); });
                        ui.field("最大并发录制数").children(|ui| { ui.number_input(&mut app.settings.draft.recorder_max_concurrent, 1_u32..=16).w_fill(); });
                        ui.field("开始录制前等待（毫秒）").children(|ui| { ui.number_input(&mut app.settings.draft.recorder_wait_ms, 0_u64..=10000).w_fill(); });
                        ui.field("画质（qn）").children(|ui| {
                            ui.select(&mut app.settings.draft.recorder_quality, &[
                                (25000_u32, "原画真彩（25000）"), (10000, "原画（10000）"), (30000, "杜比（30000）"),
                                (20000, "4K（20000）"), (15000, "2K（15000）"), (400, "蓝光（400）"),
                                (250, "超清（250）"), (150, "高清（150）"), (80, "流畅（80）"),
                            ]).w_fill();
                        });
                        ui.field("流格式偏好").children(|ui| { ui.select(&mut app.settings.draft.recorder_stream_format, &RecorderStreamFormat::ALL).w_fill(); });
                        ui.field("流编码偏好").children(|ui| { ui.select(&mut app.settings.draft.recorder_stream_codec, &RecorderStreamCodec::ALL).w_fill(); });
                    });
                    widgets::hint(ui, "检查间隔、画质与编码偏好同时用于 FFmpeg 取流和录播姬 v2 的 timingCheckInterval / recordingQuality；流格式偏好由 FFmpeg 执行（录播姬 v2 自行选择格式）。最大并发与开始前等待由 FFmpeg 后台调度执行。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "统一录制参数 · 分段、封面与重试", "分段同时支持按时长和标题变更；保存后引擎重启时生效");
                    ui.grid(220.0).w_fill().gap(12).children(|ui| {
                        ui.field("分段时长（分钟，0 为关闭）").children(|ui| { ui.number_input(&mut app.settings.draft.recorder_segment_minutes, 0_u32..=1440).w_fill(); });
                        ui.field("流匹配重试次数").children(|ui| { ui.number_input(&mut app.settings.draft.recorder_quality_retry, 0_u32..=10).w_fill(); });
                        ui.field("录制监控时段开始（HH:MM，可空）").children(|ui| { ui.text_input(&mut app.settings.draft.recorder_handle_time_start).w_fill().placeholder("例如 06:00"); });
                        ui.field("录制监控时段结束（HH:MM，可空）").children(|ui| { ui.text_input(&mut app.settings.draft.recorder_handle_time_end).w_fill().placeholder("例如 01:00，支持跨夜"); });
                    });
                    ui.row().w_fill().gap(22).children(|ui| {
                        ui.switch(&mut app.settings.draft.recorder_segment_on_title_change, "标题变更时分段");
                        ui.switch(&mut app.settings.draft.recorder_save_cover, "保存直播封面");
                        ui.switch(&mut app.settings.draft.recorder_convert_to_mp4, "录制完成后转封装 MP4（尽力而为）");
                        ui.switch(&mut app.settings.draft.recorder_record_retry_immediately, "录制结束后立即重试（FFmpeg）");
                    });
                    widgets::hint(ui, "分段：FFmpeg 到时/标题变化时优雅关闭当前段并自动开启新段；录播姬 v2 写入 CuttingMode/CuttingByTitle。封面：两引擎均请求保存。流匹配重试次数与“立即重试”由 FFmpeg 执行（FFmpeg 进程自然退出后直播仍在线时立刻重试一次，15秒退避）；v2 使用自身重连策略。转封装 MP4 仅对录制器 FileClosed 事件生效（FFmpeg 复制封装，不重新编码，不改名删除原文件）。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "统一录制参数 · 弹幕与内容过滤", "弹幕开关由录播姬 v2 执行；FFmpeg 引擎当前不录弹幕/礼物统计，界面不隐藏此边界");
                    ui.row().w_fill().gap(18).children(|ui| {
                        ui.switch(&mut app.settings.draft.recorder_danmaku, "弹幕录制");
                        ui.switch(&mut app.settings.draft.recorder_danmaku_raw, "保存原始弹幕");
                        ui.switch(&mut app.settings.draft.recorder_danmaku_superchat, "保存高能弹幕（SC）");
                        ui.switch(&mut app.settings.draft.recorder_danmaku_gift, "保存礼物弹幕");
                        ui.switch(&mut app.settings.draft.recorder_danmaku_guard, "保存上舰弹幕");
                    });
                    ui.row().w_fill().gap(18).children(|ui| {
                        ui.switch(&mut app.settings.draft.recorder_use_server_timestamp, "服务端时间戳（预留，尚未生效）");
                        ui.switch(&mut app.settings.draft.recorder_danmaku_stats, "弹幕统计入库（预留，尚未生效）");
                        ui.switch(&mut app.settings.draft.recorder_only_audio, "仅录制音频（FFmpeg）");
                    });
                    ui.field("禁止自动录制的标题关键词（逗号分隔，或 /回放|录播/i）").children(|ui| {
                        ui.text_input(&mut app.settings.draft.recorder_title_keywords).w_fill().placeholder("例如：回放,录播,重播");
                    });
                    ui.field("自定义 CDN Host（仅 FFmpeg）").children(|ui| {
                        ui.text_input(&mut app.settings.draft.recorder_custom_host).w_fill().placeholder("例如：cn-jsyz-ct-03-32.bilivideo.com");
                    });
                    widgets::hint(ui, "标题关键词在 FFmpeg 自动开播时直接匹配；录播姬 v2 写入 TitleFilterPatterns 正则（逗号关键词转字面量、/…/ 保留内部模式）。弹幕录制、原始弹幕、礼物/SC/上舰仅录播姬 v2 写入并执行；服务端时间戳与弹幕统计入库目前仅保存配置。仅音频和自定义 Host 仅 FFmpeg 生效；监控时段由 FFmpeg 自动开播时执行（时段外不启动，手动开始录制不受限）。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "引擎高级参数", "录播姬 v2 专用 FLV/记录参数及本地接口；FFmpeg 无需配置服务端口");
                    ui.grid(220.0).w_fill().gap(12).children(|ui| {
                        ui.field("录播姬 v2 本地接口端口（仅 127.0.0.1）").children(|ui| { ui.number_input(&mut app.settings.draft.recorder_api_port, 1024_u16..=65535).w_fill(); });
                        ui.field("录播姬 v2 记录模式").children(|ui| {
                            ui.select(&mut app.settings.draft.recorder_record_mode, &[("standard".to_string(), "标准（自动修复 FLV）"), ("raw".to_string(), "原始数据")]).w_fill();
                        });
                    });
                    ui.row().w_fill().gap(18).children(|ui| {
                        ui.switch(&mut app.settings.draft.recorder_flv_split_on_script_tag, "遇到 Script Tag 时修复 FLV");
                        ui.switch(&mut app.settings.draft.recorder_flv_disable_split_annex_b, "禁用 H.264 Annex B 分段修复");
                        ui.switch(&mut app.settings.draft.recorder_flv_write_metadata, "写入 FLV 元数据");
                    });
                    ui.row().w_fill().gap(18).children(|ui| {
                        ui.switch(&mut app.settings.draft.recorder_notify_start, "录制开始时通知（收件箱/通知渠道）");
                        ui.switch(&mut app.settings.draft.recorder_notify_end, "录制文件完成时通知（收件箱/通知渠道）");
                    });
                    widgets::hint(ui, "录制通知由录制器事件驱动：FFmpeg 内部事件和录播姬 v2 WebHook（规范/旧别名路径）的录制开始 SessionStarted 与文件完成 FileClosed 都可写收件箱并异步发送已配置的通知渠道；失败会写入“录制通知未送达”警告，不阻塞录制。");
                    widgets::hint(ui, "引擎只运行录播姬 v2 CLI（BililiveRecorder.Cli.exe，.NET）；v3 brec 已彻底移除。应用把统一参数、房间列表（本地镜像 v2-rooms.json）与 WebHook 地址同步到 v2；若 v2 自身 config.json 写入被文件权限阻止，下次启动会依据镜像重建。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "WebHook", "本地接收器只绑定 127.0.0.1；保存后自动随引擎重启");
                    ui.grid(240.0).w_fill().gap(12).children(|ui| {
                        ui.field("WebHook 接收端口").children(|ui| {
                            ui.number_input(&mut app.settings.draft.webhook_port, 1024_u16..=65535).w_fill();
                        });
                        ui.field("WebHook 黑名单（直播间号，逗号分隔；* 为全部）").children(|ui| {
                            ui.text_input(&mut app.settings.draft.webhook_blacklist).w_fill().placeholder("例如：123456,5440（* 忽略全部事件）");
                        });
                    });
                    ui.switch(&mut app.settings.draft.auto_start_webhook, "启用 WebHook 接收器（应用启动时自动开始监听；录播姬引擎会自动使用它）");
                    widgets::hint(ui, "黑名单命中时不写入事件账本、不触发自动化规则；留空接受全部直播间。改端口保存后，接收器会重启；录播姬引擎同时在运行时会重启并重新写入 WebHook 地址。");
                    ui.switch(&mut app.settings.draft.webhook_allow_external_files, "允许 custom / blrec WebHook 引用录制目录之外的绝对文件路径（高风险）");
                    widgets::hint(ui, "默认只允许录制工作目录内的文件。开启后，本机其它程序可借自动化规则对任意绝对路径文件执行转码/压制等操作；仅在使用 custom/blrec 且信任本机来源时开启。");
                    let base = format!("http://127.0.0.1:{}", app.settings.draft.webhook_port.max(1024));
                    for (label, path) in [
                        ("录播姬（规范路径）", "/webhook/bililiverecorder"),
                        ("blrec", "/webhook/blrec"),
                        ("custom（自定义 JSON）", "/webhook/custom"),
                    ] {
                        let address = format!("{base}{path}");
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text(format!("{label}：{address}")).text_sm().mono().w_fill().truncate();
                            if ui.button("复制").icon(IconName::Copy).ghost().small().clicked() {
                                ui.copy_text(&address);
                            }
                        });
                    }
                    widgets::hint(ui, "兼容旧路径：/webhook/biloliverecorder、/webhooks/bililiverecorder（以及 /webhook 通用入口）。FFmpeg 引擎的内部录制事件也走同一事件/规则管线。");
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
                    widgets::hint(ui, "路径留空时自动查找：程序旁的 tools 目录 → 本机 PATH。显式填写的路径不存在时不会静默改用别的引擎，方便发现配置错误。保存设置后引擎路径会重新探测。");
                    if !app.snapshot.tools.ffmpeg_encoders.is_empty() {
                        ui.text(format!("FFmpeg 已探测编码器/滤镜：{}", app.snapshot.tools.ffmpeg_encoders.join(" · "))).text_sm().muted().w_fill();
                    }
                });
                let tool_keys = [
                    ("ffmpeg", "FFmpeg", "settings.ffmpeg", "转码、压制、音频、切片、合并、修复重封装"),
                    ("ffprobe", "FFprobe", "settings.ffprobe", "读取时长、编码、分辨率等媒体信息"),
                    ("danmaku", "DanmakuFactory", "settings.danmaku", "XML 弹幕转 ASS 与压制前转换"),
                    ("recorder", "录播姬 v2 CLI（BililiveRecorder）", "settings.recorder", "直播录制（本地 GraphQL/HTTP）与 FLV 修复；必须是 v2 CLI，v3 brec 已移除"),
                    ("biliup", "biliup CLI", "settings.biliup", "B 站登录检查、上传、下载"),
                ];
                for (key, label, dialog_key, purpose) in tool_keys {
                    let info = app.snapshot.tools.get(key).cloned().unwrap_or_default();
                    let draft_path = match key {
                        "ffmpeg" => &mut app.settings.draft.ffmpeg_path,
                        "ffprobe" => &mut app.settings.draft.ffprobe_path,
                        "danmaku" => &mut app.settings.draft.danmaku_factory_path,
                        "recorder" => &mut app.settings.draft.recorder_path,
                        _ => &mut app.settings.draft.biliup_path,
                    };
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
                    });
                }
            }
            SettingsTab::Automation => {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "B 站录播订阅", "合集/系列有新投稿时自动下载；首次检查只建立基线");
                    ui.field("自动检查间隔（分钟）").children(|ui| {
                        ui.number_input(&mut app.settings.draft.subscription_check_minutes, 1_u64..=1440).w(240.0);
                    });
                    widgets::hint(ui, "应用运行期间会按这个间隔检查已启用的订阅；关闭页面不会停止。添加订阅、立即检查与移除在 发布中心 → 录播订阅。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "默认投稿参数", "作为发布中心与创作台新草稿的初始值，不会覆盖你正在编辑的内容");
                    ui.grid(230.0).w_fill().gap(12).children(|ui| {
                        ui.field("默认分区 tid").children(|ui| {
                            ui.number_input(&mut app.settings.draft.default_upload.tid, 1_u32..=99999).w_fill();
                        });
                        ui.field("默认投稿类型").children(|ui| {
                            ui.select(&mut app.settings.draft.default_upload.copyright, &[(1_u8, "自制"), (2_u8, "转载")]).w_fill();
                        });
                        ui.field("默认标签（逗号分隔）").children(|ui| {
                            ui.text_input(&mut app.settings.draft.default_upload.tags).w_fill();
                        });
                        ui.field("默认提交接口").children(|ui| {
                            let options: Vec<(String, &str)> = vec![("app".into(), "app · 客户端"), ("web".into(), "web · 网页端")];
                            ui.select(&mut app.settings.draft.default_upload.submit, &options).w_fill();
                        });
                    });
                    if app.settings.draft.default_upload.copyright == 2 {
                        ui.field("默认转载来源").children(|ui| {
                            ui.text_input(&mut app.settings.draft.default_upload.source).w_fill();
                        });
                    }
                    ui.field("默认 biliup 账号名（可选）").children(|ui| {
                        ui.text_input(&mut app.settings.draft.biliup_account).w_fill().placeholder("留空使用 biliup 默认账号");
                    });
                });
            }
            SettingsTab::Notifications => {
                notification_channels_card(app, ui, &mut test_notify);
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "旧版出站 WebHook（可选）", "兼容旧版的一个通用 JSON POST 地址；和上面的通知渠道一起启用，不替代任务结束通知开关");
                    ui.field("出站 WebHook URL（可选）").children(|ui| {
                        ui.text_input(&mut app.settings.draft.notify_webhook_url).w_fill().placeholder("https://example.com/hooks/blt");
                    });
                    widgets::hint(ui, "向这个地址 POST JSON：source、title、body、occurred_at。留空即可只使用上面的通知渠道。");
                });
            }
            SettingsTab::Backup => {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "设置备份与恢复", "导出不包含账号 Cookie、录制文件或 biliup 登录态");
                    widgets::hint(ui, "备份包含工具路径、工作目录、并发、端口、默认参数，以及通知渠道地址/Token（用于恢复），请妥善保管。导入只载入到草稿，确认后点击右上角“保存并应用”才会生效。");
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
                    widgets::section_header(ui, "本机数据", "应用不会上传这些文件，也不做遥测");
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(app.snapshot.data_dir.clone()).text_sm().mono().w_fill();
                        if ui.button("打开数据目录").icon(IconName::FolderOpen).outline().small().clicked() {
                            let _ = bililiveloom_core::fsutil::reveal_path(std::path::Path::new(&app.snapshot.data_dir));
                        }
                        if ui.button("复制路径").icon(IconName::Copy).ghost().small().clicked() {
                            ui.copy_text(app.snapshot.data_dir.clone());
                        }
                    });
                    widgets::hint(ui, "settings.json · tasks.json · presets.json · live.json · automation.json · inbox.json · subscriptions.json。损坏的 JSON 会保留一份带 corrupt 时间戳的副本，再用默认值启动。");
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "恢复草稿", "不删除任何文件、凭据或录制");
                    ui.row().gap(8).children(|ui| {
                        if ui.button("从已保存设置重新载入").icon(IconName::RotateCcw).outline().disabled(!dirty).clicked() {
                            reset = true;
                        }
                        if ui.button("去引擎设置检查工具").icon(IconName::Wrench).ghost().clicked() {
                            app.settings.tab = SettingsTab::Tools;
                        }
                        if ui.button("查看自动化规则").icon(IconName::Zap).ghost().clicked() {
                            nav = Some((Page::Automation, None));
                        }
                    });
                    widgets::hint(ui, "这里不会自动重置全部设置或删除文件；请按需修改字段，保存后生效。");
                });
            }
        }

        let validation = bililiveloom_core::validate_settings(&app.settings.draft);
        if let Err(err) = &validation {
            ui.alert(err.clone()).title("当前草稿还不能保存").warning();
        } else if dirty {
            widgets::hint(ui, "草稿校验通过。点击右上角“保存并应用”写入配置。");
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
        NotificationChannelKind::Email => "收件邮箱（必填，多个用逗号分隔，最多 16 个）",
        _ => "目标 / Chat ID / Topic",
    }
}

fn notification_channels_card(app: &mut DesktopApp, ui: &mut Ui<'_>, test_notify: &mut bool) {
    let pending = app.async_rt.is_pending("settings.notify_test");
    widgets::card(ui, |ui| {
        widgets::section_header(ui, "通知渠道", "配置通知目标；任务通知是否写入收件箱与外发由下方总开关和筛选决定");
        ui.switch(&mut app.settings.draft.notify_task_finished, "任务结束时发送通知（写入收件箱 + 启用渠道）");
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
                widgets::hint(ui, "已打开，但没有选择任何任务类型：任务结束不会写入收件箱，也不会外发。请在页面底部“任务结束通知包含哪些任务类型”中至少选择一项。");
            } else if !any_result {
                widgets::hint(ui, "已打开，但成功/失败/取消均未勾选：任务结束不会写入收件箱，也不会外发。");
            } else {
                widgets::hint(ui, "已打开：符合勾选结果与任务类型的任务会写入收件箱，并发送给下方启用渠道和旧版 WebHook URL（如已填写）；自动化规则的“通知”动作不受此开关影响。");
            }
        } else {
            widgets::hint(ui, "当前关闭：任务结束不会写入收件箱，也不会发送给任何渠道；自动化规则的“通知”动作仍独立写入收件箱并外发。");
        }
        ui.flow().w_fill().gap(16).items_center().children(|ui| {
            ui.switch(&mut app.settings.draft.notify_live_start, "检测到直播间开播时发送通知（需应用保持运行）");
            ui.switch(&mut app.settings.draft.notify_subscription_new, "订阅发现新稿时发送通知");
        });
        widgets::hint(ui, "开播提醒在概览/直播页刷新时检测，首次只作基线；新稿提醒仅在订阅检查真正把新稿加入下载队列后发送（首次基线不提醒）。两者均只发到启用渠道并写入收件箱。");
        if app.settings.draft.notification_channels.is_empty() {
            widgets::hint(ui, "还没有额外渠道。可以添加 Telegram、Server 酱、ntfy、企业微信、钉钉、Bark、邮件 SMTP 或通用 WebHook；旧版出站 WebHook 仍可单独使用。");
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
            widgets::hint(ui, "以上列表是设置草稿：取消开关或移除后需要点击右上角“保存并应用”才会生效。");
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
        let uses_target = matches!(kind, NotificationChannelKind::Telegram | NotificationChannelKind::Ntfy | NotificationChannelKind::Email);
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
            widgets::hint(ui, "smtps:// 使用隐式 TLS（默认 465）；smtp:// 使用 STARTTLS（默认 587），省略端口时采用默认；两者都会验证服务器证书。QQ/163 等邮箱通常需填写“授权码”而非登录密码，密码框内容会被掩码。");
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
                    ui.text_input(&mut app.settings.notify_new_target).w_fill().placeholder(if kind == NotificationChannelKind::Telegram { "例如：123456789" } else if kind == NotificationChannelKind::Email { "例如：you@example.com, friend@example.com" } else { "例如：blt-alerts" });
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
        widgets::hint(ui, "渠道地址与凭据（Token、SMTP 密码/授权码、发件邮箱与收件人）会明文保存在本机 settings.json，设置备份同样包含以便恢复；请勿分享备份或数据目录，导出任务诊断时会自动脱敏。");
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
                widgets::hint(ui, "当前没有选中任何任务类型：即使总开关打开，任务结束也不会写入收件箱或外发。");
            }
        });
    });
}
