//! Drafts survive tool switches. Export freezes the validated ranges and
//! enqueues ordinary Clip jobs, preserving their order for merge and upload.
use crate::app::{DesktopApp, Page};
use crate::async_rt::Payload;
use crate::forms::{ToolsForm, ToolsTab};
use crate::pages::media_batch::{self, BatchOutputs, ReportRow};
use crate::widgets;
use bililiveloom_core::clip_project::{self, MAX_SEGMENTS, Project, Segment, Video, micros, seconds};
use bililiveloom_core::{Backend, TaskSpec, TaskStatus, fsutil};
use cpui::{FileDialog, Shortcut, TableColumn, Ui};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct Editor {
    pub multi: bool,
    project: Project,
    selected: Option<usize>,
    input: String,
    video: Option<Video>,
    probe: Option<mpsc::Receiver<Result<Video, String>>>,
    adjacent: Option<PathBuf>,
    pending: Option<PathBuf>,
    notice: String,
    external: String,
    dirty: bool,
    common_only: bool,
    tracks_ok: bool,
    audio_selection: Option<bool>,
    changed: bool,
    needs_binding: bool,
    external_diff: String,
    next_check: Option<Instant>,
    undo: Vec<Vec<Segment>>,
    redo: Vec<Vec<Segment>>,
}

impl Editor {
    fn checkpoint(&mut self) {
        if self.undo.len() == 12 {
            self.undo.remove(0);
        }
        self.undo.push(self.project.segments.clone());
        self.redo.clear();
        self.dirty = true;
    }

    fn restore(&mut self, redo: bool) {
        let (from, to) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        if let Some(previous) = from.pop() {
            to.push(std::mem::replace(&mut self.project.segments, previous));
            self.selected = self
                .project
                .segments
                .len()
                .checked_sub(1)
                .map(|last| self.selected.unwrap_or(0).min(last));
            self.dirty = true;
        }
    }

    fn replace_project(&mut self, project: Project) {
        self.common_only = !matches!(project.version, 1 | 2);
        self.selected = (!project.segments.is_empty()).then_some(0);
        self.project = project;
        self.multi = true;
        self.dirty = false;
        self.changed = false;
        self.external_diff.clear();
        self.pending = None;
        self.next_check = None;
        self.undo.clear();
        self.redo.clear();
        self.notice.clear();
    }

    fn bind(&mut self, path: &str) {
        self.input = path.to_owned();
        self.needs_binding = false;
        self.video = None;
        self.tracks_ok = false;
        self.probe = None;
        self.adjacent = if path.is_empty() {
            None
        } else {
            let candidate = clip_project::adjacent(Path::new(path));
            candidate.is_file().then_some(candidate)
        };
    }
}

fn load(draft: &mut ToolsForm, backend: &Backend, path: &Path) -> Result<(), String> {
    let project = Project::load(path)?;
    let video = project.nearby_video();
    draft.input = video.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    draft.output.clear();
    draft.output_edited = false;
    draft.overwrite = false;
    draft.sync_output(backend);
    draft.clip_editor.replace_project(project);
    draft.clip_editor.bind(&draft.input);
    if draft.input.is_empty() {
        draft.clip_editor.notice = format!(
            "找不到工程视频「{}」，请选择“重新定位视频”。",
            draft.clip_editor.project.media_name
        );
    }
    Ok(())
}

fn request_load(draft: &mut ToolsForm, backend: &Backend, path: &Path) {
    if draft.clip_editor.dirty || draft.clip_editor.changed {
        draft.clip_editor.pending = Some(path.to_owned());
    } else if let Err(err) = load(draft, backend, path) {
        draft.clip_editor.notice = err;
    }
}

fn save(draft: &mut ToolsForm, path: &Path) -> Result<(), String> {
    let state = &mut draft.clip_editor;
    if draft.input.is_empty() {
        return Err("请先重新定位视频".into());
    }
    if state.needs_binding {
        return Err("请先重新定位视频，确认工程与素材的对应关系".into());
    }
    if let Some(video) = &state.video {
        video.file.verify()?;
    }
    state
        .project
        .save_copy(path, Path::new(&draft.input), state.common_only)?;
    let mut saved = Project::load(path)?;
    for (new, old) in saved.segments.iter_mut().zip(&state.project.segments) {
        new.enabled = old.enabled;
    }
    state.replace_project(saved);
    Ok(())
}

pub(crate) fn dialog_result(draft: &mut ToolsForm, backend: &Backend, key: &str, path: &Path) {
    match key {
        "clip.open" => request_load(draft, backend, path),
        "clip.save" => {
            if let Err(err) = save(draft, path) {
                draft.clip_editor.notice = err;
            }
        }
        "clip.editor" => draft.clip_editor.external = path.to_string_lossy().into_owned(),
        "clip.bind" => {
            draft.input = path.to_string_lossy().into_owned();
            draft.clip_editor.bind(&draft.input);
            draft.clip_editor.dirty = true;
            draft.clip_editor.notice.clear();
            draft.output_edited = false;
            draft.sync_output(backend);
        }
        _ => {}
    }
}

pub(super) fn sync_input(app: &mut DesktopApp) {
    let draft = &mut app.tools;
    if draft.input == draft.clip_editor.input {
        return;
    }
    if clip_project::is_project(Path::new(&draft.input)) {
        let path = PathBuf::from(&draft.input);
        draft.input.clone_from(&draft.clip_editor.input);
        draft.output_edited = false;
        draft.output.clear();
        draft.sync_output(&app.backend);
        request_load(draft, &app.backend, &path);
    } else {
        if !draft.clip_editor.project.segments.is_empty() {
            // A task re-open or a new dropped file must never implicitly bind
            // an old project to different content.
            draft.clip_editor.multi = false;
            draft.clip_editor.notice = "视频选择已变更。要继续使用原片段，请先重新定位视频，或新建工程。".into();
        }
        draft.clip_editor.bind(&draft.input);
        draft.clip_editor.needs_binding = !draft.clip_editor.project.segments.is_empty();
    }
}

fn launch_copy(draft: &mut ToolsForm) -> Result<(), String> {
    let path = fsutil::unique_path(&clip_project::adjacent(Path::new(&draft.input)));
    save(draft, &path)?;
    let program = draft.clip_editor.external.trim();
    if program.is_empty() {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::UI::Shell::ShellExecuteW;
            let name: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: the file is a newly saved .llc and name is a live, terminated string.
            let result = unsafe {
                ShellExecuteW(
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    name.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                )
            };
            if result as isize <= 32 {
                return Err("已另存工程，但系统没有打开它。请指定 LosslessCut 程序。".into());
            }
        }
        #[cfg(not(windows))]
        {
            let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
            std::process::Command::new(opener)
                .arg(&path)
                .spawn()
                .map_err(|err| err.to_string())?;
        }
    } else {
        if !Path::new(program).is_file() {
            return Err("指定的 LosslessCut 程序不存在".into());
        }
        std::process::Command::new(program)
            .arg(path)
            .spawn()
            .map_err(|e| format!("无法启动 LosslessCut：{e}"))?;
    }
    Ok(())
}

fn toolbar(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let draft = &mut app.tools;
    ui.flow().gap(6).items_center().children(|ui| {
        ui.switch(&mut draft.clip_editor.multi, "多段工程");
        if ui.button("打开工程").outline().small().clicked() {
            ui.show_file_dialog(
                "clip.open",
                FileDialog::open_file().filter("LosslessCut 工程", &["llc"]),
            );
        }
        if let Some(path) = draft.clip_editor.adjacent.clone() {
            if draft
                .clip_editor
                .project
                .source
                .as_ref()
                .is_none_or(|src| src.path != path)
                && ui
                    .button("打开同名工程")
                    .tooltip(path.display().to_string())
                    .ghost()
                    .small()
                    .clicked()
            {
                request_load(draft, &app.backend, &path);
            }
        }
        if ui.button("重新定位视频").ghost().small().clicked() {
            ui.show_file_dialog(
                "clip.bind",
                FileDialog::open_file().filter("视频", bililiveloom_core::media::VIDEO_EXTENSIONS),
            );
        }
        if !draft.clip_editor.project.segments.is_empty() && ui.button("新建工程").ghost().small().clicked() {
            ui.open_dialog("clip.new");
        }
    });
    if ui
        .alert_dialog("clip.new", "清空当前片段并新建工程？")
        .description("未另存的编辑会丢失，磁盘中的文件保持原样。")
        .cancel("取消")
        .confirm("新建")
        .confirmed()
    {
        let mut project = Project::default();
        project.version = 2;
        draft.clip_editor.replace_project(project);
        draft.clip_editor.bind(&draft.input);
    }
    if let Some(path) = draft.clip_editor.pending.clone() {
        ui.alert(format!("载入 {} 会替换当前片段。未另存的修改将丢失。", path.display()))
            .warning();
        ui.flow().gap(6).children(|ui| {
            if ui.button("放弃本地修改并载入").outline().small().clicked() {
                if let Err(err) = load(draft, &app.backend, &path) {
                    draft.clip_editor.notice = err;
                }
                draft.clip_editor.pending = None;
            }
            if ui.button("保留当前工程").ghost().small().clicked() {
                draft.clip_editor.pending = None;
            }
        });
    }
    if !draft.clip_editor.notice.is_empty() {
        widgets::inline_error(ui, &draft.clip_editor.notice);
    }
}

fn file_actions(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let draft = &mut app.tools;
    let state = &mut draft.clip_editor;
    if let Some(source) = &state.project.source {
        ui.text(format!(
            "v{} · {}{}",
            state.project.version,
            source.path.display(),
            if state.dirty { " · 已修改" } else { "" }
        ))
        .text_sm()
        .muted()
        .w_fill()
        .truncate();
        if state.next_check.is_none_or(|at| at <= Instant::now()) {
            let changed = source.verify().is_err();
            if changed && !state.changed {
                state.external_diff = match Project::load(&source.path) {
                    Ok(other) => {
                        let local = &state.project.segments;
                        let disk = &other.segments;
                        let modified = local
                            .iter()
                            .zip(disk)
                            .filter(|(a, b)| {
                                (a.start_us, a.end_us, &a.name, &a.tags) != (b.start_us, b.end_us, &b.name, &b.tags)
                            })
                            .count();
                        format!(
                            "与当前列表按位置比较，新增 {} 段，减少 {} 段，修改 {} 段。",
                            disk.len().saturating_sub(local.len()),
                            local.len().saturating_sub(disk.len()),
                            modified
                        )
                    }
                    Err(err) => err,
                };
            }
            state.changed = changed;
            state.next_check = Some(Instant::now() + Duration::from_secs(3));
        }
        ui.request_repaint_after(Duration::from_secs(3));
        let path = source.path.clone();
        if state.changed {
            ui.alert(format!(
                "外部工程有变化。{}可以重新载入，或把本地编辑另存为副本。",
                state.external_diff
            ))
            .warning();
        }
        if ui.button("重新载入磁盘版本").outline().small().clicked() {
            request_load(draft, &app.backend, &path);
        }
    }
    let state = &mut draft.clip_editor;
    if state.project.has_extensions() || state.common_only {
        widgets::hint(ui, "工程含扩展字段或未知版本。原件只读，另存时不保留注释和排版。");
        ui.switch(&mut state.common_only, "仅另存 v2 公共字段，忽略字幕等扩展");
    }
    let can_save = !draft.input.is_empty() && !state.project.segments.is_empty();
    ui.flow().gap(6).items_center().children(|ui| {
        if ui.button("另存工程").small().outline().disabled(!can_save).clicked()
            || (can_save && ui.shortcut_pressed(Shortcut::command('s')))
        {
            let path = fsutil::unique_path(&clip_project::adjacent(Path::new(&draft.input)));
            ui.show_file_dialog(
                "clip.save",
                FileDialog::save_file()
                    .title("另存工程副本")
                    .directory(path.parent().unwrap_or(Path::new(".")))
                    .file_name(path.file_name().unwrap_or_default().to_string_lossy())
                    .filter("LosslessCut 工程", &["llc"]),
            );
        }
        if ui
            .button("在 LosslessCut 中编辑")
            .outline()
            .small()
            .disabled(!can_save)
            .tooltip("在视频旁另存工程副本并打开")
            .clicked()
        {
            if let Err(err) = launch_copy(draft) {
                draft.clip_editor.notice = err;
            }
        }
        if ui.button("选择程序").ghost().small().clicked() {
            ui.show_file_dialog(
                "clip.editor",
                FileDialog::open_file().title("选择 LosslessCut 可执行文件"),
            );
        }
        if !draft.clip_editor.external.is_empty() && ui.button("恢复系统关联").ghost().small().clicked() {
            draft.clip_editor.external.clear();
        }
    });
    let program = draft.clip_editor.external.trim();
    ui.text(if program.is_empty() {
        "打开方式 · 系统关联 .llc"
    } else {
        program
    })
    .text_sm()
    .muted()
    .w_fill()
    .truncate();
}

pub(super) fn editor(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    toolbar(app, ui);
    if !app.tools.clip_editor.multi {
        let mut duration = app.tools.clip_use_duration.then_some(app.tools.clip_duration);
        super::params::trim(ui, &mut app.tools.clip_start, &mut duration);
        app.tools.clip_use_duration = duration.is_some();
        if let Some(seconds) = duration {
            app.tools.clip_duration = seconds;
        }
        widgets::hint(ui, "保留首条视频及首条可用音频，其他轨道不会导出。");
        return;
    }
    file_actions(app, ui);
    let draft = &mut app.tools;
    let state = &mut draft.clip_editor;
    let count = state.project.segments.len();
    let point = micros(draft.preview_timestamp).unwrap_or(0);
    ui.flow().items_center().gap(5).children(|ui| {
        let add = ui
            .button("添加片段")
            .outline()
            .small()
            .disabled(count >= MAX_SEGMENTS)
            .clicked();
        let marker = ui
            .button("添加标记")
            .outline()
            .small()
            .disabled(count >= MAX_SEGMENTS)
            .clicked();
        if add || marker {
            state.checkpoint();
            let end = if marker {
                None
            } else {
                let default = point + 30_000_000;
                Some(
                    state
                        .video
                        .as_ref()
                        .map_or(default, |video| default.min(video.duration_us)),
                )
            };
            state.project.segments.push(Segment::new(point, end));
            state.selected = Some(count);
        }
        if ui
            .button("撤销")
            .ghost()
            .small()
            .disabled(state.undo.is_empty())
            .clicked()
            || ui.shortcut_pressed(Shortcut::command('z'))
        {
            state.restore(false);
        }
        if ui
            .button("重做")
            .ghost()
            .small()
            .disabled(state.redo.is_empty())
            .clicked()
            || ui.shortcut_pressed(Shortcut::command('z').shift())
        {
            state.restore(true);
        }
    });
    if state.project.segments.is_empty() {
        widgets::hint(ui, "从取帧时间添加片段或标记。片段可逐段导出，标记只保存到工程。");
        return;
    }
    let columns = [
        TableColumn::new("序号").w(54),
        TableColumn::new("名称"),
        TableColumn::new("起点").w(100),
        TableColumn::new("终点").w(100),
        TableColumn::new("导出").w(65),
    ];
    let n = state.project.segments.len();
    ui.table(&columns, n)
        .row_height(32.0)
        .h(42.0 + (n.min(6) as f32) * 32.0)
        .selected(&mut state.selected)
        .show(|row, index| {
            let cut = &state.project.segments[index];
            row.text(index + 1);
            row.text(if cut.name.is_empty() { "未命名" } else { &cut.name });
            row.text(format!("{:.3}", seconds(cut.start_us)));
            row.text(
                cut.end_us
                    .map_or_else(|| "标记".into(), |end| format!("{:.3}", seconds(end))),
            );
            row.text(if cut.enabled && cut.end_us.is_some() {
                "启用"
            } else {
                "跳过"
            });
        });
    let Some(index) = state.selected.filter(|i| *i < n) else {
        return;
    };
    let mut cut = state.project.segments[index].clone();
    ui.flow().gap(6).items_center().children(|ui| {
        ui.switch(&mut cut.enabled, "导出");
        ui.text_input(&mut cut.name).placeholder("片段名").w(160);
        ui.text_input(&mut cut.tags).placeholder("标签 JSON 对象").w(200);
    });
    ui.flow().gap(6).items_center().children(|ui| {
        let mut start = seconds(cut.start_us);
        ui.field("起点（秒）").children(|ui| {
            if ui
                .number_input(&mut start, 0.0..=1e9)
                .step(1.0)
                .decimals(6)
                .w(160)
                .changed()
            {
                if let Ok(value) = micros(start) {
                    cut.start_us = value;
                }
            }
        });
        if let Some(end_us) = cut.end_us {
            let mut end = seconds(end_us);
            ui.field("终点（秒）").children(|ui| {
                if ui
                    .number_input(&mut end, 0.0..=1e9)
                    .step(1.0)
                    .decimals(6)
                    .w(160)
                    .changed()
                {
                    cut.end_us = micros(end).ok();
                }
            });
        }
        if ui
            .button("到结尾")
            .small()
            .outline()
            .disabled(state.video.is_none())
            .clicked()
        {
            cut.end_us = state.video.as_ref().map(|v| v.duration_us);
        }
        if ui
            .button("改为标记")
            .small()
            .ghost()
            .disabled(cut.end_us.is_none())
            .clicked()
        {
            cut.end_us = None;
        }
    });
    ui.flow().gap(6).items_center().children(|ui| {
        if ui.button("设为起点 I").small().outline().clicked() || ui.shortcut_pressed(Shortcut::new('i')) {
            cut.start_us = point;
        }
        if ui.button("设为终点 O").small().outline().clicked() || ui.shortcut_pressed(Shortcut::new('o')) {
            cut.end_us = Some(point);
        }
        if ui.button("定位起点").small().ghost().clicked() {
            draft.preview_timestamp = seconds(cut.start_us);
        }
        if ui
            .button("定位终点")
            .small()
            .ghost()
            .disabled(cut.end_us.is_none())
            .clicked()
        {
            draft.preview_timestamp = seconds(cut.end_us.unwrap_or(0).saturating_sub(1));
        }
    });
    if cut != state.project.segments[index] {
        state.checkpoint();
        state.project.segments[index] = cut;
    }
    draft.clip_start = seconds(state.project.segments[index].start_us);
    ui.flow().gap(6).children(|ui| {
        let up = ui.button("上移").small().ghost().disabled(index == 0).clicked();
        let down = ui.button("下移").small().ghost().disabled(index + 1 == n).clicked();
        if up || down {
            state.checkpoint();
            let target = if up { index - 1 } else { index + 1 };
            state.project.segments.swap(index, target);
            state.selected = Some(target);
        } else if ui
            .button("复制片段")
            .small()
            .ghost()
            .disabled(n >= MAX_SEGMENTS)
            .clicked()
        {
            state.checkpoint();
            let duplicate = state.project.segments[index].duplicate();
            state.project.segments.insert(index + 1, duplicate);
            state.selected = Some(index + 1);
        } else if ui.button("删除片段").small().ghost().clicked() {
            state.checkpoint();
            state.project.segments.remove(index);
            state.selected = (n - 1).checked_sub(1).map(|last| index.min(last));
        }
    });
}

pub(super) fn execute(app: &mut DesktopApp, ui: &mut Ui<'_>, open_task: &mut Option<String>) {
    let state = &mut app.tools.clip_editor;
    if let Some(receiver) = &state.probe {
        match receiver.try_recv() {
            Ok(result) => {
                state.probe = None;
                match result {
                    Ok(video) => {
                        state.video = Some(video);
                        state.notice.clear();
                    }
                    Err(err) => state.notice = err,
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => state.probe = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    let probing = app.async_rt.is_pending("clip.probe");
    if ui
        .button(if probing {
            "检查中…"
        } else {
            "检查时长和轨道"
        })
        .outline()
        .w_fill()
        .disabled(probing || app.tools.input.is_empty() || state.needs_binding)
        .clicked()
    {
        let (tx, rx) = mpsc::channel();
        let input = PathBuf::from(&app.tools.input);
        state.probe = Some(rx);
        state.video = None;
        state.tracks_ok = false;
        app.async_rt
            .spawn(app.backend.clone(), "clip.probe", true, None, move |backend| {
                let tools = backend.resolved_tools();
                let _ = tx.send(tools.ffprobe().and_then(|ffprobe| Video::probe(ffprobe, &input)));
                Ok(Payload::None)
            });
    }
    let mut intervals = state
        .project
        .segments
        .iter()
        .filter(|s| s.enabled)
        .filter_map(|s| s.end_us.map(|end| (s.start_us, end)))
        .collect::<Vec<_>>();
    let count = intervals.len();
    intervals.sort_unstable();
    widgets::summary_row(ui, "已选片段", format!("{count} / {}", state.project.segments.len()));
    widgets::summary_row(
        ui,
        "导出方式",
        if app.tools.clip_reencode {
            "逐段精确切片"
        } else {
            "逐段无损快切"
        },
    );
    if intervals.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        ui.alert("所选片段有重叠。按顺序合并时会保留重复内容。").warning();
    }
    if let Some(video) = &state.video {
        widgets::summary_row(ui, "素材时长", format!("{:.6} 秒", seconds(video.duration_us)));
        widgets::summary_row(
            ui,
            "轨道",
            format!(
                "视频 {} · 音频 {} · 字幕 {}",
                video.video_tracks, video.audio_tracks, video.subtitle_tracks
            ),
        );
        let with_audio = video.audio_tracks > 0
            && (!app.tools.clip_reencode || app.tools.clip_encode.audio != bililiveloom_core::AudioCodec::None);
        if state.audio_selection != Some(with_audio) {
            state.audio_selection = Some(with_audio);
            state.tracks_ok = false;
        }
        ui.switch(
            &mut state.tracks_ok,
            if with_audio {
                "仅保留第一条视频和第一条音频"
            } else {
                "仅保留第一条视频"
            },
        );
        widgets::hint(ui, "标记不出片。各段独立排队，输出重名时自动改名。");
        if ui
            .button(format!("加入队列（{count} 段）"))
            .primary()
            .w_fill()
            .disabled(
                !state.tracks_ok
                    || count == 0
                    || app.async_rt.is_pending("clip.batch")
                    || state.needs_binding
                    || state.changed,
            )
            .clicked()
        {
            let project = state.project.clone();
            let video = video.clone();
            let output = PathBuf::from(app.tools.output.trim());
            let encode = app.tools.clip_reencode.then(|| app.tools.clip_encode.clone());
            app.async_rt
                .spawn(app.backend.clone(), "clip.batch", false, None, move |backend| {
                    if project.changed() {
                        return Err("工程已被外部改写，请先重新载入或另存副本".into());
                    }
                    let specs = project.plan(&video, &output, encode)?;
                    let mut reserved = BatchOutputs::new(&backend);
                    let mut rows = Vec::with_capacity(specs.len());
                    for mut spec in specs {
                        let input = spec.output.clone();
                        let outcome = (|| {
                            video.file.verify()?;
                            spec.output = reserved.reserve(&input)?;
                            backend.add_task(TaskSpec::Clip(spec)).map(|task| task.id)
                        })();
                        rows.push(ReportRow { input, outcome });
                    }
                    Ok(Payload::MediaBatch {
                        tab: Some(ToolsTab::Clip),
                        rows,
                    })
                });
        }
    } else {
        widgets::hint(
            ui,
            "先检查视频时长，再确认要保留的轨道。多段导出需要 FFprobe 和 FFmpeg。",
        );
    }
    if !app.tools.batch_report.is_empty() {
        ui.separator();
        if let Some(id) = media_batch::report(ui, &app.tools.batch_report, &app.snapshot.tasks) {
            app.tasks.group = crate::forms::TaskGroup::All;
            app.tasks.kind_filter = None;
            app.tasks.source_filter = 0;
            app.tasks.search.clear();
            *open_task = Some(id);
        }
        for row in &mut app.tools.batch_report {
            let Ok(id) = &row.outcome else { continue };
            let Some(task) = app.snapshot.tasks.iter().find(|t| &t.id == id) else {
                continue;
            };
            if matches!(task.status, TaskStatus::Failed | TaskStatus::Cancelled)
                && ui
                    .button(format!("重试 {}", crate::forms::path_file_name(&row.input)))
                    .outline()
                    .small()
                    .clicked()
            {
                match app.backend.retry_task(id) {
                    Ok(retry) => row.outcome = Ok(retry.id),
                    Err(err) => app.tools.clip_editor.notice = err,
                }
            }
        }
        let files = app
            .tools
            .batch_report
            .iter()
            .map(|row| {
                let id = row.outcome.as_ref().ok()?;
                let task = app
                    .snapshot
                    .tasks
                    .iter()
                    .find(|task| &task.id == id && task.status == TaskStatus::Succeeded)?;
                task.outputs.first().cloned()
            })
            .collect::<Option<Vec<_>>>();
        if let Some(files) = files {
            let merge = ui
                .button("按段序送去合并")
                .outline()
                .w_fill()
                .disabled(files.len() < 2)
                .clicked();
            let upload = ui.button("按段序送去分 P 投稿").outline().w_fill().clicked();
            if merge || upload {
                if files.iter().any(|file| fsutil::verify_output(Path::new(file)).is_err()) {
                    app.tools.clip_editor.notice = "部分切片文件缺失，请在队列中核对。".into();
                } else if merge {
                    app.select_tool(ToolsTab::Merge);
                    app.tools.merge_inputs = files;
                    app.tools.output_edited = false;
                    app.tools.overwrite = false;
                    app.tools.sync_output(&app.backend);
                    app.navigate(Page::Tools);
                } else {
                    app.use_files_in_upload(files, None);
                }
            }
        }
    }
}
