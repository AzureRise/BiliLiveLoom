//! Use the manual builders as the reference. Drop only the bound inputs,
//! copy the step in the editor, reload the draft, then rebind via simulation.
use super::*;
use crate::forms::{CreateForm, PublishForm, ToolsForm, ToolsTab};
use bililiveloom_core::{
    flows::{Action, Planned, Segment},
    models::*,
};
use std::path::Path;

fn compare(expected: TaskSpec) {
    let mut flow = Flow::new("参数对照");
    let mut selected = flow.add(Some(expected.kind()));
    let step = &mut flow.steps[0];
    let mut template = expected.clone();
    match &mut template {
        TaskSpec::Transcode(s) => s.input.clear(),
        TaskSpec::Burn(s) => {
            s.input.clear();
            s.subtitle.clear();
        }
        TaskSpec::AudioExtract(s) => s.input.clear(),
        TaskSpec::DanmakuConvert(s) => s.input.clear(),
        TaskSpec::Repair(s) => s.input.clear(),
        TaskSpec::HotProgress(s) => s.input.clear(),
        TaskSpec::Clip(s) => s.input.clear(),
        TaskSpec::Merge(s) => {
            s.inputs.clear();
            step.inputs.push(Input::File("第二段.flv".into()));
        }
        TaskSpec::Download(_) => {}
        TaskSpec::Upload(s) => {
            s.files.clear();
            step.inputs = vec![Input::File("成片.mp4".into())];
        }
        TaskSpec::Sync(s) => s.source.clear(),
        TaskSpec::Webdav(s) => s.source.clear(),
    }
    step.action = Action::Task(Box::new(template));
    edit(&mut flow, &mut selected, Edit::Copy(0)).unwrap();
    let restored: Flow = serde_json::from_slice(&serde_json::to_vec(&flow).unwrap()).unwrap();
    assert_eq!(restored, flow);
    let step = restored.step(&selected).unwrap();
    let result = step
        .prepare(
            &Default::default(),
            &[Segment::example("原片.flv", true)],
            42,
            Path::new(""),
            true,
            None,
        )
        .unwrap_or_else(|e| panic!("{:?}: {e}", expected.kind()));
    let Planned::Start(tasks) = result else {
        panic!("unexpected skip")
    };
    assert_eq!(tasks, [Action::Task(Box::new(expected))]);
}

#[test]
fn manual_media_parameters_survive_copy_reload_and_simulation() {
    let settings = Settings::for_dir(Path::new("未创建"));
    let mut tool = ToolsForm::new(&settings);
    tool.repair_engine = RepairEngine::Mesio;
    tool.encode.resolution = Some([1280, 720]);
    tool.encode.fps = 50;
    tool.audio_format = AudioFormat::Opus;
    tool.audio_bitrate = Some(128);
    tool.trim_start = 12.25;
    tool.trim_duration = Some(32.75);
    tool.danmaku.opacity = 117;
    tool.danmaku.blacklist = "测试屏蔽词".into();
    tool.hot_width = 1664;
    tool.hot_duration = 93.125;
    tool.clip_start = 17.25;
    tool.clip_duration = 134.75;
    tool.clip_reencode = true;
    tool.clip_encode = tool.encode.clone();
    tool.merge_inputs = vec!["原片.flv".into(), "第二段.flv".into()];
    tool.merge_reencode = true;
    tool.merge_encode = tool.encode.clone();
    for (tab, input, output) in [
        (ToolsTab::Transcode, "原片.flv", "转码.mkv"),
        (ToolsTab::Repair, "原片.flv", "修复.flv"),
        (ToolsTab::Audio, "原片.flv", "音频.opus"),
        (ToolsTab::Clip, "原片.flv", "切片.mp4"),
        (ToolsTab::Merge, "原片.flv", "合并.mp4"),
        (ToolsTab::Danmaku, "原片.xml", "弹幕.ass"),
        (ToolsTab::HotProgress, "原片.xml", "进度.png"),
    ] {
        tool.tab = tab;
        compare(
            tool.build_for_input(input.into(), output.into(), false)
                .unwrap(),
        );
    }
    let mut burn = CreateForm::new(&settings);
    burn.video = "原片.flv".into();
    burn.subtitle = "原片.xml".into();
    burn.output = "成片.mp4".into();
    burn.encode = tool.encode;
    burn.danmaku = tool.danmaku;
    burn.subtitle_offset = -2.25;
    burn.trim_enabled = true;
    burn.trim_start = 3.;
    burn.trim_duration = 117.;
    burn.burn_hot_progress = true;
    burn.burn_hot_progress_height = 35;
    compare(TaskSpec::Burn(burn.burn_spec()));
}

#[test]
fn manual_transfer_parameters_survive_copy_reload_and_simulation() {
    let settings = Settings::for_dir(Path::new("未创建"));
    let mut form = PublishForm::new(&settings);
    form.download_quality = 3;
    form.download_url = "https://www.bilibili.com/video/BV1GJ411x7h7".into();
    form.download_pages = "1-3".into();
    form.download_dir = "下载".into();
    compare(TaskSpec::Download(form.download_spec()));

    form.upload_files = vec!["成片.mp4".into()];
    form.upload_title = "周末录播".into();
    form.upload_tid = 171;
    form.upload_tags = "夜谈,录播".into();
    form.upload_account = "demo".into();
    form.upload_only_self = true;
    form.upload_up_close_danmu = true;
    form.upload_post.comment = "本期目录".into();
    compare(TaskSpec::Upload(form.upload_spec()));

    form.sync_sources = vec!["原片.flv".into()];
    for target in [
        SynchronizerTarget::Local {
            directory: "归档".into(),
            recursive: false,
            conflict: SyncConflict::Rename,
        },
        SynchronizerTarget::WebDav {
            base_url: "https://example.invalid/archive".into(),
            username: "demo".into(),
            credential_id: Some(new_id()),
            remote_dir: "周末".into(),
            recursive: false,
            skip_existing: true,
        },
    ] {
        form.select_synchronizer(&SynchronizerPreset {
            id: "demo".into(),
            name: "备份".into(),
            target,
        });
        compare(form.sync_task().unwrap());
    }
}

struct PickerApp {
    flow: Flow,
    selected: String,
    open: bool,
    query: String,
    bounds: [cpui::Rect; 2],
}

impl cpui::App for PickerApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        ui.column().w_fill().children(|ui| {
            list(ui, &self.flow, &mut self.selected);
        });
        picker(ui, &mut self.flow, &mut self.selected);
        let key = ("flow.tools", &self.flow.id);
        self.open = ui.is_dialog_open(key);
        self.query = ui.local(key, String::new);
        self.bounds = ui.local("picker.bounds", Default::default);
    }
}

#[test]
fn picker_cancel_hit_area_close_escape_ime_and_filtered_add() {
    let mut flow = Flow::new("弹窗测试");
    let selected = flow.add(Some(TaskKind::Repair));
    let mut app = PickerApp {
        flow: flow.clone(),
        selected: selected.clone(),
        open: false,
        query: String::new(),
        bounds: Default::default(),
    };
    let mut ctx = cpui::Context::new(cpui::Theme::light());
    let mut target = cpui::Offscreen::new(800., 540., 1.).unwrap();
    let mut now = std::time::Instant::now();
    let mut draw = |ctx: &mut cpui::Context, app: &mut PickerApp, key| {
        if let Some(key) = key {
            ctx.input.push_key(key);
        }
        for _ in 0..3 {
            now += std::time::Duration::from_millis(160);
            ctx.input.time = Some(now);
            ctx.frame(&mut target, app);
        }
    };
    draw(&mut ctx, &mut app, None);
    draw(&mut ctx, &mut app, Some(Key::Tab));
    for i in 0..5 {
        draw(&mut ctx, &mut app, Some(Key::Enter));
        assert!(app.open, "open attempt {i}");
        assert!(app.query.is_empty());
        if i == 2 {
            ctx.set_theme(cpui::Theme::dark());
            ctx.set_zoom(1.25);
            ctx.input.pointer = Some((320., 195.));
            ctx.input.scroll = -800.;
        } else {
            ctx.input
                .text
                .push_str(if i == 1 { "无此工具" } else { "WebDAV" });
        }
        draw(&mut ctx, &mut app, None);
        if i != 2 {
            assert!(!app.query.is_empty(), "search should have initial focus");
        }
        if i == 4 {
            draw(&mut ctx, &mut app, Some(Key::Tab));
            draw(&mut ctx, &mut app, Some(Key::Enter));
            assert_eq!(app.flow.steps.len(), 2);
            assert_eq!(app.flow.steps[1].action.kind(), Some(TaskKind::Sync));
            assert_eq!(app.selected, app.flow.steps[1].id);
            assert!(!app.open);
            break;
        }
        if i == 3 {
            ctx.input.preedit = "zhong".into();
            draw(&mut ctx, &mut app, Some(Key::Escape));
            assert!(app.open);
            ctx.input.preedit.clear();
            draw(&mut ctx, &mut app, Some(Key::Escape));
        } else {
            let button = app.bounds[usize::from(i != 0)];
            assert!(button.w > 0. && button.h >= 28.);
            assert!(button.y >= 0. && button.y + button.h <= if i == 2 { 432. } else { 540. });
            let point = (
                button.x + if i == 2 { 5. } else { button.w / 2. },
                button.y + button.h / 2.,
            );
            ctx.input.pointer = Some(point);
            ctx.input.pressed = true;
            ctx.input.down = true;
            draw(&mut ctx, &mut app, None);
            ctx.input.pointer = Some(point);
            ctx.input.down = false;
            ctx.input.released = true;
            draw(&mut ctx, &mut app, None);
        }
        assert!(!app.open, "dismiss attempt {i}");
        assert!(app.query.is_empty());
        assert_eq!(app.selected, selected);
        assert_eq!(app.flow, flow);
    }
}
