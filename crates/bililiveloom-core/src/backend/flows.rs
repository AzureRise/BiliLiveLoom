//! Flow receipts and frozen revision snapshots. The admission path only
//! accepts typed events and commits metadata. All probes and dispatch run
//! on a worker with a weak backend reference.
use super::{Backend, EventSource, Inner, lock, now, write_json};
use crate::flows::{assets::session_key, *};
use crate::models::{Settings, TaskSnapshot, TaskSpec, TaskStatus, WebhookEvent};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        mpsc::{self, SyncSender},
    },
    time::Duration,
};
mod covers;
#[cfg(test)]
mod tests;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Definition {
    pub draft: Flow,
    pub published: Option<Flow>,
    pub version: u64,
    pub enabled: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
struct Batch {
    pending: VecDeque<Action>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    guards: crate::sync::verify::Sources,
    ticket: Option<String>,
    completed: Vec<String>,
    failures: u8,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
struct Run {
    id: String,
    flow: Flow,
    version: u64,
    room: u32,
    source: String,
    session: String,
    touched: i64,
    ended: bool,
    gathering: bool,
    checked: bool,
    paused: bool,
    files: Vec<(i64, Segment)>,
    output: PathBuf,
    error: Option<String>,
    results: Results,
    work: BTreeMap<String, Batch>,
    receipts: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    covers: BTreeMap<String, Vec<covers::Receipt>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    notes: BTreeMap<String, String>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct Book {
    list: Vec<Definition>,
    runs: VecDeque<Run>,
    accepted: VecDeque<(String, String)>,
}

#[derive(Clone, Debug, Default)]
pub struct FlowView {
    pub definitions: Vec<Definition>,
    pub recent: Vec<RunView>,
    pub revision: u64,
}

#[derive(Clone, Debug)]
pub struct RunView {
    pub id: String,
    pub flow_id: String,
    pub name: String,
    pub version: u64,
    pub source: String,
    pub room: u32,
    pub status: String,
    pub details: Vec<String>,
    pub paused: bool,
    pub can_retry: bool,
    pub done: bool,
    pub tasks: Vec<String>,
}

impl Run {
    fn failed(&self) -> bool {
        self.error.is_some()
            || self
                .results
                .values()
                .any(|r| matches!(r, Outcome::Failed(_)))
    }
    fn done(&self) -> bool {
        self.error.is_some() || self.results.len() == self.flow.steps.len()
    }
    fn view(&self) -> RunView {
        let status = if let Some(err) = &self.error {
            err.clone()
        } else if self.paused && !self.done() {
            "已暂停".into()
        } else if self.gathering {
            format!("等待整场结束 · {} 段", self.files.len())
        } else if self.done() {
            if self.failed() {
                "有步骤失败"
            } else {
                "已完成"
            }
            .into()
        } else if !self.checked {
            "等待素材".into()
        } else {
            format!("进行中 · {}/{}", self.results.len(), self.flow.steps.len())
        };
        let details = self
            .flow
            .steps
            .iter()
            .map(|step| {
                let state = self
                    .results
                    .get(&step.id)
                    .map(Outcome::description)
                    .unwrap_or_else(|| {
                        if self.work.get(&step.id).is_some_and(|w| w.ticket.is_some()) {
                            "已交给队列"
                        } else {
                            "等待"
                        }
                        .to_owned()
                    });
                match self.notes.get(&step.id) {
                    Some(note) => format!("{} · {state} · {note}", step.name),
                    None => format!("{} · {state}", step.name),
                }
            })
            .collect();
        RunView {
            id: self.id.clone(),
            flow_id: self.flow.id.clone(),
            version: self.version,
            name: self.flow.name.clone(),
            source: self.source.clone(),
            room: self.room,
            status,
            details,
            paused: self.paused,
            can_retry: self.done() && self.failed(),
            done: self.done(),
            tasks: self.receipts.clone(),
        }
    }
}

pub(super) struct Runtime {
    path: PathBuf,
    book: Mutex<Book>,
    revision: AtomicU64,
    wake: SyncSender<()>,
}

impl Runtime {
    pub(super) fn open(dir: &Path) -> Result<(Self, mpsc::Receiver<()>), String> {
        let path = dir.join("flows.json");
        let book: Book = match fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|e| format!("自动化文件无法解析，已保留原件：{e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Book::default(),
            Err(e) => return Err(format!("自动化文件无法读取：{e}")),
        };
        for d in &book.list {
            safe(&d.draft)?;
            if let Some(flow) = &d.published {
                safe(flow)?;
                flow.order()?;
            }
        }
        let (wake, rx) = mpsc::sync_channel(1);
        Ok((
            Self {
                path,
                book: Mutex::new(book),
                revision: AtomicU64::new(1),
                wake,
            },
            rx,
        ))
    }
    pub(super) fn signal(&self) {
        let _ = self.wake.try_send(());
    }
    fn commit(&self, book: &mut Book, next: Book) -> Result<(), String> {
        write_json(&self.path, &next).map_err(|e| format!("自动化写入失败：{e}"))?;
        *book = next;
        self.revision.fetch_add(1, Ordering::Release);
        Ok(())
    }
    pub(super) fn synchronizer_in_use(&self, id: &str) -> Option<String> {
        let book = lock(&self.book);
        let uses = |flow: &&Flow| {
            flow.steps.iter().any(|s| {
                s.synchronizer
                    .as_ref()
                    .is_some_and(|binding| binding.id == id)
            })
        };
        book.list
            .iter()
            .flat_map(|d| std::iter::once(&d.draft).chain(d.published.as_ref()))
            .chain(book.runs.iter().filter(|r| !r.done()).map(|r| &r.flow))
            .find(uses)
            .map(|f| f.name.clone())
    }

    pub(super) fn pinned(&self, task: &TaskSnapshot) -> bool {
        task.flow_run_id.as_ref().is_some_and(|id| {
            lock(&self.book).runs.iter().any(|run| {
                &run.id == id
                    && run
                        .work
                        .values()
                        .any(|w| w.ticket.as_deref() == Some(&task.id))
            })
        })
    }
    fn update(&self, edit: impl FnOnce(&mut Book) -> Result<(), String>) -> Result<(), String> {
        let mut book = lock(&self.book);
        let mut next = book.clone();
        edit(&mut next)?;
        self.commit(&mut book, next)?;
        self.signal();
        Ok(())
    }
    pub(super) fn receive(
        &self,
        source: EventSource,
        event: &WebhookEvent,
        settings: &Settings,
    ) -> Result<(), String> {
        let Some(room) = event.room_id else {
            return Ok(());
        };
        let closed = event.event_type == "FileClosed";
        if !closed && !matches!(event.event_type.as_str(), "SessionEnded" | "StreamEnded") {
            return Ok(());
        }
        let key = source.as_str();
        let mut book = lock(&self.book);
        let session = session_key(event);
        let same =
            |r: &Run| r.room == room && r.source == key && r.session == session && r.flow.whole;
        if !book.runs.iter().any(|r| same(r) && r.gathering)
            && (!closed
                || !book.list.iter().any(|d| {
                    d.enabled
                        && d.published.as_ref().is_some_and(|f| {
                            f.matches(key, room, &event.title, event.file_size.unwrap_or(0))
                        })
                }))
        {
            return Ok(());
        }
        if book
            .accepted
            .iter()
            .any(|(s, e)| s == key && e == &event.id)
        {
            return Ok(());
        }
        let stamp = now().timestamp();
        let mut next = book.clone();
        let segment = closed.then(|| Segment::from_event(source, event, settings));
        if closed {
            for d in next.list.iter().filter(|d| d.enabled) {
                let Some(flow) = &d.published else { continue };
                if !flow.matches(key, room, &event.title, event.file_size.unwrap_or(0)) {
                    continue;
                }
                if flow.whole
                    && next.runs.iter().any(|r| {
                        same(r)
                            && r.flow.id == flow.id
                            && (r.gathering
                                || (!session.is_empty()
                                    && !matches!(
                                        source,
                                        EventSource::Ddtv | EventSource::OneliveRec
                                    )))
                    })
                {
                    continue;
                }
                let id = new_id();
                let output = Path::new(&settings.output_dir)
                    .join("自动化")
                    .join(room.to_string())
                    .join(&id);
                next.runs.push_back(Run {
                    id,
                    flow: flow.clone(),
                    version: d.version,
                    room,
                    source: key.into(),
                    session: session.clone(),
                    touched: stamp,
                    ended: false,
                    gathering: flow.whole,
                    checked: false,
                    paused: false,
                    files: vec![],
                    output,
                    error: None,
                    results: Results::new(),
                    work: BTreeMap::new(),
                    receipts: vec![],
                    covers: BTreeMap::new(),
                    notes: BTreeMap::new(),
                });
            }
        }
        for r in &mut next.runs {
            if r.source != key
                || r.room != room
                || r.session != session
                || r.done()
                || (!r.gathering && !r.files.is_empty())
            {
                continue;
            }
            if !closed {
                r.ended = true;
            }
            if let Some(s) = &segment {
                match s {
                    Ok(s) if !r.files.iter().any(|(_, old)| old.video == s.video) => {
                        r.files.push((
                            event
                                .occurred_at
                                .unwrap_or(event.received_at)
                                .timestamp_micros(),
                            s.clone(),
                        ));
                    }
                    Err(err) => r.error = Some(err.clone()),
                    _ => (),
                }
            }
            r.touched = stamp;
        }
        next.accepted.push_back((key.into(), event.id.clone()));
        if next.accepted.len() > 2000 {
            next.accepted.pop_front();
        }
        while next.runs.len() > 150 {
            let Some(i) = next.runs.iter().position(Run::done) else {
                break;
            };
            next.runs.remove(i);
        }
        if next.runs.len() > 500 {
            return Err("有超过 500 个未结束的流程，请先处理积压".into());
        }
        self.commit(&mut book, next)?;
        self.signal();
        Ok(())
    }
}

fn safe(flow: &Flow) -> Result<(), String> {
    if uuid::Uuid::parse_str(&flow.id).is_err() || flow.steps.len() > 128 {
        return Err("流程标识或步骤数量无效".into());
    }
    for step in &flow.steps {
        if let Action::Task(task) = &step.action {
            if let TaskSpec::Webdav(d) = &**task {
                if !d.password.is_empty()
                    || d.base_url.contains('@')
                    || d.base_url.contains('?')
                    || d.base_url.contains('#')
                {
                    return Err("WebDAV 仅保存凭据引用和无密钥的服务地址".into());
                }
                if d.use_environment_password && !d.base_url.starts_with("https://") {
                    return Err("环境凭据需要 HTTPS".into());
                }
            }
        }
    }
    Ok(())
}

impl Inner {
    pub(crate) fn task_sync_guards(
        &self,
        id: &str,
    ) -> Result<Option<crate::sync::verify::Sources>, String> {
        let Some(run_id) = lock(&self.tasks)
            .tasks
            .iter()
            .find(|t| t.id == id)
            .ok_or("找不到同步任务")?
            .flow_run_id
            .clone()
        else {
            return Ok(None);
        };
        let (step, guards) = {
            let book = lock(&self.flows.book);
            let run = book
                .runs
                .iter()
                .find(|r| r.id == run_id)
                .ok_or("找不到流程运行记录")?;
            let (step_id, batch) = run
                .work
                .iter()
                .find(|(_, b)| b.ticket.as_deref() == Some(id))
                .ok_or("此任务已不属于当前运行")?;
            (
                run.flow.step(step_id).ok_or("找不到同步步骤")?.clone(),
                batch.guards.clone(),
            )
        };
        step.check_synchronizer(&lock(&self.presets).synchronizers)?;
        Ok(Some(guards))
    }

    pub(crate) fn checkpoint_sync(
        &self,
        id: &str,
        item: &crate::sync::SyncPlanItem,
    ) -> Result<(), String> {
        let mut state = lock(&self.tasks);
        let task = state
            .tasks
            .iter_mut()
            .find(|t| t.id == id)
            .ok_or("找不到同步任务")?;
        task.sync_completed_sources
            .push(item.source.to_string_lossy().into_owned());
        task.sync_completed_targets
            .push(item.destination.to_string_lossy().into_owned());
        write_json(&super::tasks_path(&self.data_dir), &*state)
            .map_err(|e| format!("已复制文件，但保存回执失败：{e}"))
    }
}

fn sync_guards(
    step: &Step,
    actions: &[Action],
    selected: &[Segment],
) -> Result<crate::sync::verify::Sources, String> {
    let mut guards = crate::sync::verify::Sources::default();
    for action in actions {
        let Action::Task(task) = action else { continue };
        let TaskSpec::Sync(spec) = task.as_ref() else {
            continue;
        };
        for file in std::iter::once(&spec.source).chain(&spec.additional_sources) {
            let path = Path::new(file.trim());
            let fixed = step
                .inputs
                .iter()
                .any(|input| matches!(input,Input::File(s) if s.trim()==file.trim()));
            if fixed && path.is_dir() {
                continue;
            }
            let cover = selected.iter().any(|s| s.cover.as_deref() == Some(file));
            guards.insert(
                path.to_path_buf(),
                crate::sync::verify::Source::capture(path, cover)?,
            );
        }
    }
    Ok(guards)
}

impl Backend {
    pub fn flow_revision(&self) -> u64 {
        self.inner.flows.revision.load(Ordering::Acquire)
    }
    pub fn flows(&self) -> FlowView {
        let book = lock(&self.inner.flows.book);
        FlowView {
            definitions: book.list.clone(),
            recent: book.runs.iter().rev().map(Run::view).collect(),
            revision: self.flow_revision(),
        }
    }
    fn change_flow(
        &self,
        edit: impl FnOnce(&mut Book) -> Result<(), String>,
    ) -> Result<(), String> {
        self.inner.flows.update(edit)?;
        self.inner.bump();
        Ok(())
    }
    pub fn save_flow(&self, draft: Flow, publish: bool) -> Result<(), String> {
        safe(&draft)?;
        if publish {
            draft.order()?;
            draft.check_synchronizers(&lock(&self.inner.presets).synchronizers)?;
            if !draft.local() {
                return Err(
                    "包含下载、投稿、远端同步或外部通知的流程暂时只能保存草稿和模拟".into(),
                );
            }
            let examples = [
                Segment::example("样例01.flv", true),
                Segment::example("样例02.flv", true),
            ];
            draft.simulate(
                draft.targets[0].room_id,
                &examples[..if draft.whole { 2 } else { 1 }],
                Path::new("模拟"),
            )?;
        }
        self.change_flow(move |book| {
            let pos = book.list.iter().position(|d| d.draft.id == draft.id);
            let d = match pos {
                Some(i) => &mut book.list[i],
                None => {
                    book.list.push(Definition {
                        draft: draft.clone(),
                        published: None,
                        version: 0,
                        enabled: false,
                    });
                    book.list.last_mut().unwrap()
                }
            };
            d.draft = draft;
            if publish {
                if d.published.as_ref() != Some(&d.draft) {
                    d.version += 1;
                    d.published = Some(d.draft.clone())
                }
                d.enabled = true;
            }
            Ok(())
        })
    }
    pub fn enable_flow(&self, id: &str, enabled: bool) -> Result<(), String> {
        let presets = lock(&self.inner.presets).synchronizers.clone();
        self.change_flow(|book| {
            let d = book
                .list
                .iter_mut()
                .find(|d| d.draft.id == id)
                .ok_or("流程不存在")?;
            if enabled && !d.published.as_ref().is_some_and(Flow::local) {
                return Err("请先发布可执行的版本".into());
            }
            if enabled && let Some(flow) = &d.published {
                flow.check_synchronizers(&presets)?;
            }
            d.enabled = enabled;
            Ok(())
        })
    }
    pub fn delete_flow(&self, id: &str) -> Result<(), String> {
        self.change_flow(|book| {
            let i = book
                .list
                .iter()
                .position(|d| d.draft.id == id)
                .ok_or("流程不存在")?;
            if book.list[i].enabled {
                return Err("请先停用该流程".into());
            }
            book.list.remove(i);
            Ok(())
        })
    }
    pub fn change_run(&self, id: &str, retry: bool) -> Result<(), String> {
        self.change_flow(|book| {
            let r = book
                .runs
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or("运行不存在")?;
            if retry {
                if !r.done() || !r.failed() {
                    return Err("没有可重试的失败步骤".into());
                }
                if r.files.is_empty() {
                    return Err("收到的文件路径无效，无法重试".into());
                }
                r.results.retain(|_, v| matches!(v, Outcome::Success(_)));
                for w in r.work.values_mut() {
                    w.failures = 0;
                }
                r.error = None;
                r.checked = false;
                r.touched = now().timestamp();
                r.paused = false;
            } else {
                if r.done() {
                    return Err("此运行已结束".into());
                }
                r.paused = !r.paused;
            }
            Ok(())
        })
    }
}

pub(super) fn start(weak: Weak<Inner>, rx: mpsc::Receiver<()>) -> Result<(), String> {
    std::thread::Builder::new()
        .name("blt-flows".into())
        .spawn(move || {
            let mut active = true;
            loop {
                if active {
                    match rx.recv_timeout(Duration::from_secs(2)) {
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        _ => (),
                    }
                } else if rx.recv().is_err() {
                    return;
                }
                let Some(inner) = weak.upgrade() else { return };
                if inner.shutting_down.load(Ordering::Acquire) {
                    return;
                }
                let runtime = &inner.flows;
                let pending: Vec<_> = lock(&runtime.book)
                    .runs
                    .iter()
                    .filter(|r| {
                        !r.done() && (!r.paused || r.work.values().any(|w| w.ticket.is_some()))
                    })
                    .cloned()
                    .collect();
                active = !pending.is_empty();
                for old in pending {
                    if inner.shutting_down.load(Ordering::Acquire) {
                        return;
                    }
                    if let Err(error) = advance(&inner, old) {
                        inner.note_error(error);
                        break;
                    }
                }
            }
        })
        .map_err(|err| format!("自动化调度器未启动：{err}"))?;
    Ok(())
}

fn transition(runtime: &Runtime, old: &Run, new: &Run) -> Result<bool, String> {
    if new == old {
        return Ok(false);
    }
    let mut book = lock(&runtime.book);
    let Some(i) = book.runs.iter().position(|r| r.id == old.id) else {
        return Ok(false);
    };
    // A late segment, pause or explicit retry invalidates the worker's view.
    if &book.runs[i] != old {
        return Ok(false);
    }
    let mut next = book.clone();
    next.runs[i] = new.clone();
    runtime.commit(&mut book, next)?;
    Ok(true)
}

fn advance(inner: &Arc<Inner>, old: Run) -> Result<(), String> {
    let mut r = old.clone();
    let action = match progress(inner, &mut r) {
        Ok(action) => action,
        Err(error) => {
            r.error = Some(error);
            None
        }
    };
    if !transition(&inner.flows, &old, &r)? {
        return Ok(());
    }
    inner.bump();
    if let Some((step_id, action)) = action {
        let ticket = r.work[&step_id].ticket.clone().unwrap();
        let step = r.flow.step(&step_id).unwrap();
        let origin = format!("自动化 · {} · {} · {}", r.flow.name, r.room, step.name);
        let status = match action {
            Action::Task(spec) => inner
                .enqueue_tracked(
                    *spec,
                    true,
                    None,
                    Some(origin),
                    None,
                    None,
                    r.flow.window.into_iter().collect(),
                    Some((&r.id, &ticket)),
                )
                .map(|_| false),
            Action::Notify {
                title,
                body,
                channel,
            } if channel.is_empty() => {
                inner.push_notification(&title, &body, "info");
                Ok(true)
            }
            _ => Err("未授权的外部动作".into()),
        };
        if !matches!(status, Ok(false)) {
            // Preserve concurrent user pause while writing the side-effect receipt.
            inner.flows.update(|book| {
                let run = book
                    .runs
                    .iter_mut()
                    .find(|item| item.id == r.id)
                    .ok_or("运行已移除")?;
                settle(run, &step_id, status.map(|_| Vec::new()), false);
                Ok(())
            })?;
            inner.bump();
        }
    }
    inner.flows.signal();
    Ok(())
}

fn settle(run: &mut Run, step_id: &str, result: Result<Vec<String>, String>, retryable: bool) {
    let work = run.work.get_mut(step_id).unwrap();
    work.ticket = None;
    match result {
        Ok(files) => {
            work.pending.pop_front();
            work.completed.extend(files);
            work.failures = 0;
            if work.pending.is_empty() {
                let batch = run.work.remove(step_id).unwrap();
                run.results
                    .insert(step_id.to_string(), Outcome::Success(batch.completed));
            }
        }
        Err(err) => {
            let step = run.flow.step(step_id).unwrap();
            if retryable && work.failures < step.retries {
                work.failures += 1
            } else {
                run.results
                    .insert(step_id.to_string(), Outcome::Failed(err));
            }
        }
    }
}

fn progress(inner: &Arc<Inner>, r: &mut Run) -> Result<Option<(String, Action)>, String> {
    let stamp = now().timestamp();
    let elapsed = stamp.saturating_sub(r.touched);
    if r.gathering {
        // Session state is authoritative for in-process engines. A fallback
        // attempt reuses its live session, and therefore cannot seal it early.
        let ready = if r.source == "ffmpeg_internal" {
            let state = lock(&inner.recording_store);
            let terminal = state
                .as_ref()
                .and_then(|store| {
                    store
                        .sessions
                        .iter()
                        .find(|s| s.room_id == r.room && s.id == r.session)
                })
                .map(|s| s.state.is_terminal());
            if terminal.is_none() && elapsed > 120 {
                return Err("无法确认本场录制的结束状态".into());
            }
            terminal == Some(true) && elapsed >= 2
        } else {
            (r.ended && elapsed >= 5) || elapsed >= 120
        };
        if !ready {
            return Ok(None);
        }
        r.files.sort_by_key(|s| s.0);
        r.gathering = false;
        r.touched = stamp;
    }
    if !r.checked {
        for (_, file) in &mut r.files {
            let result = if r.flow.needs_xml() {
                file.check()
            } else {
                file.check_video().map(|_| file.clone())
            };
            match result {
                Ok(checked) => *file = checked,
                Err(_) if stamp - r.touched < 20 => return Ok(None),
                Err(e) => return Err(e),
            }
        }
        if r.flow.needs_xml()
            && r.files.iter().any(|(_, s)| s.xml.is_none())
            && stamp - r.touched < 20
        {
            return Ok(None);
        }
        r.checked = true;
    }
    let live: Vec<_> = r
        .work
        .iter()
        .filter_map(|(id, batch)| Some((id.clone(), batch.ticket.clone()?)))
        .collect();
    for (id, ticket) in live {
        let receipt = {
            let store = lock(&inner.tasks);
            store.tasks.iter().find(|t| t.id == ticket).map(|task| {
                let status = task.status;
                let err = task.error.clone();
                if matches!(task.spec, TaskSpec::Sync(_)) && status.is_terminal() {
                    covers::record_completed(r, &id, &task.sync_completed_sources);
                }
                (
                    status,
                    err,
                    if task.status.is_terminal() {
                        task.outputs.clone()
                    } else {
                        vec![]
                    },
                )
            })
        };
        match receipt {
            Some((TaskStatus::Succeeded, _, outputs)) => settle(r, &id, Ok(outputs), false),
            Some((TaskStatus::Cancelled, _, _)) => settle(r, &id, Err("任务已取消".into()), false),
            Some((TaskStatus::Failed, err, _)) => {
                settle(r, &id, Err(err.unwrap_or_else(|| "任务失败".into())), true)
            }
            None => settle(
                r,
                &id,
                Err("未找到执行回执，请核对队列和文件后重试".into()),
                false,
            ),
            _ => (),
        }
    }
    if r.paused || inner.queue_paused.load(Ordering::Acquire) || r.done() {
        return Ok(None);
    }
    if let Some(w) = r.flow.window {
        if !crate::queue_windows::window_allows(
            &[w],
            crate::queue_windows::local_minute(&chrono::Local::now()),
        ) {
            return Ok(None);
        }
    }
    if r.flow.limit != 0 {
        let others = lock(&inner.flows.book)
            .runs
            .iter()
            .filter(|s| s.flow.id == r.flow.id && s.id != r.id)
            .flat_map(|s| s.work.values())
            .filter(|w| w.ticket.is_some())
            .count();
        if others + r.work.values().filter(|w| w.ticket.is_some()).count() >= r.flow.limit {
            return Ok(None);
        }
    }
    let segments: Vec<_> = r.files.iter().map(|(_, s)| s.clone()).collect();
    for index in r.flow.order()? {
        let mut step = r.flow.steps[index].clone();
        if r.results.contains_key(&step.id)
            || step
                .dependencies()
                .iter()
                .any(|&dep| !r.results.contains_key(dep))
        {
            continue;
        }
        if r.work.get(&step.id).is_some_and(|w| w.ticket.is_some()) {
            continue;
        }
        if let Some(reason) = step.skip_reason(&r.results, &segments)? {
            r.results.insert(step.id.clone(), Outcome::Skipped(reason));
            continue;
        }
        if step.is_sync() {
            if let Err(err) = step.check_synchronizer(&lock(&inner.presets).synchronizers) {
                r.results.insert(step.id.clone(), Outcome::Failed(err));
                continue;
            }
        }
        let mut selected = std::borrow::Cow::Borrowed(&segments);
        if step.inputs.contains(&Input::Cover) {
            match covers::select(inner, r, &mut step, selected.to_mut(), stamp) {
                Ok(true) => (),
                Ok(false) => continue,
                Err(e) => {
                    r.results.insert(step.id.clone(), Outcome::Failed(e));
                    continue;
                }
            }
        }
        if !r.work.contains_key(&step.id) {
            let ffprobe = if step.action.kind() != Some(crate::TaskKind::Clip) {
                None
            } else {
                Backend {
                    inner: inner.clone(),
                }
                .resolved_tools()
                .ffprobe
            };
            match step.prepare(
                &r.results,
                &selected,
                r.room,
                &r.output,
                false,
                ffprobe.as_deref(),
            ) {
                Ok(Planned::Start(actions)) => {
                    let guards = match sync_guards(&step, &actions, &selected) {
                        Ok(values) => values,
                        Err(err) => {
                            r.results.insert(step.id.clone(), Outcome::Failed(err));
                            continue;
                        }
                    };
                    r.work.insert(
                        step.id.clone(),
                        Batch {
                            pending: actions.into(),
                            guards,
                            ..Default::default()
                        },
                    );
                }
                Ok(Planned::Skip(why)) => {
                    r.results.insert(step.id.clone(), Outcome::Skipped(why));
                    continue;
                }
                Err(err) => {
                    r.results.insert(step.id.clone(), Outcome::Failed(err));
                    continue;
                }
            }
        }
        let batch = r.work.get_mut(&step.id).unwrap();
        let next = batch.pending.front().ok_or("步骤没有任务")?.clone();
        if !next.local() {
            return Err("运行快照含未开放的外部动作".into());
        }
        // Other branches may have live tickets. A source disappearing
        // must not retire the run before those receipts are collected.
        if let Err(error) = segments.iter().try_for_each(Segment::check_video) {
            r.results.insert(step.id.clone(), Outcome::Failed(error));
            continue;
        }
        let ticket = new_id();
        if matches!(next, Action::Task(_)) {
            r.receipts.push(ticket.clone());
        }
        batch.ticket = Some(ticket);
        return Ok(Some((step.id.clone(), next)));
    }
    Ok(None)
}
