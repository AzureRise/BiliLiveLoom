//! Visual language: "Signal Deck" — a cool, crisp broadcast console.
//!
//! Two worlds built from the same grammar: porcelain-and-cobalt by day,
//! deep navy-and-electric-blue by night. Cobalt marks actions and selection;
//! coral marks anything on air. All colours are derived here so pages never
//! introduce stray literals.

use cpui::{BaseColor, Color, Theme};

/// On-air / recording signal, distinct from danger (red errors) and warning.
pub fn live_color(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0xFF7A59)
    } else {
        Color::hex(0xC93B1E)
    }
}

pub fn calm_color(theme: &Theme) -> Color {
    theme.accent
}

/// Dark translucent scrim drawn over room covers so badges and titles stay
/// readable on any image; placeholder cards use the same layering.
pub fn cover_scrim(theme: &Theme) -> Color {
    Color::hex(0x0B111C).alpha(if theme.is_dark() { 0.46 } else { 0.5 })
}

/// Text drawn on top of the dark cover scrim; always light for contrast.
pub fn cover_foreground() -> Color {
    Color::hex(0xFFFFFF)
}

pub fn themes() -> (Theme, Theme) {
    let mut light = Theme::light()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x2456E8))
        .with_font_size(14.0)
        .with_radius(7.0);
    light.background = Color::hex(0xEEF2F7);
    light.surface = Color::hex(0xFFFFFF);
    light.muted = Color::hex(0xE3EAF4);
    light.border = Color::hex(0xC8D4E4);
    light.border_strong = Color::hex(0x92A6C2);
    light.foreground = Color::hex(0x0F172A);
    light.muted_foreground = Color::hex(0x52627A);
    light.accent = Color::hex(0x2456E8);
    light.accent_hover = Color::hex(0x1B47C9);
    light.accent_active = Color::hex(0x153AA6);
    light.accent_foreground = Color::hex(0xFFFFFF);
    light.secondary = Color::hex(0xE8EEF7);
    light.secondary_foreground = Color::hex(0x1E293B);
    light.success = Color::hex(0x0B7A57);
    light.success_foreground = Color::hex(0xFFFFFF);
    light.warning = Color::hex(0xA65D06);
    light.warning_foreground = Color::hex(0xFFFFFF);
    light.danger = Color::hex(0xC92F3B);
    light.danger_foreground = Color::hex(0xFFFFFF);
    light.danger_hover = Color::hex(0xB02531);
    light.danger_active = Color::hex(0x961D28);
    light.ring = Color::hex(0x2456E8).alpha(0.38);
    light.shadow = Color::hex(0x0F172A).alpha(0.12);
    light.scrim = Color::hex(0x0F172A).alpha(0.32);
    light.font_size = 14.0;
    light.font_size_sm = 12.5;
    light.font_size_heading = 16.0;
    light.font_size_title = 22.0;
    light.radius_sm = 5.0;
    light.radius = 7.0;
    light.radius_lg = 12.0;
    light.control_height_sm = 27.0;
    light.control_height = 32.0;
    light.control_height_lg = 38.0;
    light.row_height = 34.0;
    light.spacing = 6.0;
    light.disabled_opacity = 0.68;

    let mut dark = Theme::dark()
        .with_base_color(BaseColor::Slate)
        .with_accent(Color::hex(0x5C8CFF))
        .with_font_size(14.0)
        .with_radius(7.0);
    dark.background = Color::hex(0x0B111C);
    dark.surface = Color::hex(0x131C2B);
    dark.muted = Color::hex(0x1B2739);
    dark.border = Color::hex(0x28374F);
    dark.border_strong = Color::hex(0x3D5273);
    dark.foreground = Color::hex(0xEAF1FB);
    dark.muted_foreground = Color::hex(0x9AAEC9);
    dark.accent = Color::hex(0x5C8CFF);
    dark.accent_hover = Color::hex(0x7AA2FF);
    dark.accent_active = Color::hex(0x4070E8);
    dark.accent_foreground = Color::hex(0x07142E);
    dark.secondary = Color::hex(0x202E45);
    dark.secondary_foreground = Color::hex(0xEAF1FB);
    dark.success = Color::hex(0x3BD69F);
    dark.success_foreground = Color::hex(0x052218);
    dark.warning = Color::hex(0xF5B544);
    dark.warning_foreground = Color::hex(0x2B1B04);
    dark.danger = Color::hex(0xFF6B7A);
    dark.danger_foreground = Color::hex(0x2E080E);
    dark.danger_hover = Color::hex(0xFF8793);
    dark.danger_active = Color::hex(0xE84F60);
    dark.ring = Color::hex(0x5C8CFF).alpha(0.48);
    dark.shadow = Color::hex(0x000000).alpha(0.55);
    dark.scrim = Color::hex(0x000000).alpha(0.55);
    dark.font_size = 14.0;
    dark.font_size_sm = 12.5;
    dark.font_size_heading = 16.0;
    dark.font_size_title = 22.0;
    dark.radius_sm = 5.0;
    dark.radius = 7.0;
    dark.radius_lg = 12.0;
    dark.control_height_sm = 27.0;
    dark.control_height = 32.0;
    dark.control_height_lg = 38.0;
    dark.row_height = 34.0;
    dark.spacing = 6.0;
    dark.disabled_opacity = 0.58;
    (light, dark)
}

/// Left navigation rail: a cool, slightly darker slab than the content canvas.
pub fn sidebar_bg(theme: &Theme) -> Color {
    if theme.is_dark() {
        theme.background.mix(theme.foreground, 0.03)
    } else {
        theme.background.mix(theme.foreground, 0.055)
    }
}

/// Inset wells inside cards (darker than the card surface in light, lighter in dark).
pub fn inset_bg(theme: &Theme) -> Color {
    if theme.is_dark() {
        theme.surface.mix(theme.foreground, 0.035)
    } else {
        theme.surface.mix(theme.accent, 0.035)
    }
}

/// Active navigation pill fill.
pub fn nav_active_bg(theme: &Theme) -> Color {
    theme.accent.alpha(if theme.is_dark() { 0.18 } else { 0.10 })
}

/// Subtle tint for on-air badges and recordings.
pub fn live_bg(theme: &Theme) -> Color {
    live_color(theme).alpha(if theme.is_dark() { 0.16 } else { 0.10 })
}

pub fn accent_soft(theme: &Theme) -> Color {
    theme.accent.alpha(if theme.is_dark() { 0.16 } else { 0.09 })
}

/// Tint for small accent badges so 12px cobalt text stays above 4.5:1 on both themes.
pub fn accent_badge_bg(theme: &Theme) -> Color {
    theme.accent.alpha(if theme.is_dark() { 0.15 } else { 0.08 })
}

/// Tint for neutral badges and status chips.
pub fn neutral_badge_bg(theme: &Theme) -> Color {
    if theme.is_dark() {
        theme.muted
    } else {
        theme.surface.mix(theme.foreground, 0.045)
    }
}
