use super::{DesktopApp, IconName, Ui, argus_row, switch_row};
use bililiveloom_core::{backend::TaskCategory, models::*};

pub(super) fn appearance(s: &mut Settings, ui: &mut Ui<'_>) {
    ui.column().w_fill().gap(10).children(|ui| {
        ui.row().w_fill().items_center().children(|ui| {
            ui.text("个性化").text_size(17.0).font_semibold();
            ui.spacer();
            if ui.button("还原默认外观").ghost().small().clicked() {
                let default = Settings::default();
                s.appearance = default.appearance;
                s.accent = default.accent;
                s.font_size = default.font_size;
                s.density = default.density;
                s.show_room_covers = default.show_room_covers;
                s.compact_room_cards = default.compact_room_cards;
                s.high_contrast = default.high_contrast;
                s.reduce_motion = default.reduce_motion;
            }
        });
        argus_row(ui, IconName::Palette, "外观", "", |ui| {
            ui.select(&mut s.appearance, &AppearancePref::ALL).w(168);
        });
        argus_row(ui, IconName::Palette, "强调色", "", |ui| {
            ui.select(
                &mut s.accent,
                &[
                    (AccentPref::Blue, "蓝色"),
                    (AccentPref::Jade, "松绿"),
                    (AccentPref::Violet, "紫色"),
                ],
            )
            .w(168);
        });
        argus_row(ui, IconName::Monitor, "字号", "", |ui| {
            ui.select(
                &mut s.font_size,
                &[(13_u8, "13"), (14, "14 · 默认"), (16, "16"), (18, "18")],
            )
            .w(168);
        });
        argus_row(ui, IconName::Layers, "界面密度", "", |ui| {
            ui.select(
                &mut s.density,
                &[
                    (DensityPref::Compact, "紧凑"),
                    (DensityPref::Normal, "标准"),
                    (DensityPref::Spacious, "宽松"),
                ],
            )
            .w(168);
        });
        switch_row(ui, IconName::Layers, "紧凑房间卡片", &mut s.compact_room_cards);
        switch_row(ui, IconName::Video, "显示房间封面", &mut s.show_room_covers);
        switch_row(ui, IconName::Monitor, "增强对比度", &mut s.high_contrast);
        switch_row(ui, IconName::Monitor, "减少动效", &mut s.reduce_motion);
    });
}

/// Hold raw input outside the autosaved settings. A partial "1" in "17"
/// must not lower the queue cap while the user types.
#[derive(Default)]
pub(crate) struct QueueTotalEditor {
    raw: Option<String>,
    invalid: bool,
}

impl QueueTotalEditor {
    pub(crate) fn submit(&mut self, value: &mut i32) {
        let Some(raw) = &self.raw else { return };
        let parsed = raw.trim().parse::<i32>().ok()
            .filter(|&n| queue_total_limit(n).is_ok());
        if let Some(n) = parsed {
            *value = n;
            *self = Self::default();
        } else {
            self.invalid = true;
        }
    }

    fn step(&mut self, value: &mut i32, delta: i32) {
        self.submit(value);
        *value = match (*value, delta) {
            (-1, 1) => 1,
            (1, -1) => -1,
            (n, d) => (n + d).clamp(-1, 16),
        };
        *self = Self::default();
    }

    fn show(&mut self, ui: &mut Ui<'_>, value: &mut i32) {
        if self.invalid {
            let danger = ui.theme().danger;
            ui.text("填 -1 或 1–16").text_sm().text_color(danger);
        } else if self.raw.is_none() && *value == -1 {
            ui.text("不限").text_sm().muted();
        }
        let gap = ui.theme().spacing / 2.0;
        ui.row().gap(gap).items_center().children(|ui| {
            let mut text = self.raw.clone().unwrap_or_else(|| value.to_string());
            let response = ui.text_input(&mut text).w(136).aria_label("队列总并发").response();
            if response.changed() {
                self.raw = Some(text);
                self.invalid = false;
            }
            if response.submitted() || response.lost_focus() {
                self.submit(value);
            }
            for (label, icon, delta, end) in [
                ("减少队列总并发", IconName::Minus, -1, -1),
                ("增加队列总并发", IconName::Plus, 1, 16),
            ] {
                if ui.button(label).icon(icon).icon_only().tooltip(label).aria_label(label)
                    .disabled(*value == end && self.raw.is_none()).clicked()
                {
                    self.step(value, delta);
                }
            }
        });
    }
}

pub(super) fn performance(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let s = &mut app.settings.draft;
    ui.column().w_fill().gap(10).children(|ui| {
        ui.text("任务并发").text_size(17.0).font_semibold();
        argus_row(ui, IconName::Layers, "队列总并发", "", |ui| {
            app.settings.queue_total.show(ui, &mut s.max_concurrent);
        });
        for category in TaskCategory::ALL {
            let note = match category {
                TaskCategory::Encode => "含试编码、精确切片和重编码合并",
                TaskCategory::Sync => "本地和 WebDAV 共用",
                TaskCategory::Upload => "单文件分片数在投稿页设置",
                TaskCategory::Download => "手动和订阅下载共用",
                TaskCategory::Other => "修复、快切、封装和音频等",
            };
            let value = match category {
                TaskCategory::Encode => &mut s.max_concurrent_encode,
                TaskCategory::Sync => &mut s.max_concurrent_sync,
                TaskCategory::Upload => &mut s.max_concurrent_upload,
                TaskCategory::Download => &mut s.max_concurrent_download,
                TaskCategory::Other => &mut s.max_concurrent_other,
            };
            argus_row(ui, IconName::Zap, category.label(), "", |ui| {
                ui.number_input(value, 1_usize..=16).w(136).aria_label(category.label()).tooltip(note);
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_switch_and_signed_stepper_update_once_and_reject_invalid_text() {
        use cpui::{Context, Key, Offscreen, Theme};

        #[derive(Default)]
        struct Form {
            editor: QueueTotalEditor,
            settings: Settings,
            toggles: usize,
        }
        impl cpui::App for Form {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w_fill().children(|ui| {
                    if switch_row(ui, IconName::Video, "仅录制音频", &mut self.settings.recorder_only_audio) {
                        self.toggles += 1;
                    }
                    argus_row(ui, IconName::Layers, "队列总并发", "", |ui| {
                        self.editor.show(ui, &mut self.settings.max_concurrent);
                    });
                });
            }
        }
        let mut form = Form::default();
        let mut ctx = Context::new(Theme::light());
        let mut target = Offscreen::new(580., 180., 1.).unwrap();
        let mut draw = |form: &mut Form, key, text: &str| {
            if let Some(key) = key { ctx.input.push_key(key); }
            ctx.input.text.push_str(text);
            for _ in 0..3 { ctx.frame(&mut target, form); }
        };
        draw(&mut form, None, "");
        draw(&mut form, Some(Key::Tab), "");
        draw(&mut form, Some(Key::Space), "");
        assert_eq!(form.toggles, 1);
        draw(&mut form, Some(Key::Tab), "");
        draw(&mut form, Some(Key::SelectAll), "");
        draw(&mut form, None, "17");
        draw(&mut form, Some(Key::Enter), "");
        assert!(form.editor.invalid);
        assert_eq!(form.settings.max_concurrent, -1);
        assert_eq!(form.toggles, 1);
    }

    #[test]
    fn queue_stepper_skips_zero_and_stops_at_both_ends() {
        let mut editor = QueueTotalEditor::default();
        let mut value = -1;
        for expected in (1..=16).chain([16]) {
            editor.step(&mut value, 1);
            assert_eq!(value, expected);
        }
        for expected in (1..16).rev().chain([-1, -1]) {
            editor.step(&mut value, -1);
            assert_eq!(value, expected);
        }
    }

    #[test]
    fn invalid_or_partial_input_never_changes_the_saved_limit() {
        let mut editor = QueueTotalEditor::default();
        let mut value = 5;
        for raw in ["", "-", "0", "-2", "17", "1.5", "x", "9999999999999999999"] {
            editor.raw = Some(raw.into());
            editor.submit(&mut value);
            assert_eq!(value, 5);
            assert!(editor.invalid);
            assert_eq!(editor.raw.as_deref(), Some(raw));
        }
        for expected in [-1, 1, 16] {
            editor.raw = Some(expected.to_string());
            editor.submit(&mut value);
            assert_eq!(value, expected);
            assert!(!editor.invalid);
            assert!(editor.raw.is_none());
        }
    }
}
