//! Admission and desktop wait reasons share the same counts. Running task rows
//! are the source of truth, including while cancellation is in progress.

use super::{Backend, Settings, TaskSnapshot, TaskSpec, TaskStatus, WORKBENCH_FOLLOW_UP_ORIGIN, lock};
use crate::queue_windows::{local_minute, window_allows};
use std::sync::atomic::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskCategory {
    Encode,
    Sync,
    Upload,
    Download,
    Other,
}

impl TaskCategory {
    pub const ALL: [Self; 5] = [Self::Encode, Self::Sync, Self::Upload, Self::Download, Self::Other];

    pub fn label(self) -> &'static str {
        match self {
            Self::Encode => "压制与编码",
            Self::Sync => "同步",
            Self::Upload => "上传",
            Self::Download => "下载",
            Self::Other => "其他处理",
        }
    }

    pub fn limit(self, settings: &Settings) -> usize {
        match self {
            Self::Encode => settings.max_concurrent_encode,
            Self::Sync => settings.max_concurrent_sync,
            Self::Upload => settings.max_concurrent_upload,
            Self::Download => settings.max_concurrent_download,
            Self::Other => settings.max_concurrent_other,
        }
    }
}

impl TaskSpec {
    pub fn category(&self) -> TaskCategory {
        let encode = match self {
            Self::Burn(_) => return TaskCategory::Encode,
            Self::Transcode(spec) => Some(&spec.encode),
            Self::Clip(spec) => spec.encode.as_ref(),
            Self::Merge(spec) => spec.encode.as_ref(),
            Self::Sync(_) | Self::Webdav(_) => return TaskCategory::Sync,
            Self::Upload(_) => return TaskCategory::Upload,
            Self::Download(_) => return TaskCategory::Download,
            Self::DanmakuConvert(_) | Self::AudioExtract(_) | Self::Repair(_) | Self::HotProgress(_) => None,
        };
        if encode.is_some_and(|options| !options.encoder.is_copy()) {
            TaskCategory::Encode
        } else {
            TaskCategory::Other
        }
    }
}

pub(super) struct Limits {
    total: Option<usize>,
    categories: [usize; TaskCategory::ALL.len()],
    preview: bool,
}

impl Limits {
    pub(super) fn new(settings: &Settings) -> Self {
        Self {
            total: crate::models::queue_total_limit(settings.max_concurrent)
                .expect("queue uses validated settings"),
            categories: TaskCategory::ALL.map(|kind| kind.limit(settings)),
            preview: false,
        }
    }

    pub(super) fn with_preview(mut self, active: bool) -> Self {
        self.preview = active;
        self
    }
}

#[derive(Default)]
struct Occupied {
    total: usize,
    categories: [usize; TaskCategory::ALL.len()],
}

impl Occupied {
    fn count(tasks: &[TaskSnapshot], preview: bool) -> Self {
        let mut occupied = Self::default();
        if preview {
            occupied.total += 1;
            occupied.categories[TaskCategory::Encode as usize] += 1;
        }
        for task in tasks.iter().filter(|task| task.status == TaskStatus::Running) {
            occupied.total += 1;
            occupied.categories[task.spec.category() as usize] += 1;
        }
        occupied
    }

    fn full_limit(&self, limits: &Limits) -> Option<usize> {
        limits.total.filter(|&cap| self.total >= cap)
    }

    fn category_full(&self, limits: &Limits, category: TaskCategory) -> bool {
        self.categories[category as usize] >= limits.categories[category as usize]
    }
}

struct EncodingPreview(Backend);

impl Drop for EncodingPreview {
    fn drop(&mut self) {
        self.0.inner.encoding_preview.store(false, Ordering::SeqCst);
        self.0.inner.bump();
        self.0.inner.schedule();
    }
}

impl Backend {
    pub fn encoding_preview_active(&self) -> bool {
        self.inner.encoding_preview.load(Ordering::SeqCst)
    }

    /// Trial encoding is interactive and has no durable task. Reserve both
    /// slots with the dispatcher, and release them on any return path.
    pub fn reserve_encoding_preview(&self) -> Result<impl Drop, String> {
        {
            let _guard = lock(&self.inner.schedule_lock);
            if self.inner.shutting_down.load(Ordering::SeqCst) || self.queue_paused() {
                return Err("队列已暂停，暂时无法试编码".into());
            }
            let limits = Limits::new(&lock(&self.inner.settings));
            let occupied = Occupied::count(&lock(&self.inner.tasks).tasks, false);
            if self.encoding_preview_active()
                || occupied.full_limit(&limits).is_some()
                || occupied.category_full(&limits, TaskCategory::Encode)
            {
                return Err("任务总名额或压制名额已满。可稍后试编码，或先预览原画。".into());
            }
            self.inner.encoding_preview.store(true, Ordering::SeqCst);
        }
        let slot = EncodingPreview(self.clone());
        self.inner.bump();
        Ok(slot)
    }
}

#[derive(Clone, Copy)]
enum Source {
    Manual,
    Workbench,
    Subscription,
    Automated,
}

fn source(task: &TaskSnapshot) -> Source {
    if task.automated {
        if task.origin.as_deref().is_some_and(|label| label.starts_with("订阅 · ")) {
            Source::Subscription
        } else {
            Source::Automated
        }
    } else if task.follow_up.is_some() || task.origin.as_deref() == Some(WORKBENCH_FOLLOW_UP_ORIGIN) {
        Source::Workbench
    } else {
        Source::Manual
    }
}

/// Rotate after a successful reservation, preserving queue order within each
/// source. An empty or blocked source cannot hold an otherwise usable slot.
#[derive(Default)]
pub(super) struct Cursor {
    next: usize,
}

impl Cursor {
    const SOURCES: usize = Source::Automated as usize + 1;

    pub(super) fn pick(&self, tasks: &[TaskSnapshot], limits: &Limits, minute: u16) -> Option<usize> {
        let running = Occupied::count(tasks, limits.preview);
        if running.full_limit(limits).is_some() {
            return None;
        }
        let mut best = None;
        let mut best_rank = Self::SOURCES;
        for (index, task) in tasks.iter().enumerate() {
            if task.status != TaskStatus::Queued
                || task.needs_confirmation
                || !window_allows(&task.allowed_windows, minute)
                || running.category_full(limits, task.spec.category())
            {
                continue;
            }
            let rank = (source(task) as usize + Self::SOURCES - self.next) % Self::SOURCES;
            if rank < best_rank {
                best = Some(index);
                best_rank = rank;
                if rank == 0 {
                    break;
                }
            }
        }
        best
    }

    pub(super) fn advance(&mut self, task: &TaskSnapshot) {
        self.next = (source(task) as usize + 1) % Self::SOURCES;
    }
}

pub(super) fn describe_waits(tasks: &mut [TaskSnapshot], settings: &Settings, paused: bool, preview: bool) {
    if !tasks.iter().any(|t| t.status == TaskStatus::Queued) {
        return;
    }
    let limits = Limits::new(settings);
    let running = Occupied::count(tasks, preview);
    let now = chrono::Local::now();
    let minute = local_minute(&now);
    for task in tasks
        .iter_mut()
        .filter(|t| t.status == TaskStatus::Queued && !t.needs_confirmation)
    {
        let category = task.spec.category();
        task.stage = if paused {
            "队列已暂停".into()
        } else if !window_allows(&task.allowed_windows, minute) {
            let label = if category == TaskCategory::Upload {
                "等待上传时段"
            } else {
                "等待处理时段"
            };
            // The scheduler already computed the timestamp at admission.
            // Never scan thousands of wall-clock minutes per progress event.
            if task.stage.starts_with(label) {
                continue;
            }
            label.into()
        } else if running.category_full(&limits, category) {
            format!(
                "等待{}名额 {}/{}",
                category.label(),
                running.categories[category as usize],
                category.limit(settings)
            )
        } else if let Some(cap) = running.full_limit(&limits) {
            format!("等待总名额 {}/{cap}", running.total)
        } else {
            "等待执行".into()
        };
    }
}
