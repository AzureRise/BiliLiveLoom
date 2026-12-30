use crate::app::DesktopApp;
use crate::pages;
use crate::widgets;
use bililiveloom_core::fsutil;
use cpui::{IconName, Style, Ui};

const CREDITS: [(&str, &str, &str); 8] = [
    ("BiliLive-Tools", "功能范围与交互语义的上游参照（GPL-3.0）", "https://github.com/renmu123/biliLive-tools"),
    ("CPUI", "Rust 原生 CPU 渲染界面框架（Apache-2.0）", "https://github.com/DEEIX-AI/cpui"),
    ("BililiveRecorder", "外部录播姬 WebHook 事件格式（v2/v3）兼容参照", "https://github.com/BililiveRecorder/BililiveRecorder"),
    ("DanmakuFactory", "XML 弹幕转 ASS 与样式排版", "https://github.com/hihkm/DanmakuFactory"),
    ("biliup-rs", "B 站账号、上传与下载的命令行引擎", "https://github.com/biliup/biliup-rs"),
    ("FFmpeg", "转码、压制、音频、切片、合并与重封装", "https://ffmpeg.org/"),
    ("biliAPI", "B 站接口行为的参考实现", "https://github.com/renmu123/biliAPI"),
    ("LiveAutoRecord", "直播录制工作台的产品参考", "https://github.com/WhiteMinds/LiveAutoRecord"),
];

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, &format!("BiliLiveLoom {}", env!("CARGO_PKG_VERSION")), app.page.subtitle(), |_ui| {});

        widgets::hero_card(ui, |ui| {
            ui.row().w_fill().gap(16).items_center().children(|ui| {
                widgets::brand_mark(ui, 52.0);
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.heading("Signal Deck · 本地播控台");
                    ui.text("从录制、弹幕压制到切片与发布，都放在同一张桌面完成；FFmpeg、DanmakuFactory 与 biliup 在后台工作，进度与结果会如实显示在这里。")
                        .muted().w_fill();
                });
                ui.badge("GPL-3.0-or-later").primary();
            });
        });

        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.container(Style::column().w_fill().gap(12)).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "可以交给它做的事", "");
                    for line in [
        "B 站直播录制：选择 FFmpeg、mesio 或内嵌录播姬 FLV 引擎自动运行，管理直播间与自动录制，接收外部录播姬、blrec、DDTV、oneLiveRec 的 WebHook；只有外部录播姬的事件映射为统一录制历史与文件（blrec / DDTV / oneLiveRec 仅进事件账本、订阅与自动化）。开启后随每个直播录制会话采集弹幕（默认匿名，可选 biliup 托管账户；聊天、礼物、SuperChat、舰长、房间变化与服务器时间戳可选），为每个被接受的有效视频分段生成同名 XML。",
                        "工作台：XML 弹幕转 ASS、FFmpeg 压制、仅视频转码、字幕偏移、区间裁剪，完成后可自动投稿。",
                        "画面预览：用同一套 DanmakuFactory / libass / FFmpeg 链路取一帧成片画面，不写最终输出。",
                        "媒体处理与工具：转码、音频提取、弹幕转换、高能进度 PNG、切片、合并、FLV 修复。",
                        "任务队列：持久化、并发调度、取消、重试、队列排序、日志与诊断导出。",
                        "工具：biliup 登录/预检/投稿，B 站视频/封面/字幕/分 P 下载，本地文件夹同步，视频订阅与 WebDAV 同步。",
                        "自动化：FileClosed 等事件驱动转码、弹幕压制、目录同步、投稿或通知；WebHook 接收与设置。",
                        "通知渠道：任务结束或自动化通知写入收件箱，并发送到 Telegram、Server 酱、ntfy、企业微信、钉钉、Bark、邮件 SMTP 或通用 WebHook。",
                    ] {
                        ui.row().w_fill().gap(8).items_start().children(|ui| {
                            ui.text("·").muted();
                            ui.text(line).text_sm().w_fill();
                        });
                    }
                });
            });
            ui.container(Style::column().w_fill().gap(12)).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "尚未加入这一版", "");
                    for line in [
                        "AI 相关能力（ASR、总结/翻译、歌曲识别、歌切、模型管理）暂不做。",
                        "直播录制只做 B 站，可使用内置 FFmpeg、mesio CLI 与内嵌录播姬 FLV 引擎（进程内加载，随应用分发）；外部运行的录播姬仍可通过 WebHook 接入。不内置多平台录制器。",
                        "没有百度、夸克、123、阿里等云盘的专有 SDK；远端同步目前只支持标准 WebDAV 上传。",
                        "直播间卡片显示录制与直播状态。监控室使用外部 mpv 独立预览 FLV/HLS。",
                        "媒体处理使用静态画面预览，复杂时间线剪辑与合集投稿尚未实现。",
        "blrec / DDTV / oneLiveRec 仅支持以 WebHook 接入事件（不内置它们的录制引擎），且只处理文件完成事件；它们不会出现在直播历史中（统一录制存储只接受外部录播姬与本地引擎）。自定义 JS 弹幕过滤仍不支持。",
                        "弹幕采集默认匿名，也可选择已登录的 biliup 账户作为直播录制账户（只读 Cookie、仅内存读取、失败回退匿名）。旧版独立（不随录制会话）弹幕采集及其手动按钮已移除；旧录制历史里的独立弹幕捕获/XML 记录不迁移，原文件保留在磁盘上。",
                        "通知渠道的逐类成功/失败订阅与直播开播专属通知仍不等价于原版全部选项。",
                    ] {
                        ui.row().w_fill().gap(8).items_start().children(|ui| {
                            ui.text("·").muted();
                            ui.text(line).text_sm().w_fill();
                        });
                    }
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "数据位置", "");
                    let path = app.snapshot.data_dir.clone();
                    ui.text(&path).text_sm().mono().w_fill();
                    ui.row().gap(8).children(|ui| {
                        if ui.button("打开数据目录").icon(IconName::FolderOpen).outline().small().clicked() {
                            let _ = fsutil::reveal_path(std::path::Path::new(&path));
                        }
                        if ui.button("复制路径").icon(IconName::Copy).ghost().small().clicked() {
                            ui.copy_text(&path);
                        }
                    });
                });
            });
        });

        widgets::card(ui, |ui| {
            widgets::section_header(ui, "开放源码与致谢", "");
            for (name, purpose, url) in CREDITS {
                ui.row().w_fill().items_center().gap(12).children(|ui| {
                    ui.text(name).font_medium().w(150);
                    ui.text(purpose).text_sm().muted().w_fill();
                    if ui.button("打开项目").icon(IconName::ExternalLink).ghost().small().clicked() {
                        let _ = fsutil::open_external(url);
                    }
                });
            }
        });
    });
}
