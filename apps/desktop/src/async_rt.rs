//! Worker → UI communication. Background threads never touch UI state: they
//! return a payload, send it through a channel, then wake the event loop.

use bililiveloom_core::models::SyncSpec;
use bililiveloom_core::sync::SyncPlan;
use bililiveloom_core::Backend;
use cpui::{Bitmap, Waker};
use std::collections::{HashSet, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Success,
    Warning,
    Danger,
}

#[derive(Clone)]
pub struct ToastEvent {
    pub text: String,
    pub detail: String,
    pub tone: ToastTone,
}

pub enum Payload {
    SettingsCommitted(Box<bililiveloom_core::models::Settings>),
    None,
    Text(String),
    RecordingSpace { directory: String, available: Option<u64> },
    LibraryRestore { original: String },
    Rooms {
        token: u64,
        auto_record: bool,
        retry_indices: Vec<usize>,
        results: Vec<bililiveloom_core::backend::RoomAddResult>,
    },
    SyncPreview { spec: SyncSpec, plan: SyncPlan },
    HistorySync { files: Vec<String>, skipped_covers: usize },
    WebdavPreview { spec: bililiveloom_core::WebDavSpec, files: Vec<bililiveloom_core::webdav::RemoteFile> },
    Subscription(bililiveloom_core::models::Subscription),
    SubscriptionCheck(bililiveloom_core::models::SubscriptionCheck),
    SubscriptionsChecked(Vec<bililiveloom_core::models::SubscriptionCheck>),
    MediaBatch { tab: Option<crate::forms::ToolsTab>, rows: Vec<crate::pages::media_batch::ReportRow> },
    MergeBatch { failed_groups: Vec<Vec<String>>, rows: Vec<crate::pages::media_batch::ReportRow> },
    ToolPreview { tab: crate::forms::ToolsTab, input: String, second: f64, encode: Option<bililiveloom_core::models::EncodeOptions>, bitmap: Bitmap },
    Preview { spec: bililiveloom_core::models::PreviewSpec, path: String, bitmap: Bitmap },
    UploadCoverDesign { path: String, bitmap: Bitmap },
    UploadCoverThumb { source: String, generation: u64, result: crate::covers::ThumbnailResult },
    OriginalImage { generation: u64, result: Result<Bitmap, String> },
    Preflight {
        spec: bililiveloom_core::models::UploadSpec,
        outcome: bililiveloom_core::biliup::PreflightOutcome,
    },
    /// Read-only listing of the selected account's own submissions.
    RemoteVideoList {
        account_id: String,
        result: Result<Vec<bililiveloom_core::biliup::RemoteVideo>, String>,
    },
    /// Read-only category list for the selected account.
    UploadCategories {
        account_id: String,
        result: Result<Vec<bililiveloom_core::biliup::RemoteCategory>, String>,
    },
    /// Read-only recommended tags for a title + category.
    UploadTagSuggestions {
        account_id: String,
        title: String,
        tid: u32,
        result: Result<Vec<String>, String>,
    },
    /// A finished room-cover fetch; `bitmap=None` means failed/undecodable.
    Cover { avatar: bool, generation: u64, url: String, bitmap: Option<Bitmap> },
    /// Result of a read-only remote manuscript lookup for append mode.
    RemoteVideo {
        account_id: String,
        target: String,
        result: Result<bililiveloom_core::biliup::RemoteVideo, String>,
    },
}

pub struct Completed {
    pub key: String,
    pub result: Result<Payload, String>,
    pub silent: bool,
    pub success_toast: Option<String>,
}

struct AsyncMsg {
    key: String,
    result: Result<Payload, String>,
    silent: bool,
    success_toast: Option<String>,
}

pub struct AsyncRuntime {
    tx: Sender<AsyncMsg>,
    rx: Receiver<AsyncMsg>,
    waker: Option<Waker>,
    pending: HashSet<String>,
    toasts: VecDeque<ToastEvent>,
    pub last_live_sync: Instant,
}

impl AsyncRuntime {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            waker: None,
            pending: HashSet::new(),
            toasts: VecDeque::new(),
            last_live_sync: Instant::now() - std::time::Duration::from_secs(30),
        }
    }

    pub fn has_waker(&self) -> bool {
        self.waker.is_some()
    }

    pub fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    pub fn wake(&self) {
        if let Some(waker) = &self.waker {
            waker.wake();
        }
    }

    pub fn is_pending(&self, key: &str) -> bool {
        self.pending.contains(key)
    }

    pub fn is_pending_prefix(&self, prefix: &str) -> bool {
        self.pending.iter().any(|key| key.starts_with(prefix))
    }

    /// Reserve at most two UI image workers across live and publish pages.
    pub fn image_worker_available(&self) -> bool {
        self.has_waker() && self.pending.iter().filter(|key| {
            key.starts_with("live.cover.") || matches!(key.as_str(), "publish.cover_thumb" | "preview.original")
        }).count() < 2
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn toast(&mut self, text: impl Into<String>, detail: impl Into<String>, tone: ToastTone) {
        self.toasts.push_back(ToastEvent {
            text: text.into(),
            detail: detail.into(),
            tone,
        });
    }

    pub fn pop_toast(&mut self) -> Option<ToastEvent> {
        self.toasts.pop_front()
    }

    pub fn spawn<F>(
        &mut self,
        backend: Backend,
        key: impl Into<String>,
        silent: bool,
        success_toast: Option<&str>,
        f: F,
    ) where
        F: FnOnce(Backend) -> Result<Payload, String> + Send + 'static,
    {
        let key = key.into();
        if self.pending.contains(&key) {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            self.toast("界面尚未就绪", "请稍后再试", ToastTone::Warning);
            return;
        };
        self.pending.insert(key.clone());
        let tx = self.tx.clone();
        let worker_key = key.clone();
        let success = success_toast.map(str::to_string);
        let spawned = thread::Builder::new()
            .name(format!("blt-ui-{worker_key}"))
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| f(backend)))
                    .unwrap_or_else(|_| Err("后台操作意外中止，请重试".into()));
                let _ = tx.send(AsyncMsg {
                    key: worker_key,
                    result,
                    silent,
                    success_toast: success,
                });
                waker.wake();
            });
        if spawned.is_err() {
            self.pending.remove(&key);
            self.toast("无法启动后台操作", "系统线程创建失败", ToastTone::Danger);
        }
    }

    pub fn drain_completed(&mut self) -> Vec<Completed> {
        let mut out = Vec::new();
        for msg in self.rx.try_iter() {
            self.pending.remove(&msg.key);
            out.push(Completed {
                key: msg.key,
                result: msg.result,
                silent: msg.silent,
                success_toast: msg.success_toast,
            });
        }
        out
    }
}
