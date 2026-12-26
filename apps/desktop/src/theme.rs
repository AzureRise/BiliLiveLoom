//! The desktop's two visual worlds: warm paper by day and a graphite control
//! desk by night. Teal is reserved for action/selection, vermilion for on-air.

use cpui::{BaseColor, Color, Theme};

pub fn live_color(theme: &Theme) -> Color {
    if theme.is_dark() {
        Color::hex(0xF08763)
    } else {
        Color::hex(0xAE4427)
    }
}

pub fn calm_color(theme: &Theme) -> Color {
    theme.accent
}

pub fn themes() -> (Theme, Theme) {
    let mut light = Theme::light()
        .with_base_color(BaseColor::Stone)
        .with_accent(Color::hex(0x0B746B))
        .with_font_size(14.0)
        .with_radius(9.0);
    light.background = Color::hex(0xF3F1EC);
    light.surface = Color::hex(0xFFFEFB);
    light.muted = Color::hex(0xECE8E0);
    light.border = Color::hex(0xDCD6CC);
    light.border_strong = Color::hex(0xBFB7AA);
    light.muted_foreground = Color::hex(0x686158);
    light.foreground = Color::hex(0x211E1A);
    light.success = Color::hex(0x237756);
    light.warning = Color::hex(0xA46517);
    light.danger = Color::hex(0xB7453C);
    light.shadow = Color::hex(0x211E1A).alpha(0.16);
    light.disabled_opacity = 0.70;

    let mut dark = Theme::dark()
        .with_base_color(BaseColor::Stone)
        .with_accent(Color::hex(0x34B3A4))
        .with_font_size(14.0)
        .with_radius(9.0);
    dark.background = Color::hex(0x161513);
    dark.surface = Color::hex(0x201E1B);
    dark.muted = Color::hex(0x2A2723);
    dark.border = Color::hex(0x3A3630);
    dark.border_strong = Color::hex(0x544D44);
    dark.foreground = Color::hex(0xF1EDE5);
    dark.muted_foreground = Color::hex(0xADA69B);
    dark.accent = Color::hex(0x34B3A4);
    dark.accent_hover = Color::hex(0x4BC5B6);
    dark.accent_active = Color::hex(0x279589);
    dark.accent_foreground = Color::hex(0x08211E);
    dark.success = Color::hex(0x58BC97);
    dark.success_foreground = Color::hex(0x08221A);
    dark.warning = Color::hex(0xE3AE61);
    dark.warning_foreground = Color::hex(0x251A07);
    dark.danger = Color::hex(0xEF7D71);
    dark.danger_foreground = Color::hex(0x2B0B08);
    dark.shadow = Color::hex(0x000000).alpha(0.5);
    dark.disabled_opacity = 0.58;
    (light, dark)
}

pub fn sidebar_bg(theme: &Theme) -> Color {
    theme.background.mix(theme.foreground, 0.028)
}

pub fn inset_bg(theme: &Theme) -> Color {
    theme.background.mix(theme.foreground, 0.025)
}

pub fn live_bg(theme: &Theme) -> Color {
    live_color(theme).alpha(if theme.is_dark() { 0.15 } else { 0.11 })
}

pub fn accent_soft(theme: &Theme) -> Color {
    theme.accent.alpha(if theme.is_dark() { 0.16 } else { 0.11 })
}

/// Slightly lighter tint for small accent badges so their 12px accent-coloured
/// text stays above 4.5:1 on both themes (CPUI's built-in primary badge tint is
/// a bit too dark in the light world: measured 4.33:1).
pub fn accent_badge_bg(theme: &Theme) -> Color {
    theme.accent.alpha(if theme.is_dark() { 0.14 } else { 0.08 })
}
