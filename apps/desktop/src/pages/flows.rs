mod editor;
mod fields;
use crate::{
    app::{DesktopApp, Page},
    async_rt::{Payload, ToastTone},
    forms::TasksForm,
    widgets::{self, Tone},
};
use bililiveloom_core::{
    Backend,
    backend::FlowView,
    flows::*,
    models::{DailyWindow, TaskKind},
};
use cpui::{IconName, Ui};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub(crate) const KEY: &str = "flows.commit";

#[derive(Default)]
pub(crate) struct State {
    cache: FlowView,
    draft: Option<Flow>,
    saved: Option<Flow>,
    observed: Option<Flow>,
    writing: Option<(Flow, bool)>,
    due: Option<Instant>,
    error: String,
    search: String,
    tab: usize,
    section: usize,
    selected: String,
    room_text: String,
    source: usize,
    confirm: String,
    expanded: String,
    sample_xml: bool,
    sample_cover: bool,
    samples: u32,
    report: Vec<String>,
    matcher: bool,
    match_title: String,
    match_size: u32,
    sample_room: u32,
    focus_run: Option<String>,
    filter: usize,
}
impl State {
    pub(crate) fn dirty(&self) -> bool {
        self.writing.is_some()
            || self
                .draft
                .as_ref()
                .is_some_and(|d| Some(d) != self.saved.as_ref())
    }
    fn edit(&mut self, flow: Flow, saved: bool) {
        self.section = 0;
        self.selected = flow.steps.first().map(|s| s.id.clone()).unwrap_or_default();
        self.samples = if flow.whole { 2 } else { 1 };
        self.sample_xml = true;
        self.sample_cover = true;
        self.sample_room = flow.targets.first().map_or(1, |t| t.room_id);
        self.error.clear();
        self.confirm.clear();
        self.report.clear();
        self.room_text.clear();
        self.source = 0;
        self.draft = Some(flow);
        self.observed = self.draft.clone();
        self.saved = if saved { self.draft.clone() } else { None };
        self.due = (!saved).then(Instant::now);
    }
    fn close(&mut self) {
        self.draft = None;
        self.saved = None;
        self.observed = None;
        self.due = None;
        self.error.clear();
        self.report.clear();
        self.confirm.clear();
        self.tab = 0;
    }
    pub(crate) fn fixture(&mut self, flow: Flow, section: usize) {
        let burn = flow
            .steps
            .iter()
            .find(|s| s.action.kind() == Some(TaskKind::Burn))
            .map(|s| s.id.clone());
        self.edit(flow, true);
        self.section = section;
        if let Some(id) = burn {
            self.selected = id;
        }
    }
    fn observe(&mut self) {
        if self.observed == self.draft {
            return;
        }
        self.error.clear();
        self.report.clear();
        self.observed.clone_from(&self.draft);
        self.due = Some(Instant::now() + Duration::from_millis(500));
    }
    fn save(&mut self, app: &mut DesktopApp, publish: bool) {
        if self.writing.is_some() || !app.async_rt.has_waker() {
            return;
        }
        let Some(d) = &self.draft else { return };
        self.due = None;
        if !publish && Some(d) == self.saved.as_ref() {
            return;
        }
        if publish {
            self.error.clear();
        }
        let draft = d.clone();
        app.async_rt
            .spawn(app.backend.clone(), KEY, true, None, move |b| {
                b.save_flow(draft, publish).map(|_| Payload::None)
            });
        if app.async_rt.is_pending(KEY) {
            self.writing = Some((d.clone(), publish))
        } else {
            self.error = "无法启动草稿保存".into()
        }
    }
}

pub(crate) fn complete(app: &mut DesktopApp, result: Result<Payload, String>) {
    let state = &mut app.flows;
    let Some((draft, publish)) = state.writing.take() else {
        return;
    };
    match result {
        Ok(_) => {
            state.saved = Some(draft);
            if publish {
                app.async_rt.toast(
                    "流程已发布",
                    "之后匹配的新素材将使用此版本",
                    ToastTone::Success,
                );
            }
        }
        Err(err) => {
            if state.draft.as_ref() == Some(&draft) {
                state.error = err.clone();
            }
            if publish && state.dirty() {
                state.due = Some(Instant::now());
            }
            if app.page != Page::Flows {
                app.async_rt.toast("流程未保存", err, ToastTone::Warning);
            }
        }
    }
}
pub(crate) fn pump(app: &mut DesktopApp, force: bool) {
    if app
        .flows
        .due
        .is_some_and(|at| force || Instant::now() >= at)
        && app.flows.writing.is_none()
    {
        let mut state = std::mem::take(&mut app.flows);
        state.save(app, false);
        app.flows = state;
    }
}
pub(crate) fn locate(app: &mut DesktopApp, run: String) {
    app.flows.focus_run = Some(run);
    app.navigate(Page::Flows);
}

fn change(app: &mut DesktopApp, f: impl FnOnce(Backend) -> Result<(), String> + Send + 'static) {
    app.async_rt
        .spawn(app.backend.clone(), "flows.change", false, None, move |b| {
            f(b).map(|_| Payload::None)
        });
}

pub(crate) fn show(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let mut s = std::mem::take(&mut app.flows);
    if s.cache.revision != app.backend.flow_revision() {
        s.cache = app.backend.flows()
    }
    if !s.dirty()
        && let Some(id) = s.focus_run.take()
    {
        s.close();
        s.tab = 1;
        s.expanded = id;
    }
    super::page_scroll(ui, |ui| {
        if let Some(mut d) = s.draft.take() {
            let mut publish = false;
            let mut back = false;
            let busy = s.writing.is_some();
            let changed = Some(&d) != s.saved.as_ref();
            let version = s
                .cache
                .definitions
                .iter()
                .find(|v| v.draft.id == d.id)
                .filter(|v| v.enabled)
                .map(|v| v.version);
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                if ui.button("返回列表").outline().disabled(busy).clicked() {
                    back = true;
                }
                ui.text(&d.name)
                    .text_size(19.)
                    .font_semibold()
                    .w_fill()
                    .truncate();
                if let Some(v) = version {
                    widgets::badge(ui, format!("v{v} 运行中"), Tone::Success);
                }
                widgets::hint(
                    ui,
                    if busy {
                        "保存中…"
                    } else if changed {
                        "编辑中"
                    } else {
                        "草稿已保存"
                    },
                );
                if ui
                    .button("发布并启用")
                    .primary()
                    .disabled(busy || !d.local())
                    .clicked()
                {
                    publish = true;
                }
            });
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.segmented(&mut s.section).children(|g| {
                    g.item(0, "基本设置");
                    g.item(1, "步骤");
                    g.item(2, "模拟");
                });
                ui.spacer();
                if !d.local() {
                    widgets::badge(ui, "含外部操作 · 仅可模拟", Tone::Warning);
                }
                let published = s
                    .cache
                    .definitions
                    .iter()
                    .find(|v| v.draft.id == d.id)
                    .and_then(|v| v.published.as_ref());
                if let Some(saved) = published.filter(|v| *v != &d) {
                    if ui
                        .button("还原已发布版本")
                        .small()
                        .ghost()
                        .disabled(busy)
                        .clicked()
                    {
                        s.confirm = "restore".into();
                    }
                    if s.confirm == "restore" {
                        if ui.button("确认还原").small().outline().clicked() {
                            d = saved.clone();
                            s.confirm.clear();
                        }
                        if ui.button("取消").small().ghost().clicked() {
                            s.confirm.clear();
                        }
                    }
                } else if changed
                    && ui
                        .button("放弃更改")
                        .small()
                        .ghost()
                        .disabled(busy)
                        .clicked()
                {
                    if let Some(saved) = &s.saved {
                        d = saved.clone();
                        s.error.clear()
                    } else {
                        back = true;
                        s.due = None;
                    }
                }
            });
            if !s.error.is_empty() {
                ui.alert(&s.error).title("自动化").warning();
                if changed && ui.button("重试保存").small().outline().clicked() {
                    s.error.clear();
                    s.due = Some(Instant::now());
                }
                if changed
                    && ui
                        .button("舍弃未保存内容")
                        .small()
                        .ghost()
                        .disabled(busy)
                        .clicked()
                {
                    if let Some(saved) = &s.saved {
                        d = saved.clone();
                        s.error.clear();
                    } else {
                        back = true;
                        s.due = None;
                    }
                }
            }
            match s.section {
                0 => basic(ui, app, &mut s, &mut d),
                1 => editor::show(app, ui, &mut d, &mut s.selected),
                _ => simulate(ui, app, &mut s, &d),
            }
            s.draft = Some(d);
            s.observe();
            if publish {
                s.save(app, true);
            }
            if back {
                if !s.dirty() || (s.saved.is_none() && s.due.is_none() && !busy) {
                    s.close()
                } else {
                    s.save(app, false);
                    if s.writing.is_some() {
                        s.confirm = "back".into();
                    }
                }
            }
            if s.confirm == "back" && !s.dirty() {
                s.close();
            }
        } else {
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                ui.text("自动化").text_size(22.).font_semibold();
                ui.segmented(&mut s.tab).children(|g| {
                    g.item(0, "流程");
                    g.item(1, "运行记录");
                });
                ui.spacer();
                if s.tab == 0 {
                    if ui.button("模拟匹配").outline().clicked() {
                        s.matcher = !s.matcher;
                        s.report.clear();
                        s.sample_room = s.sample_room.max(1);
                        s.match_size = 500;
                    }
                    if ui.button("从示例创建").outline().clicked() {
                        let mut d = Flow::new("提取音频并归档");
                        d.add(Some(TaskKind::AudioExtract));
                        d.add(Some(TaskKind::Sync));
                        s.edit(d, false);
                    }
                    if ui
                        .button("新建流程")
                        .icon(IconName::Plus)
                        .primary()
                        .clicked()
                    {
                        s.edit(Flow::new("新流程"), false);
                    }
                }
            });
            if s.tab == 0 {
                list(ui, app, &mut s)
            } else {
                history(ui, app, &mut s)
            }
        }
    });
    if let Some(due) = s.due
        && s.writing.is_none()
    {
        ui.request_repaint_after(due.saturating_duration_since(Instant::now()));
    }
    app.flows = s;
    pump(app, false);
}

fn room_picker(ui: &mut Ui<'_>, source: &mut usize) {
    let options: Vec<_> = SOURCES
        .iter()
        .enumerate()
        .map(|(i, (_, label))| (i, *label))
        .collect();
    ui.select(source, &options).w(155);
}

fn basic(ui: &mut Ui<'_>, app: &DesktopApp, s: &mut State, d: &mut Flow) {
    widgets::card(ui, |ui| {
        ui.row().w_fill().items_center().gap(14).children(|ui| {
            ui.text("流程名称");
            ui.text_input(&mut d.name).w_fill();
            ui.text("触发时机");
            ui.select(
                &mut d.whole,
                &[(false, "每段录制完成"), (true, "整场录制结束")],
            )
            .w(182);
        });
        ui.row().w_fill().items_center().gap(12).children(|ui| {
            ui.text("来源与房间").font_semibold();
            ui.spacer();
            widgets::hint(ui, format!("已选 {} 间", d.targets.len()));
        });
        ui.row().w_fill().items_center().gap(8).children(|ui| {
            room_picker(ui, &mut s.source);
            ui.text_input(&mut s.room_text)
                .placeholder("输入房间号，多个用空格或逗号分隔")
                .w_fill();
            if ui.button("添加房间").outline().clicked() {
                let rooms = s
                    .room_text
                    .split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '、'))
                    .filter(|x| !x.is_empty())
                    .map(|v| v.parse::<u32>().ok().filter(|&n| n > 0))
                    .collect::<Option<Vec<_>>>();
                if let Some(ids) = rooms.filter(|ids| !ids.is_empty()) {
                    for room_id in ids {
                        let target = Target {
                            room_id,
                            source: SOURCES[s.source].0.into(),
                        };
                        if !d.targets.contains(&target) {
                            d.targets.push(target)
                        }
                    }
                    s.room_text.clear();
                } else {
                    s.error = "请填写有效的数字房间号".into()
                }
            }
        });
        if s.source == 0 && !app.snapshot.recorder.rooms.is_empty() {
            ui.flow().gap(6).children(|ui| {
                for room in &app.snapshot.recorder.rooms {
                    let target = Target {
                        source: SOURCES[0].0.into(),
                        room_id: room.room_id,
                    };
                    let mut checked = d.targets.contains(&target);
                    if ui
                        .checkbox(&mut checked, format!("{} · {}", room.name, room.room_id))
                        .changed()
                    {
                        if checked {
                            d.targets.push(target)
                        } else {
                            d.targets.retain(|t| t != &target)
                        }
                    }
                }
            });
        } else if s.source != 0 {
            widgets::hint(ui, "外部消息仅可引用录制目录中的视频。");
        }
        let mut remove = None;
        ui.flow().gap(6).children(|ui| {
            for (i, t) in d.targets.iter().enumerate() {
                if ui
                    .button(format!("{} {}   ×", source_label(&t.source), t.room_id))
                    .small()
                    .outline()
                    .clicked()
                {
                    remove = Some(i);
                }
            }
        });
        if let Some(i) = remove {
            d.targets.remove(i);
        }
    });
    widgets::card(ui, |ui| {
        ui.text("执行规则").font_semibold();
        ui.row().w_fill().gap(12).items_center().children(|ui| {
            ui.text("标题包含");
            ui.text_input(&mut d.title_filter)
                .placeholder("不限")
                .w_fill();
            ui.text("最小体积");
            ui.number_input(&mut d.minimum_mib, 0..=1_000_000).w(150);
            ui.text("MiB");
        });
        ui.row().w_fill().gap(12).items_center().children(|ui| {
            let mut limited = d.limit != 0;
            if ui.switch(&mut limited, "限制流程并发").changed() {
                d.limit = usize::from(limited);
            }
            if limited {
                ui.number_input(&mut d.limit, 1..=16).w(120);
            }
            ui.spacer();
            let mut timed = d.window.is_some();
            if ui.switch(&mut timed, "处理时段").changed() {
                d.window = timed.then_some(DailyWindow { start: 0, end: 480 });
            }
            if let Some(w) = &mut d.window {
                time(ui, &mut w.start);
                ui.text("至");
                time(ui, &mut w.end);
            }
        });
        if d.whole && d.targets.iter().any(|t| t.source != "ffmpeg_internal") {
            widgets::hint(ui, "没有结束信号的外部来源在连续 2 分钟未收到分段后归组。");
        }
    });
}
fn time(ui: &mut Ui<'_>, minute: &mut u16) {
    let mut hour = *minute / 60;
    let mut min = *minute % 60;
    let labels: Vec<_> = (0..60).map(|i| format!("{i:02}")).collect();
    let items: Vec<_> = labels
        .iter()
        .enumerate()
        .map(|(i, n)| (i as u16, n.as_str()))
        .collect();
    ui.select(&mut hour, &items[..24]).w(62);
    ui.text("∶");
    ui.select(&mut min, &items).w(62);
    *minute = hour * 60 + min;
}

fn simulate(ui: &mut Ui<'_>, app: &DesktopApp, s: &mut State, d: &Flow) {
    widgets::card(ui, |ui| {
        ui.row().w_fill().items_center().gap(12).children(|ui| {
            ui.text("样例房间");
            ui.number_input(&mut s.sample_room, 1..=u32::MAX).w(175);
            if d.whole {
                ui.text("分段数");
                ui.number_input(&mut s.samples, 1..=30).w(120);
            }
            ui.checkbox(&mut s.sample_xml, "有弹幕");
            if d.steps.iter().any(|step| step.inputs.contains(&Input::Cover)) {
                ui.checkbox(&mut s.sample_cover, "有封面");
            }
            ui.spacer();
            if ui.button("模拟步骤").primary().clicked() {
                let count = if d.whole { s.samples.max(1) } else { 1 };
                let files: Vec<_> = (1..=count)
                    .map(|i| {
                        let mut file = Segment::example(&format!("样例{i:02}.flv"), s.sample_xml);
                        file.cover = s.sample_cover.then(|| "样例.cover.jpg".into());
                        file
                    })
                    .collect();
                s.report = d
                    .check_synchronizers(&app.snapshot.presets.synchronizers)
                    .and_then(|_| d.simulate(s.sample_room, &files, Path::new("模拟")))
                    .unwrap_or_else(|e| vec![e]);
            }
        });
        widgets::hint(
            ui,
            "使用样例检查依赖和输出，不读取文件、不入队，也不会发出通知。",
        );
        for line in &s.report {
            ui.text(line).w_fill();
        }
    });
}

fn list(ui: &mut Ui<'_>, app: &mut DesktopApp, s: &mut State) {
    let busy = app.async_rt.is_pending("flows.change");
    ui.row().w_fill().gap(10).items_center().children(|ui| {
        ui.text_input(&mut s.search)
            .w_fill()
            .placeholder("搜索流程或房间号")
            .icon(IconName::Search)
            .clearable();
        ui.select(
            &mut s.filter,
            &[(0, "全部状态"), (1, "已启用"), (2, "已停用"), (3, "草稿")],
        )
        .w(132);
    });
    if s.matcher {
        widgets::card(ui, |ui| {
            ui.flow().items_center().gap(8).children(|ui| {
                room_picker(ui, &mut s.source);
                ui.number_input(&mut s.sample_room, 1..=u32::MAX).w(170);
                ui.text_input(&mut s.match_title)
                    .placeholder("直播标题")
                    .w(200);
                ui.number_input(&mut s.match_size, 0..=1_000_000).w(145);
                ui.text("MiB");
            });
            let hits: Vec<_> = s
                .cache
                .definitions
                .iter()
                .filter(|d| d.enabled)
                .filter_map(|d| d.published.as_ref())
                .filter(|d| {
                    d.matches(
                        SOURCES[s.source].0,
                        s.sample_room,
                        &s.match_title,
                        (s.match_size as u64) << 20,
                    )
                })
                .map(|d| format!("{}（{}）", d.name, if d.whole { "整场" } else { "每段" }))
                .collect();
            widgets::hint(
                ui,
                if hits.is_empty() {
                    "未命中已启用的流程".into()
                } else {
                    format!("命中 {} 条 · {}", hits.len(), hits.join("、"))
                },
            );
        });
    }
    let mut edit = None;
    let mut found = false;
    let search = s.search.trim().to_lowercase();
    for def in &s.cache.definitions {
        let d = &def.draft;
        let rooms = d
            .targets
            .iter()
            .map(|t| format!("{} {}", source_label(&t.source), t.room_id))
            .collect::<Vec<_>>()
            .join("、");
        if !(d.name.to_lowercase().contains(&search) || rooms.to_lowercase().contains(&search)) {
            continue;
        }
        if !match s.filter {
            1 => def.enabled,
            2 => !def.enabled && def.published.is_some(),
            3 => def.published.is_none(),
            _ => true,
        } {
            continue;
        }
        found = true;
        widgets::card(ui, |ui| {
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                let mut on = def.enabled;
                if ui
                    .switch(&mut on, "")
                    .disabled(busy || def.published.is_none())
                    .changed()
                {
                    let id = d.id.clone();
                    change(app, move |b| b.enable_flow(&id, on));
                }
                ui.column().w_fill().gap(5).children(|ui| {
                    ui.text(&d.name).font_semibold().w_fill().truncate();
                    widgets::hint(
                        ui,
                        if rooms.is_empty() {
                            "尚未选择房间"
                        } else {
                            rooms.as_str()
                        },
                    );
                });
                let status = if def.published.is_none() {
                    "草稿".into()
                } else if def.published.as_ref() != Some(d) {
                    format!("v{} · 有新草稿", def.version)
                } else {
                    format!("v{}", def.version)
                };
                widgets::badge(
                    ui,
                    status,
                    if def.enabled {
                        Tone::Success
                    } else {
                        Tone::Neutral
                    },
                );
                ui.text(if d.whole {
                    "整场结束"
                } else {
                    "每段完成"
                })
                .text_sm();
                widgets::hint(ui, format!("{} 步", d.steps.len()));
                if let Some(run) = s.cache.recent.iter().find(|r| r.flow_id == d.id) {
                    let status = if run.can_retry {
                        "有步骤失败"
                    } else {
                        run.status.as_str()
                    };
                    if ui.button(status).ghost().small().clicked() {
                        s.focus_run = Some(run.id.clone());
                    }
                }
                if ui.button("编辑").outline().small().disabled(busy).clicked() {
                    edit = Some((d.clone(), true));
                }
                if ui.button("复制").ghost().small().disabled(busy).clicked() {
                    let mut copy = d.clone();
                    copy.id = new_id();
                    copy.name.push_str(" · 副本");
                    edit = Some((copy, false));
                }
                if ui
                    .button("删除")
                    .ghost()
                    .small()
                    .disabled(busy || def.enabled)
                    .clicked()
                {
                    s.confirm = d.id.clone();
                }
            });
            if s.confirm == d.id {
                ui.row().w_fill().items_center().gap(10).children(|ui| {
                    ui.text("删除此流程？已开始的运行会保留。");
                    ui.spacer();
                    if ui.button("取消").ghost().small().clicked() {
                        s.confirm.clear();
                    }
                    if ui
                        .button("确认删除")
                        .danger()
                        .small()
                        .disabled(busy)
                        .clicked()
                    {
                        let id = d.id.clone();
                        change(app, move |b| b.delete_flow(&id));
                        s.confirm.clear();
                    }
                });
            }
        });
    }
    if let Some((d, saved)) = edit {
        s.edit(d, saved);
    }
    if !found {
        widgets::card(ui, |ui| {
            if s.cache.definitions.is_empty() {
                ui.text("为录制完成的文件安排后续处理").font_semibold();
                widgets::hint(ui, "一个房间可以启用多条流程。也可以从音频归档示例开始。");
            } else {
                ui.text("没有匹配的流程");
            }
        });
    }
}

fn history(ui: &mut Ui<'_>, app: &mut DesktopApp, s: &mut State) {
    let busy = app.async_rt.is_pending("flows.change");
    if s.cache.recent.is_empty() {
        widgets::hint(ui, "还没有运行记录");
    }
    let mut recent: Vec<_> = s.cache.recent.iter().collect();
    recent.sort_by_key(|r| r.id != s.expanded);
    for r in recent {
        widgets::card(ui, |ui| {
            ui.row().w_fill().items_center().gap(10).children(|ui| {
                ui.text(format!("{} · v{}", r.name, r.version))
                    .font_semibold()
                    .w_fill()
                    .truncate();
                widgets::hint(ui, format!("{} {}", source_label(&r.source), r.room));
                widgets::badge(
                    ui,
                    if r.can_retry {
                        "有步骤失败"
                    } else {
                        &r.status
                    },
                    if r.can_retry {
                        Tone::Danger
                    } else if r.done {
                        Tone::Success
                    } else {
                        Tone::Accent
                    },
                );
                if !r.done
                    && ui
                        .button(if r.paused { "继续" } else { "暂停后续" })
                        .small()
                        .outline()
                        .disabled(busy)
                        .clicked()
                {
                    let id = r.id.clone();
                    change(app, move |b| b.change_run(&id, false));
                }
                if r.can_retry
                    && ui
                        .button("重试失败步骤")
                        .small()
                        .outline()
                        .disabled(busy)
                        .clicked()
                {
                    let id = r.id.clone();
                    change(app, move |b| b.change_run(&id, true));
                }
                if ui
                    .button(if s.expanded == r.id {
                        "收起"
                    } else {
                        "详情"
                    })
                    .ghost()
                    .small()
                    .clicked()
                {
                    if s.expanded == r.id {
                        s.expanded.clear()
                    } else {
                        s.expanded = r.id.clone()
                    }
                }
            });
            if s.expanded == r.id {
                if r.can_retry {
                    ui.text(&r.status).w_fill().text_sm();
                }
                for detail in &r.details {
                    ui.text(detail).text_sm().w_fill();
                }
                ui.flow().gap(6).children(|ui| {
                    for id in &r.tasks {
                        if app.snapshot.upload_records.iter().any(|record| record.task_id.as_ref() == Some(id))
                            && ui.button("投稿记录").small().outline().clicked() {
                            app.open_upload_record(id.clone());
                        }
                        if let Some(task) = app.snapshot.tasks.iter().find(|t| t.id == *id) {
                            if ui
                                .button(format!(
                                    "{} · {}",
                                    task.spec.kind().label(),
                                    task.status.label()
                                ))
                                .small()
                                .outline()
                                .clicked()
                            {
                                app.tasks = TasksForm::new();
                                app.tasks.selected_id = Some(id.clone());
                                app.navigate(Page::Tasks);
                            }
                        }
                    }
                });
            }
        });
    }
}
