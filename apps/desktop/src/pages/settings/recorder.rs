use crate::app::DesktopApp;
use crate::async_rt::ToastTone;
use crate::widgets;
use bililiveloom_core::models::*;
use cpui::{FileDialog, Style, Ui};

// Keep the spelling in sync with ffmpeg_recorder::recording_output_path.
const FILENAME_TOKENS: &[(&str, &str)] = &[
    ("{platform}", "直播平台名称（bilibili）"),
    ("{channelId}", "直播间号"),
    ("{owner}", "主播昵称"),
    ("{remarks}", "直播间备注"),
    ("{title}", "直播标题"),
    ("{year}", "录制年份，四位数字"),
    ("{month}", "录制月份，01 至 12"),
    ("{date}", "录制日期中的日，01 至 31"),
    ("{hour}", "录制小时，00 至 23"),
    ("{min}", "录制分钟，00 至 59"),
    ("{sec}", "录制秒数，00 至 59"),
    ("{ms}", "录制毫秒数，000 至 999"),
];

pub(super) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    ui.column().w_fill().gap(14).children(|ui| {
        ui.segmented(&mut app.settings.recorder_tab)
            .children(|group| {
                group.item(0, "基础");
                group.item(1, "B 站");
            });
        if app.settings.recorder_tab == 1 {
            bilibili(app, ui);
            return;
        }
        if app.settings_search.trim() == "弹幕" {
            if ui.button("显示全部基础设置").small().ghost().clicked() {
                app.settings_search.clear();
            } else {
                danmaku(&mut app.settings.draft, ui);
                return;
            }
        }
        storage(app, ui);
        ui.separator();
        recording(app, ui);
        ui.separator();
        danmaku(&mut app.settings.draft, ui);
        ui.separator();
        monitoring(&mut app.settings.draft, ui);
    });
}

// One label column for every control. Stack only when the right column cannot
// fit an inherited value and its reset control.
fn field(ui: &mut Ui<'_>, label: &str, control: impl FnOnce(&mut Ui<'_>)) {
    let label_width = (ui.theme().font_size_sm * 9.0).max(150.);
    let stacked = ui.available_width() < label_width + 322.;
    ui.key(label, |ui| {
        let row = if stacked {
            Style::column().w_fill().gap(4)
        } else {
            Style::row().w_fill().gap(12).items_center()
        };
        ui.container(row).children(|ui| {
            ui.text(label).text_sm().muted().w(label_width);
            ui.column().w_fill().gap(4).children(control);
        });
    });
}

fn toggle(ui: &mut Ui<'_>, label: &str, value: &mut bool) {
    field(ui, label, |ui| {
        let height = ui.theme().control_height;
        ui.container(Style::row().w_fill().items_center().min_h(height))
            .children(|ui| {
                ui.switch(value, "").aria_label(label);
            });
    });
}

fn group(ui: &mut Ui<'_>, title: &str, rows: impl FnOnce(&mut Ui<'_>)) {
    ui.column().gap(10).w_fill().children(|ui| {
        ui.text(title).font_semibold();
        rows(ui);
    });
}

fn storage(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    group(ui, "文件保存", |ui| {
        let d = &mut app.settings.draft;
        field(ui, "保存文件夹", |ui| {
            if widgets::path_editor(
                ui,
                &mut d.records_dir,
                "选择录制保存目录",
                "settings.records_dir",
                FileDialog::open_folder().title("选择录制保存目录"),
                "选择目录",
            ) {
                app.settings.save.editing = Some("records_dir".into());
            }
        });
        field(ui, "文件命名规则", |ui| {
            ui.text_input(&mut d.recorder_name_rule)
                .w_fill()
                .aria_label("文件命名规则");
            ui.flow().w_fill().gap(5).children(|ui| {
                for &(token, meaning) in FILENAME_TOKENS {
                    if ui
                        .button(token)
                        .outline()
                        .small()
                        .tooltip(meaning)
                        .clicked()
                    {
                        d.recorder_name_rule.push_str(token);
                    }
                }
            });
        });
        toggle(ui, "保存直播间封面", &mut d.recorder_save_cover);
    });
}

fn recording(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    group(ui, "录制参数", |ui| {
        let d = &mut app.settings.draft;
        field(ui, "默认录制引擎", |ui| {
            if ui
                .select(&mut d.recorder_engine, &RecorderEngine::ALL)
                .w_fill()
                .changed()
                && app.snapshot.stats.active_recordings > 0
            {
                app.async_rt.toast("下场生效", "", ToastTone::Info);
            }
        });
        field(ui, "输出容器", |ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.select(&mut d.recorder_output_format, &RecorderOutputFormat::ALL)
                    .w_fill();
                if d.recorder_engine.is_flv_only()
                    && d.recorder_output_format != RecorderOutputFormat::Auto
                {
                    widgets::hint(ui, "此引擎仅输出 FLV，其他格式按回退策略处理。");
                }
            });
        });
        toggle(ui, "仅录制音频", &mut d.recorder_only_audio);
        if d.recorder_only_audio && d.recorder_output_format != RecorderOutputFormat::Auto {
            field(ui, "音频容器", |ui| {
                if ui.button("改为自动容器").small().outline().clicked() {
                    d.recorder_output_format = RecorderOutputFormat::Auto;
                }
            });
        }
        field(ui, "分段方式", |ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.select(&mut d.recorder_segment_mode, &RecorderSegmentMode::ALL)
                    .w_fill();
                if d.recorder_segment_mode.uses_size_limit() {
                    widgets::hint(ui, "达到阈值后在下一个关键帧切分。");
                }
            });
        });
        if d.recorder_segment_mode.uses_time_limit() {
            field(ui, "分段时长", |ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.number_input(&mut d.recorder_segment_minutes, 1_u32..=1440)
                        .w(140);
                    ui.text("分钟").text_sm().muted();
                });
            });
        }
        if d.recorder_segment_mode.uses_size_limit() {
            field(ui, "分段大小", |ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.number_input(&mut d.recorder_segment_size_mb, 16_u64..=1_048_576)
                        .w(160);
                    ui.text("MiB").text_sm().muted();
                });
            });
        }
        field(ui, "流匹配重试次数", |ui| {
            ui.number_input(&mut d.recorder_quality_retry, 0_u32..=10)
                .w(140);
        });
        toggle(
            ui,
            "录制结束立即重试",
            &mut d.recorder_record_retry_immediately,
        );
    });
}

fn danmaku(d: &mut Settings, ui: &mut Ui<'_>) {
    group(ui, "弹幕录制", |ui| {
        toggle(ui, "普通弹幕", &mut d.recorder_danmaku_chat);
        toggle(ui, "礼物", &mut d.recorder_danmaku_gift);
        toggle(ui, "醒目留言", &mut d.recorder_danmaku_superchat);
        toggle(ui, "舰长、提督、总督", &mut d.recorder_danmaku_guard);
        toggle(
            ui,
            "房间标题或分区变化",
            &mut d.recorder_danmaku_room_change,
        );
        toggle(ui, "服务器时间戳", &mut d.recorder_danmaku_server_timestamp);
        toggle(ui, "保留原始消息", &mut d.recorder_danmaku_raw);
    });
}

fn monitoring(d: &mut Settings, ui: &mut Ui<'_>) {
    group(ui, "监控与过滤", |ui| {
        field(ui, "录制检查间隔", |ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.number_input(&mut d.monitor_interval_secs, 5_u64..=3600)
                    .w(140);
                ui.text("秒").text_sm().muted();
            });
        });
        field(ui, "同时检查房间数", |ui| {
            ui.number_input(&mut d.recorder_max_concurrent, 1_u32..=16)
                .w(140);
        });
        field(ui, "检查错峰间隔", |ui| {
            ui.row().gap(8).items_center().children(|ui| {
                ui.number_input(&mut d.recorder_wait_ms, 0_u64..=10000)
                    .w(140);
                ui.text("毫秒").text_sm().muted();
            });
        });
        field(ui, "屏蔽标题关键词", |ui| {
            ui.text_input(&mut d.recorder_title_keywords)
                .w_fill()
                .placeholder("逗号分隔或正则表达式");
        });
        field(ui, "监控时段", |ui| {
            ui.flow().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut d.recorder_handle_time_start)
                    .aria_label("开始时间")
                    .w(124)
                    .placeholder("HH:MM");
                ui.text("至").text_sm().muted();
                ui.text_input(&mut d.recorder_handle_time_end)
                    .aria_label("结束时间")
                    .w(124)
                    .placeholder("HH:MM")
                    .tooltip("可跨夜");
            });
        });
    });
}

fn bilibili(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    group(ui, "直播源", |ui| {
        recorder_account_field(app, ui);
        let d = &mut app.settings.draft;
        field(ui, "画质", |ui| {
            ui.select(
                &mut d.recorder_quality,
                &[
                    (25000_u32, "原画真彩（25000）"),
                    (10000, "原画（10000）"),
                    (30000, "杜比（30000）"),
                    (20000, "4K（20000）"),
                    (15000, "2K（15000）"),
                    (400, "蓝光（400）"),
                    (250, "超清（250）"),
                    (150, "高清（150）"),
                    (80, "流畅（80）"),
                ],
            )
            .w_fill();
        });
        field(ui, "流格式", |ui| {
            ui.select(&mut d.recorder_stream_format, &RecorderStreamFormat::ALL)
                .w_fill();
        });
        field(ui, "流编码", |ui| {
            ui.select(&mut d.recorder_stream_codec, &RecorderStreamCodec::ALL)
                .w_fill();
        });
        field(ui, "自定义Host", |ui| {
            ui.text_input(&mut d.recorder_custom_host)
                .w_fill()
                .placeholder("留空自动选择");
        });
    });
    ui.separator();
    group(ui, "房间检查", |ui| {
        let d = &mut app.settings.draft;
        field(ui, "录制检查间隔", |ui| {
            let global = d.monitor_interval_secs;
            inherit_stepper(
                ui,
                &mut d.bili_monitor_interval_secs,
                global,
                5,
                3600,
                1,
                "秒",
            );
        });
        field(ui, "同时检查房间数", |ui| {
            let global = d.recorder_max_concurrent as u64;
            let mut v = d.bili_recorder_max_concurrent as u64;
            inherit_stepper(ui, &mut v, global, 1, 16, 1, "");
            d.bili_recorder_max_concurrent = v as u32;
            if v > global {
                ui.text(format!("全局上限 {global}")).text_sm().muted();
            }
        });
        field(ui, "检查错峰间隔", |ui| {
            let global = d.recorder_wait_ms;
            inherit_stepper(
                ui,
                &mut d.bili_recorder_wait_ms,
                global,
                1,
                10000,
                100,
                "毫秒",
            );
        });
    });
}

/// Global live-recording account picker (B站 subtab of 直播录制). The same
/// selector is per-room in the room config sheet; this value is what rooms
/// without an override inherit.
fn recorder_account_field(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let selected_id = app.settings.draft.recording_account_id.trim().to_owned();
    let accounts = &app.snapshot.accounts.accounts;
    let selected = accounts.iter().find(|a| a.id == selected_id);
    let usable = bililiveloom_core::eligible_for_recording;
    let unavailable = !selected_id.is_empty() && !selected.is_some_and(usable);
    let mut options = vec![(String::new(), "匿名".to_owned())];
    for account in accounts.iter().filter(|a| usable(a) || a.id == selected_id) {
        let uid = account
            .uid
            .map(|uid| format!(" · UID {uid}"))
            .unwrap_or_default();
        options.push((
            account.id.clone(),
            format!("{}{uid}", account.display_name()),
        ));
    }
    if unavailable && selected.is_none() {
        options.push((selected_id.clone(), "已删除的账户".into()));
    }
    field(ui, "录制账户", |ui| {
        ui.select(&mut app.settings.draft.recording_account_id, &options)
            .aria_label("录制账户")
            .w_fill();
    });
    if unavailable && app.settings.draft.recording_account_id == selected_id {
        let alias = selected.map(|a| a.backend_key.clone());
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            widgets::hint(ui, "录制账户不可用，下场将尝试匿名录制。");
            if let Some(alias) = alias {
                if ui.button("重新登录").small().outline().clicked() {
                    app.login_alias(&alias);
                    if let Some(error) = &app.accounts.validation_error {
                        app.async_rt.toast("无法重新登录", error, ToastTone::Danger);
                    }
                }
            } else if ui.button("管理账户").small().outline().clicked() {
                app.navigate(crate::app::Page::Accounts);
            }
        });
    }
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
    let mut actual = if *value == 0 { global } else { *value };
    ui.row().gap(8).items_center().children(|ui| {
        if ui
            .number_input(&mut actual, min.min(global)..=max)
            .step(step)
            .w(140)
            .changed()
        {
            *value = actual.max(min);
        }
        if !unit.is_empty() {
            ui.text(unit).text_sm().muted();
        }
        if *value == 0 {
            ui.text("跟随全局").text_sm().muted();
        } else if ui.button("还原").small().ghost().clicked() {
            *value = 0;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::FILENAME_TOKENS;
    use bililiveloom_core::ffmpeg_recorder::{RecordingNameContext, recording_output_path};
    use chrono::{Local, TimeZone, Timelike};
    use std::path::Path;

    #[test]
    fn every_filename_button_renders_its_described_value() {
        let ctx = RecordingNameContext {
            room_id: 1234,
            owner: "主播甲".into(),
            title: "电台".into(),
            remarks: "备注".into(),
        };
        let now = Local
            .with_ymd_and_hms(2026, 2, 3, 4, 5, 6)
            .unwrap()
            .with_nanosecond(789_000_000)
            .unwrap();
        let expected = [
            "bilibili",
            "1234",
            "主播甲",
            "备注",
            "电台",
            "2026",
            "02",
            "03",
            "04",
            "05",
            "06",
            "789",
        ];
        assert_eq!(FILENAME_TOKENS.len(), expected.len());
        for (&(token, meaning), value) in FILENAME_TOKENS.iter().zip(expected) {
            assert!(!meaning.is_empty() && meaning != token);
            let output = recording_output_path(Path::new("test"), token, &ctx, now, "flv");
            assert_eq!(
                output.file_stem().unwrap().to_string_lossy(),
                value,
                "{token}"
            );
        }
    }
}
