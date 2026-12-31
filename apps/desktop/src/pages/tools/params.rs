//! Parameter controls shared by the workbench, manual tools and flow steps.
//! The owner provides its own editable values. The library is only written
//! on an explicit save or a confirmed management action.
use crate::widgets;
use bililiveloom_core::{Backend, flows::AppliedPreset, models::*};
use cpui::{IconName, Ui};

pub(crate) struct Library<'a> {
    pub store: &'a PresetStore,
    pub backend: &'a Backend,
    /// Set only for manual editors. A flow can create a copy, never
    /// overwrite or delete an existing shared preset.
    pub manage: bool,
}

#[derive(Default, Clone)]
struct SaveDraft {
    open: bool,
    name: String,
    error: String,
}

struct Choice<'a, T> {
    id: &'a str,
    name: &'a str,
    value: &'a T,
    compatible: bool,
}

fn picker<T: Clone + PartialEq>(
    ui: &mut Ui<'_>,
    label: &str,
    choices: &[Choice<'_, T>],
    bound: &mut Option<AppliedPreset<T>>,
    value: &mut T,
) -> bool {
    let mut id = bound.as_ref().map(|p| p.id.clone()).unwrap_or_default();
    let current = choices.iter().find(|c| c.id == id);
    let mut options = vec![(String::new(), "自定义参数".to_owned())];
    for c in choices.iter().filter(|c| c.compatible) {
        let mut name = c.name.to_owned();
        if choices
            .iter()
            .any(|other| other.id != c.id && other.name == c.name)
        {
            name.push_str(&format!(" · {}", c.id.chars().take(8).collect::<String>()));
        }
        if let Some(applied) = bound.as_ref().filter(|p| p.id == c.id) {
            if applied.snapshot != *value {
                name.push_str(" · 已修改");
            }
        }
        options.push((c.id.to_owned(), name));
    }
    let available = options.len() > 1;
    if let Some(p) = bound.as_ref() {
        match current {
            None => options.push((p.id.clone(), format!("{} · 已保存的自定义参数", p.name))),
            Some(c) if !c.compatible => {
                options.push((p.id.clone(), format!("{} · 保留原参数", p.name)))
            }
            _ => {}
        }
    }
    let mut apply = false;
    ui.field(label).children(|ui| {
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            apply = ui
                .select(&mut id, &options)
                .aria_label(label)
                .w_fill()
                .disabled(options.len() == 1)
                .changed();
            if current.is_some_and(|c| c.compatible)
                && ui.button("重新套用").outline().small().clicked()
            {
                apply = true;
            }
        });
    });
    if !available {
        widgets::hint(
            ui,
            if choices.is_empty() {
                "暂无预设，可将当前参数另存为预设。"
            } else {
                "此工具需要重新编码，已排除仅复制码流的预设。"
            },
        );
    }
    if let (Some(old), Some(new)) = (bound.as_ref(), current) {
        if !new.compatible {
            widgets::hint(ui, "预设现为复制码流，已保留套用时的参数。");
        } else if old.snapshot != *new.value {
            widgets::hint(ui, "共享预设已更新，当前参数未变。重新套用会替换本地修改。");
        } else if old.name != new.name {
            widgets::hint(ui, format!("该预设原名「{}」，当前参数未变。", old.name));
        }
    }
    if !apply {
        return false;
    }
    if id.is_empty() {
        *bound = None;
        return false;
    }
    if let Some(c) = choices.iter().find(|c| c.id == id && c.compatible) {
        value.clone_from(c.value);
        *bound = Some(AppliedPreset {
            id,
            name: c.name.to_owned(),
            snapshot: value.clone(),
        });
        return true;
    }
    false
}

fn preset<T: Clone + PartialEq>(
    ui: &mut Ui<'_>,
    label: &str,
    choices: &[Choice<'_, T>],
    bound: &mut Option<AppliedPreset<T>>,
    value: &mut T,
    save: impl Fn(&str, T) -> Result<String, String>,
    delete: Option<impl Fn(&str) -> Result<(), String>>,
) -> bool {
    ui.key(label, |ui| {
        let applied = picker(ui, label, choices, bound, value);
        let mut draft = ui.local("save", SaveDraft::default);
        let live = choices
            .iter()
            .find(|c| bound.as_ref().is_some_and(|p| p.id == c.id));
        let mut save_name = None;
        ui.flow().w_fill().items_center().gap(8).children(|ui| {
            if ui
                .button(if choices.is_empty() {
                    "新建预设"
                } else {
                    "另存为预设"
                })
                .icon(IconName::Plus)
                .outline()
                .small()
                .clicked()
            {
                draft.open = true;
                draft.error.clear();
            }
            if let (Some(c), Some(delete)) = (live, delete) {
                let remove = ("preset.remove", label, c.id);
                let overwrite = ("preset.overwrite", label, c.id);
                if c.compatible
                    && choices.iter().filter(|other| other.name == c.name).count() == 1
                    && ui.button("覆盖所选预设").ghost().small().clicked()
                {
                    ui.open_dialog(overwrite);
                }
                if ui
                    .button("删除所选预设")
                    .ghost()
                    .small()
                    .aria_label("删除所选预设")
                    .icon(IconName::Trash)
                    .icon_only()
                    .tooltip("删除所选预设")
                    .clicked()
                {
                    ui.open_dialog(remove);
                }
                if ui
                    .alert_dialog(overwrite, format!("覆盖共享预设「{}」？", c.name))
                    .description("以后套用该预设将使用当前参数。已有流程保留原参数。")
                    .cancel("取消")
                    .confirm("覆盖")
                    .danger()
                    .confirmed()
                {
                    save_name = Some(c.name.to_owned());
                }
                if ui
                    .alert_dialog(remove, format!("删除共享预设「{}」？", c.name))
                    .description("已有流程保留原参数。")
                    .cancel("取消")
                    .confirm("删除")
                    .danger()
                    .confirmed()
                {
                    match delete(c.id) {
                        Ok(()) => {
                            *bound = None;
                            draft = SaveDraft::default();
                        }
                        Err(e) => draft.error = e,
                    }
                }
            }
        });
        if draft.open {
            let mut duplicate = false;
            ui.row().w_fill().items_center().gap(6).children(|ui| {
                if ui
                    .text_input(&mut draft.name)
                    .placeholder("新预设名称")
                    .aria_label("新预设名称")
                    .max_length(40)
                    .w_fill()
                    .changed()
                {
                    draft.error.clear();
                }
                let name = draft.name.trim();
                duplicate = choices.iter().any(|c| c.name == name);
                if ui
                    .button("保存")
                    .primary()
                    .small()
                    .disabled(name.is_empty() || duplicate)
                    .clicked()
                {
                    save_name = Some(name.to_owned());
                }
                if ui.button("取消").outline().small().clicked() {
                    draft = SaveDraft::default();
                }
            });
            if duplicate {
                widgets::inline_error(ui, "已有同名预设，请换一个名称。");
            }
        }
        if let Some(name) = save_name {
            match save(&name, value.clone()) {
                Ok(id) => {
                    *bound = Some(AppliedPreset {
                        id,
                        name,
                        snapshot: value.clone(),
                    });
                    draft = SaveDraft::default();
                }
                Err(e) => draft.error = e,
            }
        }
        if !draft.error.is_empty() {
            widgets::inline_error(ui, &draft.error);
        }
        ui.local_mut("save", SaveDraft::default, |saved| *saved = draft);
        applied
    })
}

impl Library<'_> {
    pub fn encode(
        &self,
        ui: &mut Ui<'_>,
        bound: &mut Option<AppliedPreset<EncodeOptions>>,
        value: &mut EncodeOptions,
        allow_copy: bool,
    ) {
        let choices = self
            .store
            .encodes
            .iter()
            .map(|p| Choice {
                id: &p.id,
                name: &p.name,
                value: &p.encode,
                compatible: allow_copy || !p.encode.encoder.is_copy(),
            })
            .collect::<Vec<_>>();
        preset(
            ui,
            "编码预设",
            &choices,
            bound,
            value,
            |name, v| self.backend.save_encode_preset(name, v).map(|p| p.id),
            self.manage
                .then_some(|id: &str| self.backend.delete_encode_preset(id)),
        );
        widgets::encode_fields(ui, value, allow_copy);
    }

    pub fn danmaku(
        &self,
        ui: &mut Ui<'_>,
        bound: &mut Option<AppliedPreset<DanmakuOptions>>,
        value: &mut DanmakuOptions,
    ) {
        let choices = self
            .store
            .danmakus
            .iter()
            .map(|p| Choice {
                id: &p.id,
                name: &p.name,
                value: &p.options,
                compatible: true,
            })
            .collect::<Vec<_>>();
        preset(
            ui,
            "弹幕预设",
            &choices,
            bound,
            value,
            |name, v| self.backend.save_danmaku_preset(name, v).map(|p| p.id),
            self.manage
                .then_some(|id: &str| self.backend.delete_danmaku_preset(id)),
        );
        widgets::danmaku_fields(ui, value);
    }

    pub fn upload(
        &self,
        ui: &mut Ui<'_>,
        bound: &mut Option<AppliedPreset<UploadTemplate>>,
        value: &mut UploadTemplate,
    ) -> bool {
        // Compare reusable fields only. Library metadata and the manual cover
        // editor's crop settings do not belong to the step's UploadSpec.
        let templates = self
            .store
            .uploads
            .iter()
            .cloned()
            .map(|mut p| {
                p.id.clear();
                p.name.clear();
                p.created_at = Default::default();
                p.cover_ratio = 0;
                p.cover_fit = 0;
                p.no_reprint &= p.copyright == 1;
                p
            })
            .collect::<Vec<_>>();
        let choices = self
            .store
            .uploads
            .iter()
            .zip(&templates)
            .map(|(p, v)| Choice {
                id: &p.id,
                name: &p.name,
                value: v,
                compatible: true,
            })
            .collect::<Vec<_>>();
        preset(
            ui,
            "投稿预设",
            &choices,
            bound,
            value,
            |name, v| self.backend.save_upload_template(name, v).map(|p| p.id),
            None::<fn(&str) -> Result<(), String>>,
        )
    }
}

pub(crate) fn upload_transfer(ui: &mut Ui<'_>, line: &mut String, limit: &mut u32) {
    ui.grid(230.).w_fill().gap(12).children(|ui| {
        let mut lines = vec![(String::new(), "自动（不传 --line）")];
        lines.extend(UPLOAD_LINES.iter().map(|&name| (name.to_owned(), name)));
        ui.field("上传线路（可选）").children(|ui| {
            ui.select(line, &lines).w_fill();
        });
        ui.field("单文件并发上传数（1–16，默认 3）").children(|ui| {
            ui.number_input(limit, 1..=16).w_fill();
        });
    });
}

pub(crate) fn repair(ui: &mut Ui<'_>, engine: &mut RepairEngine) {
    ui.field("修复引擎").children(|ui| {
        ui.select(engine, &RepairEngine::ALL).w_fill();
    });
    widgets::hint(
        ui,
        "录播姬使用内嵌库，mesio 调用 mesio CLI --fix。仅支持 FLV 输入和输出，修复可能产生多个有序分段。",
    );
}

pub(crate) fn reencode(ui: &mut Ui<'_>, enabled: &mut bool, clip: bool) -> bool {
    let changed = ui
        .switch(
            enabled,
            if clip {
                "精确切片（重新编码）"
            } else {
                "重新编码（不同编码、分辨率或帧率时使用）"
            },
        )
        .changed();
    if !*enabled {
        widgets::hint(
            ui,
            if clip {
                "快切复制码流，起点可能提前到附近的关键帧。需要更精确的边界时请启用重新编码。"
            } else {
                "按输入顺序拼接，直接合并需要兼容的视频与音频流。"
            },
        );
    }
    changed
}

pub(crate) fn audio(ui: &mut Ui<'_>, format: &mut AudioFormat, bitrate: &mut Option<u32>) -> bool {
    let old = *format;
    ui.field("音频格式").children(|ui| {
        ui.select(format, &AudioFormat::ALL).w_fill();
    });
    if old != *format {
        *bitrate = audio_bitrate(*format, *bitrate);
    }
    if let Some((lo, hi)) = format.bitrate_bounds() {
        let mut specific = bitrate.is_some();
        if ui.switch(&mut specific, "指定音频码率").changed() {
            *bitrate = specific.then(|| format.default_bitrate());
        }
        if let Some(kbps) = bitrate {
            ui.field("码率（kbps）").children(|ui| {
                ui.number_input(kbps, lo..=hi).w_fill();
            });
        } else {
            widgets::hint(ui, format!("默认 {} kbps", format.default_bitrate()));
        }
    }
    old != *format
}

pub(crate) fn audio_bitrate(format: AudioFormat, bitrate: Option<u32>) -> Option<u32> {
    format
        .bitrate_bounds()
        .and_then(|(lo, hi)| bitrate.map(|b| b.clamp(lo, hi)))
}

pub(crate) fn dimensions(ui: &mut Ui<'_>, width: &mut u32, duration: &mut f64) {
    ui.grid(250.).w_fill().gap(10).children(|ui| {
        ui.field("宽度（像素）").children(|ui| {
            ui.number_input(width, 100..=8000).step(10).w_fill();
        });
        ui.field("素材总时长（秒）").children(|ui| {
            ui.number_input(duration, 0.001..=604800.)
                .decimals(6)
                .w_fill();
        });
    });
}

pub(crate) fn subtitle(ui: &mut Ui<'_>, offset: &mut f64, fonts_dir: &mut String, key: &str) {
    ui.grid(250.).w_fill().gap(12).children(|ui| {
        ui.field("字幕时间偏移（秒，正数延后）").children(|ui| {
            ui.number_input(offset, -3600.0..=3600.0)
                .decimals(6)
                .step(0.1)
                .w_fill();
        });
        ui.field("字体目录（可选）").children(|ui| {
            if let Some(file) = ui.file_dialog_result(key).and_then(|files| files.first()) {
                *fonts_dir = file.to_string_lossy().into_owned();
            }
            widgets::path_picker(
                ui,
                fonts_dir,
                "留空使用系统字体",
                key,
                cpui::FileDialog::open_folder().title("选择字体目录"),
                "选择字体目录",
            );
        });
    });
}

pub(crate) fn trim(ui: &mut Ui<'_>, start: &mut f64, duration: &mut Option<f64>) {
    ui.grid(320.).w_fill().gap(10).children(|ui| {
        ui.field("起点（秒）").children(|ui| {
            ui.number_input(start, 0.0..=604800.).decimals(6).w_fill();
        });
        ui.field("时长（秒）").children(|ui| {
            let mut limited = duration.is_some();
            if ui.switch(&mut limited, "指定时长").changed() {
                *duration = limited.then_some(60.0);
            }
            if let Some(seconds) = duration {
                ui.number_input(seconds, 0.000001..=604800.0)
                    .decimals(6)
                    .w_fill();
            } else {
                widgets::hint(ui, "直到视频结束");
            }
        });
    });
}

fn color(ui: &mut Ui<'_>, label: &str, value: &mut String) {
    ui.field(label).children(|ui| {
        ui.row().w_fill().items_center().gap(6).children(|ui| {
            widgets::color_swatch(ui, value);
            ui.text_input(value).w_fill().placeholder("#RRGGBB");
        });
    });
}

pub(crate) fn hot(
    ui: &mut Ui<'_>,
    height: &mut u32,
    interval: &mut f64,
    line: &mut String,
    fill: &mut String,
    overlay: bool,
) {
    ui.grid(320.).w_fill().gap(10).children(|ui| {
        ui.field("单层高度（像素）").children(|ui| {
            ui.number_input(height, 20..=if overlay { 300 } else { 1000 })
                .w_fill();
        });
        ui.field("采样间隔（秒）").children(|ui| {
            let range = if overlay { 0.5..=600.0 } else { 0.1..=3600.0 };
            ui.number_input(interval, range).decimals(1).w_fill();
        });
        color(ui, "未播颜色", line);
        color(ui, "已播颜色", fill);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use bililiveloom_core::flows::{Action, Flow};
    use cpui::{Context, Key, Offscreen, Theme};

    struct App {
        flow: Flow,
        index: usize,
        choices: Vec<EncodePreset>,
    }

    impl cpui::App for App {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let step = &mut self.flow.steps[self.index];
            let Action::Task(task) = &mut step.action else {
                panic!()
            };
            let TaskSpec::Transcode(spec) = task.as_mut() else {
                panic!()
            };
            let choices = self
                .choices
                .iter()
                .map(|p| Choice {
                    id: &p.id,
                    name: &p.name,
                    value: &p.encode,
                    compatible: !p.encode.encoder.is_copy(),
                })
                .collect::<Vec<_>>();
            ui.key(&step.id, |ui| {
                picker(
                    ui,
                    "编码预设",
                    &choices,
                    &mut step.presets.encode,
                    &mut spec.encode,
                );
            });
        }
    }

    impl App {
        fn value(&mut self) -> &mut EncodeOptions {
            let Action::Task(task) = &mut self.flow.steps[self.index].action else {
                panic!()
            };
            let TaskSpec::Transcode(spec) = task.as_mut() else {
                panic!()
            };
            &mut spec.encode
        }
    }

    #[test]
    fn actual_select_survives_reload_reorder_edits_and_deletion() {
        let mut flow = Flow::new("预设选择");
        flow.add(Some(TaskKind::Transcode));
        flow.add(Some(TaskKind::Transcode));
        let mut app = App {
            flow,
            index: 0,
            choices: [("copy", 0), ("a", 25), ("b", 60)]
                .into_iter()
                .map(|(id, fps)| {
                    let mut encode = EncodeOptions {
                        fps,
                        ..Default::default()
                    };
                    if fps == 0 {
                        encode.encoder = Encoder::Copy;
                    }
                    EncodePreset {
                        id: id.into(),
                        name: "同名".into(),
                        encode,
                        created_at: Default::default(),
                    }
                })
                .collect(),
        };
        let mut ctx = Context::new(Theme::light());
        let mut target = Offscreen::new(560., 300., 1.).unwrap();
        let mut draw = |app: &mut App, key| {
            if let Some(key) = key {
                ctx.input.push_key(key);
            }
            for _ in 0..3 {
                ctx.frame(&mut target, app);
            }
        };
        draw(&mut app, None);
        draw(&mut app, Some(Key::Tab));
        draw(&mut app, Some(Key::Down));
        assert_eq!(app.value().fps, 25);
        assert_eq!(app.flow.steps[0].presets.encode.as_ref().unwrap().id, "a");
        app.value().fps = 48;
        app.index = 1;
        draw(&mut app, None);
        draw(&mut app, Some(Key::Tab));
        draw(&mut app, Some(Key::Down));
        draw(&mut app, Some(Key::Down));
        assert_eq!(app.value().fps, 60);
        app.flow = serde_json::from_slice(&serde_json::to_vec(&app.flow).unwrap()).unwrap();
        app.choices.reverse();
        app.choices[1].name = "改名".into();
        app.choices[1].encode.fps = 30;
        app.index = 0;
        draw(&mut app, None);
        assert_eq!(app.value().fps, 48);
        assert_eq!(
            app.flow.steps[0]
                .presets
                .encode
                .as_ref()
                .unwrap()
                .snapshot
                .fps,
            25
        );
        draw(&mut app, Some(Key::Tab));
        draw(&mut app, Some(Key::Tab));
        draw(&mut app, Some(Key::Enter));
        assert_eq!(app.value().fps, 30);
        assert_eq!(
            app.flow.steps[0].presets.encode.as_ref().unwrap().name,
            "改名"
        );
        app.choices.clear();
        draw(&mut app, None);
        assert_eq!(app.value().fps, 30);
        app.index = 1;
        draw(&mut app, None);
        assert_eq!(app.value().fps, 60);
    }
}
