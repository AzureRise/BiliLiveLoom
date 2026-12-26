use crate::app::DesktopApp;
use crate::pages;
use crate::widgets;
use bililiveloom_core::fsutil;
use cpui::{IconName, Style, Ui};

const CREDITS: [(&str, &str, &str); 8] = [
    ("BiliLive-Tools", "功能范围与交互语义的上游参照（GPL-3.0）", "https://github.com/renmu123/biliLive-tools"),
    ("CPUI", "Rust 原生 CPU 渲染界面框架（Apache-2.0）", "https://github.com/DEEIX-AI/cpui"),
    ("BililiveRecorder", "B 站直播录制引擎（v2 CLI）与 FLV 修复工具", "https://github.com/BililiveRecorder/BililiveRecorder"),
    ("DanmakuFactory", "XML 弹幕转 ASS 与样式排版", "https://github.com/hihkm/DanmakuFactory"),
    ("biliup-rs", "B 站账号、上传与下载的命令行引擎", "https://github.com/biliup/biliup-rs"),
    ("FFmpeg", "转码、压制、音频、切片、合并与重封装", "https://ffmpeg.org/"),
    ("biliAPI", "B 站接口行为的参考实现", "https://github.com/renmu123/biliAPI"),
    ("LiveAutoRecord", "直播录制工作台的产品参考", "https://github.com/WhiteMinds/LiveAutoRecord"),
];

pub fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    pages::page_scroll(ui, |ui| {
        pages::page_header(ui, &format!("BiliLiveLoom {}", env!("CARGO_PKG_VERSION")), app.page.subtitle(), |_ui| {});

        widgets::card(ui, |ui| {
            ui.row().w_fill().gap(16).items_center().children(|ui| {
                widgets::brand_mark(ui, 52.0);
                ui.column().w_fill().gap(4).children(|ui| {
                    ui.heading("一个安静、能干的录播工位");
                    ui.text("从录制、弹幕压制到切片与发布，都放在同一张桌面完成；FFmpeg、DanmakuFactory、录播姬 v2 与 biliup 在后台工作，进度与结果会如实显示在这里。")
                        .muted().w_fill();
                });
                ui.badge("GPL-3.0-or-later").primary();
            });
        });

        ui.row().w_fill().gap(16).items_start().children(|ui| {
            ui.container(Style::column().w_fill().gap(12)).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "可以交给它做的事", "录制、弹幕、成片与发布，都在同一张桌面完成");
                    for line in [
                        "B 站直播录制：选择 FFmpeg 或录播姬 v2 引擎自动运行，管理直播间与自动录制，接收 WebHook 并归档场次与文件。",
                        "创作台：XML 弹幕转 ASS、FFmpeg 压制、字幕偏移、区间裁剪，完成后可自动投稿。",
                        "画面预览：用同一套 DanmakuFactory / libass / FFmpeg 链路取一帧成片画面，不写最终输出。",
                        "媒体工具：转码、音频提取、弹幕转换、高能进度 PNG、切片、合并、FLV 修复。",
                        "任务队列：持久化、并发调度、取消、重试、队列排序、日志与诊断导出。",
                        "发布中心：biliup 登录/预检/投稿，B 站视频/封面/字幕/分 P 下载，本地文件夹同步，B 站合集与系列订阅。",
                        "WebDAV 同步：把录播目录增量上传到 Nextcloud / Alist 等标准 WebDAV 集合，可跳过或覆盖已有文件。",
                        "自动化：FileClosed 等事件驱动转码、弹幕压制、目录同步、投稿或通知；出站 WebHook。",
                        "通知渠道：任务结束或自动化通知写入收件箱，并发送到 Telegram、Server 酱、ntfy、企业微信、钉钉、Bark 或通用 WebHook。",
                        "素材库：递归扫描、FFprobe 元数据、搜索筛选和送往各工具的快捷入口。",
                    ] {
                        ui.row().w_fill().gap(8).items_start().children(|ui| {
                            ui.text("·").muted();
                            ui.text(line).text_sm().w_fill();
                        });
                    }
                    widgets::hint(ui, "使用前提示：本地处理、录播姬联调与公开视频下载已在本机跑通；首次使用真实账号投稿前，请先在发布中心确认登录态并用预检再提交。");
                });
            });
            ui.container(Style::column().w_fill().gap(12)).children(|ui| {
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "尚未加入这一版", "这些能力目前不在界面里，需要时请继续使用原版或对应工具");
                    for line in [
                        "AI 相关能力（ASR、总结/翻译、歌曲识别、歌切、模型管理）暂不做。",
                        "直播录制只做 B 站，可使用内置 FFmpeg 引擎或外部录播姬 v2；不内置多平台录制器。",
                        "没有百度、夸克、123、阿里等云盘的专有 SDK；远端同步目前只支持标准 WebDAV 上传。",
                        "监控室是状态墙，不含视频播放器；监控数据来自 B 站公开接口。",
                        "没有实时视频播放器、复杂时间线剪辑与合集投稿；画面预览是单帧静态图。",
                        "其它录播工具（blrec / DDTV / oneLiveRec）的 WebHook 与自定义 JS 弹幕过滤暂不支持。",
                        "邮件 SMTP 通知未实现；通知渠道的逐类成功/失败订阅与直播开播专属通知仍不等价于原版全部选项。",
                    ] {
                        ui.row().w_fill().gap(8).items_start().children(|ui| {
                            ui.text("·").muted();
                            ui.text(line).text_sm().w_fill();
                        });
                    }
                });
                widgets::card(ui, |ui| {
                    widgets::section_header(ui, "数据位置", "B 站 Cookie 由 biliup 管理；通知渠道密钥保存在本机设置");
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
                    widgets::hint(ui, "settings.json、tasks.json、presets.json、live.json、automation.json、inbox.json、subscriptions.json 与 previews/ 缓存。biliup 登录态由 biliup 自己保存，本应用不读取或复制 Cookie。通知渠道地址与 Token 存在本机 settings.json，设置备份会包含它们以便恢复；填写过的 WebDAV 密码随任务存于 tasks.json。导出诊断会自动脱敏这些字段。");
                });
            });
        });

        widgets::card(ui, |ui| {
            widgets::section_header(ui, "开放源码与致谢", "这些项目让这个工位成为可能");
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
