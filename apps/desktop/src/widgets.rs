//! Small shared presentation pieces built only from CPUI primitives.

use crate::theme;
use bililiveloom_core::models::*;
use cpui::{
    Color, FileDialog, IconName, Rect, Style, Ui,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Accent,
    Success,
    Warning,
    Danger,
    Live,
}

pub fn badge(ui: &mut Ui<'_>, text: impl std::fmt::Display, tone: Tone) {
    match tone {
        Tone::Neutral => { ui.badge(text); }
        Tone::Accent => {
            let t = ui.theme();
            let bg = theme::accent_badge_bg(&t);
            ui.container(Style::row().px(8).py(2).items_center().bg(bg).rounded(9999.0)).children(|ui| {
                ui.text(text).text_sm().font_medium().text_color(t.accent);
            });
        }
        Tone::Success => { ui.badge(text).success(); }
        Tone::Warning => { ui.badge(text).warning(); }
        Tone::Danger => { ui.badge(text).danger(); }
        Tone::Live => {
            // The built-in tones are semantic; on-air gets a custom tinted pill
            // so it stays distinct from errors and warnings.
            let t = ui.theme();
            let bg = theme::live_bg(&t);
            let fg = theme::live_color(&t);
            ui.container(Style::row().px(8).py(2).gap(5).items_center().bg(bg).rounded(9999.0)).children(|ui| {
                dot(ui, fg, 6.0);
                ui.text(text).text_sm().font_medium().text_color(fg);
            });
        }
    }
}

/// 20px preview chip for a `#RRGGBB` hex color; invalid values show the border color.
pub fn color_swatch(ui: &mut Ui<'_>, text: &str) {
    let color = parse_hex_color(text)
        .map(|[r, g, b]| Color::hex(((r as u32) << 16) | ((g as u32) << 8) | b as u32))
        .unwrap_or_else(|_| ui.theme().border);
    ui.canvas(20, 20).paint(move |p| {
        p.rounded(Rect::new(1.0, 1.0, 18.0, 18.0), 5.0, color);
    });
}

pub fn dot(ui: &mut Ui<'_>, color: Color, size: f32) {
    ui.canvas(size, size).paint(move |p| {
        p.rounded(Rect::new(0.0, 0.0, size, size), size / 2.0, color);
    });
}

pub fn status_line(ui: &mut Ui<'_>, color: Color, text: impl std::fmt::Display) {
    ui.row().gap(7).items_center().children(|ui| {
        dot(ui, color, 7.0);
        ui.text(text).text_sm();
    });
}

pub fn hint(ui: &mut Ui<'_>, text: impl std::fmt::Display) {
    ui.text(text).text_sm().muted();
}

pub fn page_header(
    ui: &mut Ui<'_>,
    title: &str,
    subtitle: &str,
    right: impl FnOnce(&mut Ui<'_>),
) {
    ui.row().w_fill().items_end().gap(16).children(|ui| {
        ui.column().w_fill().gap(4).children(|ui| {
            ui.title(title);
            ui.text(subtitle).muted();
        });
        ui.row().gap(8).items_center().children(right);
    });
}

pub fn section_header(ui: &mut Ui<'_>, title: &str, description: &str) {
    ui.column().w_fill().gap(2).children(|ui| {
        ui.heading(title);
        if !description.is_empty() {
            ui.text(description).text_sm().muted();
        }
    });
}

pub fn card<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let t = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .p(18)
            .gap(12)
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(f)
}

pub fn inset<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let t = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .p(12)
            .gap(8)
            .bg(theme::inset_bg(&t))
            .rounded(t.radius),
    )
    .children(f)
}

pub fn action_card<R>(
    ui: &mut Ui<'_>,
    selected: bool,
    f: impl FnOnce(&mut Ui<'_>) -> R,
) -> (R, bool) {
    let t = ui.theme();
    let style = Style::column()
        .w_fill()
        .p(14)
        .gap(7)
        .bg(if selected { theme::accent_soft(&t) } else { t.surface })
        .border(1, if selected { t.accent } else { t.border })
        .rounded(t.radius);
    let (inner, response) = ui
        .container(style)
        .hover(|s| s.border(1, t.border_strong))
        .children_with_response(f);
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    (inner, response.clicked())
}

/// A slim status strip cell, not a standalone hero metric card.
pub fn stat_cell(ui: &mut Ui<'_>, label: &str, value: impl std::fmt::Display, detail: &str, tone: Option<Color>) {
    ui.column().w_fill().min_w(130.0).gap(3).children(|ui| {
        ui.text(label).text_sm().muted();
        if let Some(color) = tone {
            ui.heading(value.to_string()).text_color(color);
        } else {
            ui.heading(value.to_string());
        }
        if !detail.is_empty() {
            ui.text(detail).text_sm().muted();
        }
    });
}

pub fn brand_mark(ui: &mut Ui<'_>, size: f32) {
    let t = ui.theme();
    let accent = t.accent;
    let fg = t.accent_foreground;
    ui.canvas(size, size).paint(move |p| {
        p.rounded(Rect::new(0.0, 0.0, size, size), size * 0.28, accent);
        let cx = size * 0.28;
        let gap = size * 0.17;
        let bar = size * 0.105;
        for (i, h) in [0.38_f32, 0.62, 0.46].into_iter().enumerate() {
            let bh = size * h;
            let x = cx + i as f32 * gap - bar / 2.0;
            let y = (size - bh) / 2.0;
            p.rounded(Rect::new(x, y, bar, bh), bar / 2.0, fg);
        }
    });
}

pub fn path_picker(
    ui: &mut Ui<'_>,
    value: &mut String,
    placeholder: &str,
    key: &'static str,
    dialog: FileDialog,
    tooltip: &str,
) {
    ui.row().w_fill().gap(6).items_center().children(|ui| {
        ui.text_input(value).placeholder(placeholder).w_fill();
        if ui.button(tooltip).icon(IconName::FolderOpen).outline().icon_only().tooltip(tooltip).clicked() {
            ui.show_file_dialog(key, dialog);
        }
    });
}

pub fn small_file_button(ui: &mut Ui<'_>, label: &str, icon: IconName, key: &'static str, dialog: FileDialog) {
    if ui.button(label).icon(icon).outline().small().clicked() {
        ui.show_file_dialog(key, dialog);
    }
}

pub fn validation_message(ui: &mut Ui<'_>, result: &Result<(), String>) {
    if let Err(err) = result {
        let color = ui.theme().danger;
        ui.text(err).text_sm().text_color(color);
    }
}

fn fix_encoder_transition(encode: &mut EncodeOptions) {
    if encode.encoder.is_copy() {
        encode.audio = AudioCodec::Copy;
        encode.preset.clear();
        encode.hardware_decode = false;
        encode.resolution = None;
        encode.fps = 0;
        encode.audio_bitrate_kbps = 0;
        return;
    }
    if encode.audio == AudioCodec::Copy {
        encode.audio = AudioCodec::Aac;
    }
    if encode.hardware_decode && !encode.encoder.is_qsv() {
        encode.hardware_decode = false;
    }
    if !encode.encoder.presets().iter().any(|(v, _)| *v == encode.preset) {
        encode.preset = encode.encoder.default_preset().into();
    }
    if let QualityMode::Crf { value } = &mut encode.quality {
        // Match the quality input's upper bound for every encoder: CPU AV1
        // (including the 10-bit variant) allows 0–63; all others 0–51.
        let max = if encode.encoder.is_av1() && !encode.encoder.is_qsv() && !encode.encoder.is_nvenc() { 63 } else { 51 };
        *value = (*value).min(max);
    }
}

/// Encoder / quality / audio / resolution fields shared by every video task.
pub fn encode_fields(ui: &mut Ui<'_>, encode: &mut EncodeOptions, allow_copy: bool) {
    let mut changed_encoder = false;
    let count = if allow_copy { Encoder::ALL.len() } else { Encoder::ALL.len() - 1 };
    ui.grid(220.0).w_fill().gap(12).children(|ui| {
        ui.field("视频编码").children(|ui| {
            changed_encoder = ui.select(&mut encode.encoder, &Encoder::ALL[..count]).w_fill().changed();
        });
        ui.field("质量模式").children(|ui| {
            let mut mode = if encode.quality.is_crf() { 0usize } else { 1usize };
            ui.segmented(&mut mode).small().w_fill().children(|group| {
                group.item(0, "按质量 CRF");
                group.item(1, "按码率");
            });
            let was_crf = encode.quality.is_crf();
            if (mode == 0) != was_crf {
                encode.quality = if mode == 0 {
                    QualityMode::Crf { value: 23 }
                } else {
                    QualityMode::Bitrate { kbps: 4000 }
                };
            }
        });
        if encode.encoder.is_copy() {
            ui.field("质量参数").children(|ui| {
                ui.text("仅封装无需质量参数").muted();
            });
        } else {
            ui.field(if encode.quality.is_crf() { "质量值（越小越清晰）" } else { "视频码率 kbps" }).children(|ui| {
                match &mut encode.quality {
                    QualityMode::Crf { value } => {
                        let max = if encode.encoder.is_av1() && !encode.encoder.is_qsv() && !encode.encoder.is_nvenc() { 63 } else { 51 };
                        ui.number_input(value, 0..=max).w_fill();
                    }
                    QualityMode::Bitrate { kbps } => {
                        ui.number_input(kbps, 100_u32..=100_000).step(100).w_fill();
                    }
                }
            });
        }
        ui.field("编码预设").children(|ui| {
            if encode.encoder.is_copy() {
                ui.text("无需预设").muted();
            } else {
                let options: Vec<(String, &str)> = encode
                    .encoder
                    .presets()
                    .iter()
                    .map(|(v, label)| (v.to_string(), *label))
                    .collect();
                let mut value = options
                    .iter()
                    .find(|(v, _)| v == &encode.preset)
                    .map(|(v, _)| v.clone())
                    .unwrap_or_else(|| encode.encoder.default_preset().to_string());
                if ui.select(&mut value, &options).w_fill().changed() {
                    encode.preset = value;
                }
            }
        });
        ui.field("音频").children(|ui| {
            let audio_opts: &[(AudioCodec, &str)] = if encode.encoder.is_copy() {
                &AudioCodec::ALL[..1]
            } else {
                &AudioCodec::ALL
            };
            if ui.select(&mut encode.audio, audio_opts).w_fill().changed()
                && matches!(encode.audio, AudioCodec::Copy | AudioCodec::None)
            {
                encode.audio_bitrate_kbps = 0;
            }
        });
        ui.field("音频码率 kbps（0 = 自动）").children(|ui| {
            if matches!(encode.audio, AudioCodec::Copy | AudioCodec::None) {
                ui.text("原音轨 / 无音频").muted();
            } else {
                ui.number_input(&mut encode.audio_bitrate_kbps, 0_u32..=512).step(16).w_fill();
            }
        });
        ui.field("输出帧率 fps（0 = 保持原帧率）").children(|ui| {
            ui.number_input(&mut encode.fps, 0_u32..=240).w_fill().disabled(encode.encoder.is_copy());
        });
    });
    hint(ui, "音频码率填 0 使用默认：AAC / MP3 192 kbps、Opus 160 kbps；保留原音轨或不要音频时不使用该值。输出帧率填 0 保持源帧率；仅封装不能修改帧率或音频码率。");
    if changed_encoder {
        fix_encoder_transition(encode);
    }
    let t = ui.theme();
    ui.row().w_fill().gap(18).items_center().children(|ui| {
        let mut use_res = encode.resolution.is_some();
        if ui.switch(&mut use_res, "限制输出分辨率（保持比例，留黑边填充）").changed() {
            encode.resolution = if use_res { Some([1920, 1080]) } else { None };
        }
        if let Some([w, h]) = encode.resolution.as_mut() {
            ui.number_input(w, 64_u32..=7680).step(2).w(92);
            ui.text("×").muted();
            ui.number_input(h, 64_u32..=7680).step(2).w(92);
        }
    });
    if !encode.encoder.is_copy() {
        ui.switch(&mut encode.hardware_decode, "Intel QSV 硬件解码（零拷贝，仅 QSV 编码且无滤镜时启用）")
            .disabled(!encode.encoder.is_qsv());
        if encode.encoder.is_qsv() && !t.is_dark() {
            let _ = t;
        }
    }
    validation_message(ui, &encode.validate());
}

/// DanmakuFactory options shared by Create and the conversion tool.
pub fn danmaku_fields(ui: &mut Ui<'_>, options: &mut DanmakuOptions) {
    ui.grid(210.0).w_fill().gap(12).children(|ui| {
        ui.field("字体").children(|ui| {
            ui.text_input(&mut options.font_name).w_fill().placeholder("Microsoft YaHei");
        });
        ui.field("字号 px").children(|ui| {
            ui.number_input(&mut options.font_size, 8_u32..=200).w_fill();
        });
        ui.field("滚动弹幕时长 s").children(|ui| {
            ui.number_input(&mut options.scroll_time, 1.0..=60.0).decimals(1).step(0.5).w_fill();
        });
        ui.field("停留弹幕时长 s").children(|ui| {
            ui.number_input(&mut options.fixed_time, 0.5..=60.0).decimals(1).step(0.5).w_fill();
        });
        ui.field("同屏密度（-1 不重叠，0 不限）").children(|ui| {
            ui.number_input(&mut options.density, -1_i32..=10_000).w_fill();
        });
        ui.field("不透明度 1–255").children(|ui| {
            ui.number_input(&mut options.opacity, 1_u32..=255).w_fill();
        });
        ui.field("显示区域比例").children(|ui| {
            ui.number_input(&mut options.display_area, 0.05..=1.0).decimals(2).step(0.05).w_fill();
        });
        ui.field("滚动区域比例").children(|ui| {
            ui.number_input(&mut options.scroll_area, 0.05..=1.0).decimals(2).step(0.05).w_fill();
        });
        ui.field("描边宽度").children(|ui| {
            ui.number_input(&mut options.outline, 0.0..=4.0).decimals(1).step(0.5).w_fill();
        });
        ui.field("阴影深度").children(|ui| {
            ui.number_input(&mut options.shadow, 0.0..=4.0).decimals(1).step(0.5).w_fill();
        });
    });
    let mut rex = options.blacklist_regex;
    ui.row().w_fill().gap(22).items_center().children(|ui| {
        ui.switch(&mut options.bold, "粗体");
        ui.switch(&mut options.save_blocked, "保留被屏蔽弹幕为注释");
        if ui.switch(&mut rex, "黑名单按正则表达式匹配").changed() {
            options.blacklist_regex = rex;
        }
    });
    ui.field("弹幕黑名单（每行一条，忽略空行与 # 开头）").children(|ui| {
        ui.textarea(&mut options.blacklist)
            .placeholder("例如：引战关键词\n^广告\\d+$")
            .multiline(3)
            .max_rows(6)
            .mono()
            .w_fill();
    });
    validation_message(ui, &options.validate());
}

pub fn empty_block(
    ui: &mut Ui<'_>,
    icon: IconName,
    title: &str,
    description: &str,
    action: Option<&str>,
) -> bool {
    let mut clicked = false;
    ui.empty(title).icon(icon).description(description).children(|ui| {
        if let Some(label) = action {
            if ui.button(label).primary().clicked() {
                clicked = true;
            }
        }
    });
    clicked
}

/// A simple wrapped row of key/value chips for a task summary rail.
pub fn summary_row(ui: &mut Ui<'_>, label: &str, value: impl std::fmt::Display) {
    ui.row().w_fill().gap(12).items_start().children(|ui| {
        ui.text(label).text_sm().muted().w(86);
        ui.text(value).text_sm().w_fill();
    });
}

pub fn inline_error(ui: &mut Ui<'_>, text: &str) {
    let color = ui.theme().danger;
    ui.text(text).text_sm().text_color(color).w_fill();
}

pub fn ago(t: chrono::DateTime<chrono::Utc>) -> String {
    let secs = (chrono::Utc::now() - t).num_seconds().max(0);
    if secs < 60 {
        format!("{secs} 秒前")
    } else if secs < 3600 {
        format!("{} 分钟前", secs / 60)
    } else if secs < 86_400 {
        format!("{} 小时前", secs / 3600)
    } else {
        format!("{} 天前", secs / 86_400)
    }
}

pub fn short_time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string()
}

pub fn full_time(t: chrono::DateTime<chrono::Utc>) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string()
}
