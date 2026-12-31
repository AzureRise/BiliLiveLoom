//! Shared presentation primitives for the "Signal Deck" visual language.
//! Flat cool surfaces, crisp 5/7/12px radii, cobalt actions and coral on-air.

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

/// Small square-ish status tag. Always carries text; colour is never the only cue.
pub fn badge(ui: &mut Ui<'_>, text: impl std::fmt::Display, tone: Tone) {
    let t = ui.theme();
    let (bg, fg, live_dot) = match tone {
        Tone::Neutral => (theme::neutral_badge_bg(&t), t.muted_foreground, false),
        Tone::Accent => (theme::accent_badge_bg(&t), t.accent, false),
        Tone::Success => (t.success.alpha(if t.is_dark() { 0.16 } else { 0.11 }), t.success, false),
        Tone::Warning => (t.warning.alpha(if t.is_dark() { 0.16 } else { 0.12 }), t.warning, false),
        Tone::Danger => (t.danger.alpha(if t.is_dark() { 0.16 } else { 0.10 }), t.danger, false),
        Tone::Live => (theme::live_bg(&t), theme::live_color(&t), true),
    };
    ui.container(
        Style::row().px(8).py(2).gap(5).items_center().bg(bg).rounded(t.radius_sm),
    )
    .children(|ui| {
        if live_dot {
            dot(ui, fg, 6.0);
        }
        ui.text(text).text_sm().font_medium().text_color(fg);
    });
}

/// 20px preview chip for a `#RRGGBB` hex color; invalid values show the border color.
pub fn color_swatch(ui: &mut Ui<'_>, text: &str) {
    let color = parse_hex_color(text)
        .map(|[r, g, b]| Color::hex(((r as u32) << 16) | ((g as u32) << 8) | b as u32))
        .unwrap_or_else(|_| ui.theme().border);
    ui.canvas(20, 20).paint(move |p| {
        p.rounded(Rect::new(1.0, 1.0, 18.0, 18.0), 4.0, color);
    });
}

pub fn dot(ui: &mut Ui<'_>, color: Color, size: f32) {
    ui.canvas(size, size).paint(move |p| {
        p.rounded(Rect::new(0.0, 0.0, size, size), size / 2.0, color);
    });
}

pub fn hint(ui: &mut Ui<'_>, text: impl std::fmt::Display) {
    ui.text(text).text_sm().muted();
}

/// For templates with multiple possible destinations, describe each token
/// without presenting it as an insertion button for one particular field.
pub fn template_variables<'a>(
    ui: &mut Ui<'_>,
    variables: impl IntoIterator<Item = (&'a str, &'a str)>,
) {
    ui.flow().w_fill().gap(8).items_center().children(|ui| {
        ui.text("可用变量").text_sm().muted();
        for (token, meaning) in variables {
            ui.text(token).text_sm().muted().tooltip(meaning);
        }
    });
}

pub fn page_header(
    ui: &mut Ui<'_>,
    title: &str,
    subtitle: &str,
    right: impl FnOnce(&mut Ui<'_>),
) {
    ui.row().w_fill().items_end().gap(16).children(|ui| {
        ui.column().w_fill().gap(4).children(|ui| {
            ui.text(title).text_size(22.0).font_semibold();
            if !subtitle.trim().is_empty() { ui.text(subtitle).muted(); }
        });
        ui.row().gap(8).items_center().children(right);
    });
}

pub fn section_header(ui: &mut Ui<'_>, title: &str, description: &str) {
    let t = ui.theme();
    let accent = t.accent;
    ui.column().w_fill().gap(3).children(|ui| {
        ui.row().w_fill().items_center().gap(9).children(|ui| {
            ui.canvas(3.0, 16.0).paint(move |p| {
                p.rounded(Rect::new(0.0, 0.0, 3.0, 16.0), 1.5, accent);
            });
            ui.text(title).font_semibold().text_size(15.0);
        });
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
            .p(16)
            .gap(12)
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(f)
}

/// Convert a persisted legacy backend key (for example the default in settings)
/// or a current account id into the stable id used by new form state.
pub fn account_choice_id(accounts: &[Account], value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    accounts
        .iter()
        .find(|account| {
            account.provider == AccountProvider::Biliup
                && (account.id == value || account.backend_key == value)
        })
        .map(|account| account.id.clone())
        // Keep an unresolved legacy/stale reference visible so the caller can
        // block submission instead of silently retargeting it (or treating it
        // as an intentional anonymous choice).
        .unwrap_or_else(|| value.to_string())
}

/// Shared account picker. Values are stable application account ids, never the
/// provider key or display nickname. Credentials are never loaded into UI
/// state. Passing an empty-label adds an explicit "do not use an account"
/// choice.
pub fn account_select(
    ui: &mut Ui<'_>,
    value: &mut String,
    accounts: &[Account],
    empty_label: Option<&str>,
) -> bool {
    let mut options: Vec<(String, String)> = Vec::new();
    if let Some(label) = empty_label {
        options.push((String::new(), label.to_string()));
    }
    for account in accounts.iter().filter(|account| account.provider == AccountProvider::Biliup) {
        let suffix = if account.is_usable() { "" } else { "（不可用）" };
        let uid = account
            .uid
            .map(|uid| format!(" · UID {uid}"))
            .unwrap_or_default();
        options.push((
            account.id.clone(),
            format!("{}{uid}{suffix}", account.display_name()),
        ));
    }
    ui.select(value, &options).w_fill().changed()
}

/// A card with a 3px cobalt rail along its top edge, reserved for primary panels.
pub fn hero_card<R>(ui: &mut Ui<'_>, f: impl FnOnce(&mut Ui<'_>) -> R) -> R {
    let t = ui.theme();
    ui.container(
        Style::column()
            .w_fill()
            .bg(t.surface)
            .border(1, t.border)
            .rounded(t.radius_lg),
    )
    .children(|ui| {
        ui.container(Style::row().w_fill().h(3.0).bg(t.accent).rounded_t(t.radius_lg - 1.0)).children(|_| {});
        ui.container(Style::column().w_fill().px(16).pb(16).pt(14).gap(12)).children(f)
    })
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
    let accent = t.accent;
    let style = Style::column()
        .w_fill()
        .p(14)
        .gap(7)
        .bg(if selected { theme::accent_soft(&t) } else { t.surface })
        .border(1, if selected { accent } else { t.border })
        .rounded(t.radius);
    let (inner, response) = ui
        .container(style)
        .hover(|s| s.border(1, t.border_strong))
        .children_with_response(f);
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    let _ = accent;
    (inner, response.clicked())
}

/// A slim status strip cell, not a standalone hero metric card.
pub fn stat_cell(ui: &mut Ui<'_>, label: &str, value: impl std::fmt::Display, detail: &str, tone: Option<Color>) {
    ui.column().w_fill().min_w(130.0).gap(3).children(|ui| {
        ui.text(label).text_size(11.5).font_medium().muted();
        if let Some(color) = tone {
            ui.text(value.to_string()).text_size(23.0).font_semibold().text_color(color);
        } else {
            ui.text(value.to_string()).text_size(23.0).font_semibold();
        }
        if !detail.is_empty() {
            ui.text(detail).text_sm().muted();
        }
    });
}

/// 1px vertical hairline between stat cells.
pub fn stat_divider(ui: &mut Ui<'_>) {
    let t = ui.theme();
    ui.canvas(1.0, 52.0).paint(move |p| {
        let (w, h) = p.size();
        p.rounded(Rect::new(0.0, 0.0, w, h), 0.0, t.border);
    });
}

/// Brand mark: cobalt tile with three offset signal bars and a coral live dot.
pub fn brand_mark(ui: &mut Ui<'_>, size: f32) {
    let t = ui.theme();
    let accent = t.accent;
    let fg = t.accent_foreground;
    let live = theme::live_color(&t);
    ui.canvas(size, size).paint(move |p| {
        p.rounded(Rect::new(0.0, 0.0, size, size), size * 0.22, accent);
        let pad = size * 0.22;
        let bar_h = size * 0.11;
        let gap = size * 0.17;
        for (i, w) in [0.48_f32, 0.34, 0.24].into_iter().enumerate() {
            let y = pad + i as f32 * gap;
            p.rounded(Rect::new(pad, y, size * w, bar_h), bar_h / 2.0, fg);
        }
        let d = size * 0.15;
        p.rounded(Rect::new(size - pad - d, pad, d, d), d / 2.0, live);
    });
}

pub fn path_picker(
    ui: &mut Ui<'_>,
    value: &mut String,
    placeholder: &str,
    key: &str,
    dialog: FileDialog,
    tooltip: &str,
) {
    path_editor(ui, value, placeholder, key, dialog, tooltip);
}

/// True while a path is being typed. Settings directories must not be created
/// from a partial edit, even when the user pauses in the middle of a path.
pub fn path_editor(
    ui: &mut Ui<'_>,
    value: &mut String,
    placeholder: &str,
    key: &str,
    dialog: FileDialog,
    tooltip: &str,
) -> bool {
    let mut editing = false;
    ui.row().w_fill().gap(6).items_center().children(|ui| {
        let response = ui.text_input(value).placeholder(placeholder).w_fill().response();
        editing = response.focused() && !response.submitted();
        if ui.button(tooltip).icon(IconName::FolderOpen).outline().icon_only().tooltip(tooltip).clicked() {
            ui.show_file_dialog(key, dialog);
        }
    });
    editing
}

/// Shared dashed file drop zone used by the workbench, media processing/tools
/// and publish upload. Clicking it opens the supplied file dialog; dragging files
/// onto the window is handled by the application shell.
const FILE_PREVIEW_ROW: f32 = 36.0;
const FILE_PREVIEW_GAP: f32 = 6.0;
const FILE_PREVIEW_VIEWPORT: f32 = 4.0 * FILE_PREVIEW_ROW + 3.0 * FILE_PREVIEW_GAP;

pub fn file_preview_frame<'a>(
    ui: &mut Ui<'a>,
    count: usize,
    children: impl FnOnce(&mut Ui<'a>),
) -> cpui::Response {
    let t = ui.theme();
    ui.container(
        Style::column().w_fill().h(FILE_PREVIEW_VIEWPORT + 26.0).p(12)
            .bg(theme::inset_bg(&t)).border_dashed().border(1, t.border_strong)
            .rounded(t.radius_lg),
    ).children_with_response(|ui| {
        if count > 4 {
            ui.scroll().w_fill().h(FILE_PREVIEW_VIEWPORT).scrollbar(cpui::Scrollbar::Auto).scrollbar_gutter().children(|ui| {
                ui.column().w_fill().gap(FILE_PREVIEW_GAP).children(children);
            });
        } else {
            let style = Style::column().w_fill().h(FILE_PREVIEW_VIEWPORT).gap(FILE_PREVIEW_GAP);
            let style = if count == 0 { style.items_center().justify_center() } else { style };
            ui.container(style).children(children);
        }
    }).1
}

pub fn file_preview_row(ui: &Ui<'_>) -> Style {
    let t = ui.theme();
    Style::row().w_fill().h(FILE_PREVIEW_ROW).gap(8).px(8)
        .items_center().border(1, t.border_strong).rounded(t.radius_sm)
}

pub enum FileRowAction {
    Remove(usize),
    Move(usize, usize),
}

pub fn file_drop_zone(
    ui: &mut Ui<'_>,
    title: &str,
    description: &str,
    files: &[(String, String)],
    reorder: bool,
    dialog_key: &str,
    dialog: FileDialog,
) -> Option<FileRowAction> {
    let mut action = None;
    let response = file_preview_frame(ui, files.len(), |ui| {
        if files.is_empty() {
            let accent = ui.theme().accent;
            ui.icon(IconName::Upload).size(22.0).text_color(accent);
            ui.text(title).font_semibold();
            hint(ui, description);
        } else {
            for (index, (name, path)) in files.iter().enumerate() {
                ui.container(file_preview_row(ui)).children(|ui| {
                    ui.text((index + 1).to_string()).text_sm().muted().w(32);
                    let (_, label) = ui.container(Style::row().w_fill()).children_with_response(|ui| {
                        ui.text(name).text_sm().w_fill().truncate();
                    });
                    if label.hovered() {
                        ui.tooltip(&label, path);
                    }
                    if reorder {
                        for (label, icon, target) in [
                            ("上移", IconName::ArrowUp, index.checked_sub(1)),
                            ("下移", IconName::ArrowDown, (index + 1 < files.len()).then_some(index + 1)),
                        ] {
                            if ui.button(label).icon(icon).icon_only().ghost().small().tooltip(label)
                                .disabled(target.is_none()).clicked()
                            {
                                action = target.map(|target| FileRowAction::Move(index, target));
                            }
                        }
                    }
                    if ui.button("移除").icon(IconName::Close).icon_only().ghost().small()
                        .tooltip("从列表移除").aria_label(format!("移除 {name}")).clicked()
                    {
                        action = Some(FileRowAction::Remove(index));
                    }
                });
            }
        }
    });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    if action.is_none() && response.clicked() {
        ui.show_file_dialog(dialog_key, dialog);
    }
    action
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
    ui.flow().w_fill().gap(12).items_center().children(|ui| {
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
        ui.text(label).text_sm().muted().w(86).truncate();
        ui.text(value).text_sm().w_fill().truncate();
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
