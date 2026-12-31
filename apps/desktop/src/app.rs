//! Application shell, navigation, dialogs, async bridge and page dispatch.

use crate::async_rt::{AsyncRuntime, Completed, Payload, ToastTone};
use crate::forms::*;
use crate::pages;
use crate::theme;
use crate::tray::{Tray, TrayEvent};
use bililiveloom_core::models::*;
use bililiveloom_core::sync::plan_sync;
use bililiveloom_core::{fsutil, Backend};
use cpui::{
    Appearance, App, AppControl, IconName, Locale, Style, Ui, Waker, Window,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Dashboard,
    Live,
    Create,
    Tools,
    Publish,
    Flows,
    Inbox,
    Tasks,
    Accounts,
    Settings,
    About,
}

impl Page {
    pub fn title(self) -> &'static str {
        match self {
            Page::Dashboard => "概览",
            Page::Live => "直播录制",
            Page::Create => "工作台",
            Page::Tools => "媒体处理与工具",
            Page::Publish => "发布中心",
            Page::Flows => "自动化",
            Page::Inbox => "通知收件箱",
            Page::Tasks => "任务队列",
            Page::Accounts => "账户",
            Page::Settings => "设置",
            Page::About => "关于",
        }
    }
    pub fn subtitle(self) -> &'static str {
        match self {
            Page::Dashboard => "录制和任务概况",
            Page::Live => "",
            Page::Create => "拖入视频和弹幕，压制、转码或生成字幕。",
            Page::Tools => "",
            Page::Publish => "",
            Page::Flows => "",
            Page::Inbox => "",
            Page::Tasks => "",
            Page::Accounts => "管理直播录制、下载和投稿使用的账户。",
            Page::Settings => "更改自动保存",
            Page::About => "",
        }
    }

}

#[derive(Default, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct SidebarState {
    collapsed: bool,
    media: bool,
    tools: bool,
}

impl SidebarState {
    fn current(app: &DesktopApp) -> Self {
        Self {
            collapsed: app.sidebar_collapsed,
            media: app.sidebar_media_open,
            tools: app.sidebar_tools_open,
        }
    }
}

fn backup_preview(saved: &Settings, draft: &Settings) -> String {
    let before = serde_json::to_value(saved).unwrap_or_default();
    let after = serde_json::to_value(draft).unwrap_or_default();
    let mut groups = Vec::new();
    let mut count = 0;
    for (key, value) in after.as_object().into_iter().flatten() {
        if before.get(key) == Some(value) { continue; }
        count += 1;
        // Never include a channel secret, URL, or filesystem path in a toast.
        let group = match key.as_str() {
            "notification_channels" | "notify_webhook_url" => "通知渠道及密钥",
            "recording_space_threshold_gib" | "recorder_notify_start" | "recorder_notify_end"
            | "notify_live_start" => "通知（录制与磁盘）",
            "records_dir" | "output_dir" | "downloads_dir" => "文件目录",
            "biliup_account" | "recording_account_id" => "账户选择",
            k if k.ends_with("_path") => "工具路径",
            k if k.starts_with("recorder_") || k.starts_with("bili_") => "直播录制",
            k if k.starts_with("notify_") => "通知偏好",
            k if k.contains("webhook") => "WebHook",
            k if k.starts_with("default_") => "处理与投稿默认值",
            _ => "常规与性能",
        };
        if !groups.contains(&group) { groups.push(group); }
    }
    if count == 0 {
        "备份与已保存设置一致。".into()
    } else {
        format!("与已保存设置相比有 {count} 项变更，涉及{}。确认后才会更改本机设置。", groups.join("、"))
    }
}

pub struct DesktopApp {
    pub started_at: Instant,
    pub backend: Backend,
    pub snapshot: AppSnapshot,
    pub last_rev: u64,
    task_update_rev: u64,
    /// Last backend-level warning already shown, so a persistent condition
    /// does not spam toasts every frame.
    pub last_state_error: Option<String>,
    pub page: Page,
    pub previous_page: Page,
    pub sidebar_media_open: bool,
    pub sidebar_tools_open: bool,
    pub(crate) sidebar_collapsed: bool,
    pub settings_search: String,
    recording_space_checked: Option<(String, Instant)>,
    pub recording_space: Option<u64>,
    pub async_rt: AsyncRuntime,
    pub create: CreateForm,
    pub tools: ToolsForm,
    tool_drafts: std::collections::HashMap<ToolsTab, ToolsForm>,
    pub workbench_batch_report: Vec<crate::pages::media_batch::ReportRow>,
    pub publish: PublishForm,
    pub(crate) upload_cover_design: pages::publish::cover::Design,
    pub(crate) image_preview: crate::covers::OriginalPreview,
    pub live: LiveForm,
    pub accounts: AccountsForm,
    pub unread_only: bool,
    pub settings: SettingsForm,
    pub(crate) flows: pages::flows::State,
    pub tasks: TasksForm,
    pub recovery: RecoveryForm,
    pub applied_appearance: AppearancePref,
    applied_preferences: Option<theme::Preferences>,
    pub confirm_task_remove: Option<String>,
    pub confirm_held_task: Option<String>,
    pub confirm_room_remove: Option<u32>,
    pub confirm_stop_room: Option<u32>,
    pub confirm_subscription_remove: Option<String>,
    pub confirm_account_delete: Option<String>,
    pub confirm_upload_template_overwrite: Option<String>,
    pub confirm_upload_template_delete: Option<String>,
    pub confirm_append_upload: Option<String>,
    pub confirm_upload_post_retry: Option<(String, String, bool)>,
    pub confirm_sub_edit_switch: Option<String>,
    pub confirm_sub_edit_cancel: bool,
    pub confirm_recovery_trash: Option<(String, String)>,
    pub confirm_clear_tasks: bool,
    pub sheet_room_open: bool,
    pub sheet_room_add_open: bool,
    pub tray: Option<Tray>,
    pub tray_events: Option<Receiver<TrayEvent>>,
    pub tray_attempted: bool,
    pub tray_error: Option<String>,
    pending_close: Option<CloseBehavior>,
    pub was_minimized: bool,
    pub shutdown_started: bool,
    shutdown_worker: Option<(std::thread::JoinHandle<()>, std::sync::mpsc::Receiver<()>)>,
    pub started_hidden: bool,
}

impl DesktopApp {
    /// `start_hidden` is true for a silent autostart launch: the main window is
    /// created with `Options::visible(false)` and only the tray icon is shown.
    pub fn new_with_startup(start_hidden: bool) -> Result<Self, String> {
        let data_dir = bililiveloom_core::default_data_dir();
        let backend = Backend::open(&data_dir)?;
        let snapshot = backend.snapshot();
        let applied = snapshot.settings.appearance;
        let sidebar: SidebarState = fsutil::read_json_or_default(&data_dir.join("sidebar.json"));
        let mut app = Self {
            started_at: Instant::now(),
            create: CreateForm::new(&snapshot.settings),
            tools: ToolsForm::new(&snapshot.settings),
            tool_drafts: Default::default(),
            workbench_batch_report: Vec::new(),
            publish: PublishForm::new(&snapshot.settings),
            upload_cover_design: Default::default(),
            image_preview: Default::default(),
            live: LiveForm::new(),
            accounts: AccountsForm::new(&snapshot.accounts.accounts),
            unread_only: false,
            settings: SettingsForm::new(&snapshot.settings),
            flows: Default::default(),
            tasks: TasksForm::new(),
            recovery: RecoveryForm::default(),
            backend,
            snapshot,
            last_rev: 0,
            task_update_rev: 0,
            last_state_error: None,
            page: Page::Dashboard,
            previous_page: Page::Dashboard,
            sidebar_media_open: sidebar.media,
            sidebar_tools_open: sidebar.tools,
            sidebar_collapsed: sidebar.collapsed,
            settings_search: String::new(),
            recording_space_checked: None,
            recording_space: None,
            async_rt: AsyncRuntime::new(),
            applied_appearance: applied,
            applied_preferences: None,
            confirm_task_remove: None,
            confirm_held_task: None,
            confirm_room_remove: None,
            confirm_stop_room: None,
            confirm_subscription_remove: None,
            confirm_account_delete: None,
            confirm_upload_template_overwrite: None,
            confirm_upload_template_delete: None,
            confirm_append_upload: None,
            confirm_upload_post_retry: None,
            confirm_sub_edit_switch: None,
            confirm_sub_edit_cancel: false,
            confirm_recovery_trash: None,
            confirm_clear_tasks: false,
            sheet_room_open: false,
            sheet_room_add_open: false,
            tray: None,
            tray_events: None,
            tray_attempted: false,
            tray_error: None,
            pending_close: None,
            was_minimized: false,
            shutdown_started: false,
            shutdown_worker: None,
            started_hidden: start_hidden,
        };
        app.settings.autostart_enabled = bililiveloom_core::autostart::enabled();
        // Record from the engine selected in Settings as soon as the app opens;
        // there is no separate global start switch. Screenshots/tests may opt out.
        if std::env::var("BLT_NO_AUTO_RECORDER").ok().as_deref() != Some("1") {
            app.backend.enable_auto_engine();
        }
        Ok(app)
    }

    fn ensure_waker(&mut self, waker: Waker) {
        if self.async_rt.has_waker() {
            self.ensure_tray(&waker);
            return;
        }
        self.async_rt.set_waker(waker.clone());
        let backend = self.backend.clone();
        let backend_waker = waker.clone();
        backend.set_notifier(move || backend_waker.wake());
        self.ensure_tray(&waker);
    }

    /// The tray is only created when background/tray mode or a silent autostart
    /// is in use. Creating it lazily keeps the normal close=Exit/minimize mode
    /// free of an extra icon until the user asks for background running.
    fn ensure_tray(&mut self, waker: &Waker) {
        let needed = self.tray.is_some()
            || self.started_hidden
            || self.snapshot.settings.close_behavior == CloseBehavior::Background
            || self.snapshot.settings.minimize_behavior == MinimizeBehavior::Background;
        if !needed || self.tray.is_some() || self.tray_attempted {
            return;
        }
        self.tray_attempted = true;
        match Tray::start(waker.clone()) {
            Ok((tray, events)) => {
                self.tray = Some(tray);
                self.tray_events = Some(events);
                self.tray_error = None;
            }
            Err(err) => {
                eprintln!("BiliLiveLoom 系统托盘初始化失败：{err}");
                self.tray_error = Some(err);
            }
        }
    }

    /// Idempotent pre-exit cleanup: cancel jobs/tasks, stop recorder engines and
    /// WebHook, then remove the tray icon and join its message loop.
    fn finish_shutdown(&mut self) {
        if let Some((worker, _)) = self.shutdown_worker.take() {
            let _ = worker.join();
        } else if !self.shutdown_started {
            self.backend.shutdown();
        }
        self.shutdown_started = true;
        self.tray_events = None;
        if let Some(mut tray) = self.tray.take() {
            tray.shutdown();
        }
    }

    /// Finalizing a recording can take several seconds. Keep the native
    /// window responsive, and keep the process alive until workers finish.
    fn start_exit(&mut self, app: &mut AppControl<'_>) {
        if self.shutdown_started { return; }
        let backend = self.backend.clone();
        let wake = app.waker();
        let (tx,rx) = std::sync::mpsc::channel();
        let handle = std::thread::Builder::new().name("blt-shutdown".into()).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| backend.shutdown()));
            let _ = tx.send(());
            wake.wake();
            if let Err(panic) = result { std::panic::resume_unwind(panic); }
        });
        match handle {
            Ok(worker) => {
                self.shutdown_started = true;
                self.shutdown_worker = Some((worker,rx));
                self.async_rt.wake();
            }
            Err(_) => {
                self.finish_shutdown();
                app.quit();
            }
        }
    }

    pub fn refresh_snapshot(&mut self) -> bool {
        let rev = self.backend.revision();
        if rev != self.last_rev {
            self.task_update_rev = self.backend.task_update_revision();
            let snapshot = self.backend.snapshot();
            let state_error = snapshot.state_error.clone();
            self.snapshot = snapshot;
            self.last_rev = rev;
            if state_error.is_some() && state_error != self.last_state_error {
                if let Some(message) = &state_error {
                    self.async_rt.toast("后台状态提醒", message.clone(), ToastTone::Danger);
                }
            }
            self.last_state_error = state_error;
            return true;
        }
        self.backend.apply_task_updates(&mut self.snapshot, &mut self.task_update_rev)
    }

    fn drain_async(&mut self) {
        let completed = self.async_rt.drain_completed();
        for msg in completed {
            self.handle_completed(msg);
        }
    }

    fn handle_completed(&mut self, msg: Completed) {
        if msg.key == pages::flows::KEY {
            pages::flows::complete(self, msg.result);
            return;
        }
        if msg.key == pages::settings::save::SAVE_KEY {
            self.complete_settings(msg.result);
            return;
        }
        let key = msg.key.as_str();
        match msg.result {
            Ok(payload) => {
                self.handle_payload(key, payload);
                if let Some(toast) = msg.success_toast {
                    let detail = if self.backend.queue_paused()
                        && matches!(key, "publish.upload" | "publish.download" | "publish.sync_start" | "publish.webdav")
                    {
                        "队列当前已暂停，请到任务队列点击“继续队列”后才会启动"
                    } else {
                        ""
                    };
                    self.async_rt.toast(toast, detail, ToastTone::Success);
                }
            }
            Err(err) => {
                if key == "live.add_room" && self.live.add_pending_request.take().is_none() {
                    return;
                }
                if key == "accounts.refresh" || key == "accounts.delete" {
                    self.accounts.validation_error = Some(err.clone());
                }
                if key == "library.restore" {
                    self.recovery.error = Some(err.clone());
                }
                if key == "publish.preflight" {
                    // Failures must be discarded too when the draft changed
                    // while biliup was checking the previous spec.
                    let applies = self.publish.upload_status.preflight_revision == Some(self.publish.upload_status.revision)
                        && self.publish.preflight_spec.as_ref() == Some(&self.publish.upload_spec());
                    self.publish.preflight_spec = None;
                    if !applies {
                        return;
                    }
                }
                if key == "create.preview" {
                    // Only surface an error if the draft still equals the spec
                    // that failed; a stale worker result cannot invalidate a
                    // newer preview or alarm the user about old inputs.
                    let was = self.create.preview_pending_spec.take();
                    let still_current = was.as_ref() == Some(&self.create.preview_spec());
                    if still_current {
                        self.create.preview_error = Some(err.clone());
                    } else {
                        return;
                    }
                }
                if !msg.silent {
                    let title = match key {
                        "live.add_room" => "添加直播间失败",
                        "accounts.refresh" => "刷新账户失败",
                        "accounts.delete" => "删除账户失败",
                        "publish.preflight" => "上传预检未通过",
                        "publish.remote_video" => "查询目标稿件失败",
                        "publish.remote_videos" => "列出稿件失败",
                        "publish.categories" => "获取投稿分区失败",
                        "publish.recommend_tags" => "获取推荐标签失败",
                        "publish.upload" => "加入上传队列失败",
                        k if k.starts_with("publish.record.") => "投稿记录操作失败",
                        "publish.download" => "加入下载队列失败",
                        "publish.sub.add" => "添加订阅失败",
                        "publish.webdav" => "加入 WebDAV 同步失败",
                        "publish.sub.remove" => "移除订阅失败",
                        "publish.sub.toggle" => "更新订阅失败",
                        "library.restore" => "从应用回收站还原失败",
                        k if k.starts_with("publish.sub.check") => "订阅检查失败",
                        "create.preview" => "生成预览失败",
                        "settings.notify_test" => "发送测试通知失败",
                        "publish.sync_preview" => "同步预检失败",
                        "publish.sync_start" => "加入同步队列失败",
                        k if k.starts_with("live.") => "直播操作失败",
                        _ => "操作失败",
                    };
                    self.async_rt.toast(title, err, ToastTone::Danger);
                }
            }
        }
    }

    fn handle_payload(&mut self, key: &str, payload: Payload) {
        match (key, payload) {
            ("library.restore", Payload::LibraryRestore { original }) => {
                self.recovery.error = None;
                self.recovery.entries = None;
                self.toast("文件已还原", original, ToastTone::Success);
            }
            ("publish.upload", Payload::Text(task)) => {
                if let Some(revision) = self.publish.upload_status.submitting.take() {
                    self.publish.upload_status.submitted = Some((revision, task));
                }
            }
            ("publish.preflight", Payload::Preflight { spec, outcome }) => {
                // Never label an old preflight result as approval of a draft
                // that changed (e.g. a template was applied while biliup ran).
                if self.publish.upload_status.preflight_revision == Some(self.publish.upload_status.revision)
                    && self.publish.upload_status.matches(&spec, self.upload_account_uid(&spec.account_id))
                    && self.publish.upload_spec() == spec {
                    self.publish.preflight = Some(outcome);
                    // Keep the spec the outcome belongs to; review and field
                    // error helpers only show it while the draft still matches.
                    self.publish.preflight_spec = Some(spec);
                }
            }
            ("publish.remote_videos", Payload::RemoteVideoList { account_id, result }) => {
                // Only apply to the account that is still selected.
                if self.publish.upload_account.trim() == account_id {
                    self.publish.remote_videos = Some((account_id, result));
                    self.publish.remote_video_pick.clear();
                }
            }
            ("publish.categories", Payload::UploadCategories { account_id, result }) => {
                if self.publish.upload_account.trim() == account_id {
                    self.publish.upload_categories = Some((account_id, result));
                }
            }
            ("publish.recommend_tags", Payload::UploadTagSuggestions { account_id, title, tid, result }) => {
                if self.publish.upload_account.trim() == account_id
                    && self.publish.upload_title.trim() == title
                    && self.publish.upload_tid == tid
                {
                    self.publish.upload_tag_suggestions = Some(result);
                }
            }
            ("publish.remote_video", Payload::RemoteVideo { account_id, target, result }) => {
                // Ignore a finished lookup whose account or target was changed
                // while biliup was querying; the stale result must never
                // authorise appending to the new target.
                if self.publish.upload_account.trim() == account_id
                    && self.publish.upload_append_to.trim() == target
                {
                    self.publish.remote_video = Some((account_id, target, result));
                }
            }
            ("publish.download", Payload::Text(result)) => {
                self.toast("批量下载", result, ToastTone::Success);
            }
            ("recording.space", Payload::RecordingSpace { directory, available })
                if directory == self.snapshot.settings.records_dir =>
            {
                self.recording_space = available;
            }
            ("settings.notify_test", Payload::Text(count)) => {
                self.async_rt.toast(
                    "测试通知发送成功",
                    format!("已尝试发送到 {count} 个启用目标（使用当前草稿，不会自动保存）"),
                    ToastTone::Success,
                );
            }
            (_, Payload::ToolPreview { tab, input, second, encode, bitmap }) => {
                self.tool_draft_mut(tab).preview_frame = Some((input, second, encode, bitmap));
            }
            ("tools.merge_batch", Payload::MergeBatch { failed_groups, rows }) => {
                let accepted = rows.len() - failed_groups.len();
                let failed = failed_groups.len();
                let draft = self.tool_draft_mut(ToolsTab::Merge);
                draft.merge_groups = failed_groups;
                draft.batch_report = rows;
                self.toast("分组合并", format!("已入队 {accepted} 组，其余 {failed} 组可修正后重试"),
                    if failed == 0 { ToastTone::Success } else { ToastTone::Warning });
            }
            (_, Payload::MediaBatch { tab, rows }) => {
                let accepted = rows.iter().filter(|row| row.outcome.is_ok()).count();
                self.toast("批量媒体处理", format!("已入队 {accepted} 项，未入队 {} 项", rows.len() - accepted),
                    if rows.len() == accepted { ToastTone::Success } else { ToastTone::Warning });
                if let Some(tab) = tab {
                    self.tool_draft_mut(tab).batch_report = rows;
                } else {
                    self.workbench_batch_report = rows;
                }
            }
            ("create.preview", Payload::Preview { spec, path, bitmap }) => {
                self.create.preview_pending_spec = None;
                if self.create.preview_spec() == spec {
                    self.create.preview_bitmap = Some(bitmap);
                    self.create.preview_path = Some(path);
                    self.create.preview_applied_spec = Some(spec);
                    self.create.preview_error = None;
                }
            }
            ("publish.cover_design", Payload::UploadCoverDesign { path, bitmap }) => {
                self.upload_cover_design.complete(path, bitmap);
            }
            ("publish.cover_thumb", Payload::UploadCoverThumb { source, generation, result }) => {
                if self.publish.effective_upload_cover() == source {
                    self.upload_cover_design.complete_thumbnail(&source, generation, result);
                }
            }
            ("preview.original", Payload::OriginalImage { generation, result }) => {
                self.image_preview.complete(generation, result);
            }
            ("live.sync_history", Payload::HistorySync { files, skipped_covers }) => {
                self.publish.add_sync_sources(files.into_iter().map(std::path::PathBuf::from));
                if self.page == Page::Live && self.live.tab == LiveTab::History {
                    self.publish.tab = PublishTab::Sync;
                    self.navigate(Page::Publish);
                } else {
                    self.toast("录制素材已添加到文件同步", "请核对同步清单", ToastTone::Info);
                }
                if skipped_covers > 0 {
                    self.toast("部分封面已跳过", format!("{skipped_covers} 张封面已缺失或校验失败"), ToastTone::Warning);
                }
            }
            ("publish.sync_preview", Payload::SyncPreview { spec, plan }) => {
                if self.publish.sync_task() == Ok(TaskSpec::Sync(spec)) {
                    self.publish.sync_preview = Some(plan);
                }
            }
            ("publish.sync_preview", Payload::WebdavPreview { spec, files }) => {
                if self.publish.sync_task() == Ok(TaskSpec::Webdav(spec)) {
                    self.publish.webdav_preview = Some(files);
                }
            }
            (
                "live.add_room",
                Payload::Rooms { token, auto_record, retry_indices, results },
            ) => {
                if self.live.add_pending_request == Some(token) {
                    self.live.add_pending_request = None;
                    if results.is_empty() {
                        self.toast("请输入直播间号或直播链接", "", ToastTone::Warning);
                    } else if retry_indices.is_empty() {
                        self.live.add_room_input.clear();
                        self.live.add_results = results;
                        self.live.add_results_auto_record = auto_record;
                    } else {
                        for (index, result) in retry_indices.into_iter().zip(results) {
                            self.live.add_results[index] = result;
                        }
                    }
                }
            }
            (key, Payload::Cover { avatar, generation, url, bitmap }) if key.starts_with("live.cover.") => {
                let images = if avatar { &mut self.live.avatars } else { &mut self.live.covers };
                images.complete(url, generation, bitmap);
            }
            (key, Payload::Subscription(sub)) if key == "publish.sub.add" => {
                self.publish.sub_url.clear();
                self.publish.sub_include_existing = false;
                let info = if sub.include_existing {
                    "正在检查并加入已有投稿…"
                } else {
                    "正在读取合集，建立已有视频的基线…"
                };
                self.toast("订阅已添加", info, ToastTone::Success);
                self.check_subscription(&sub.id);
            }
            (_, Payload::SubscriptionCheck(check)) => self.show_subscription_checks(vec![check], true),
            (_, Payload::SubscriptionsChecked(checks)) => self.show_subscription_checks(checks, true),
            _ => {}
        }
    }

    pub(crate) fn recording_space_checked(&self) -> bool {
        self.recording_space_checked.as_ref()
            .is_some_and(|(path, _)| path == &self.snapshot.settings.records_dir)
            && (self.recording_space.is_some() || !self.async_rt.is_pending("recording.space"))
    }

    fn maybe_periodic(&mut self, ui: &mut Ui<'_>) {
        let active = self.snapshot.tasks.iter().any(|t| !t.status.is_terminal());
        let live_page = matches!(self.page, Page::Dashboard | Page::Live);
        let directory = &self.snapshot.settings.records_dir;
        if self.recording_space_checked.as_ref().is_some_and(|(path, _)| path != directory) {
            self.recording_space = None;
            self.recording_space_checked = None;
        }
        if live_page || (self.page == Page::Settings && self.settings.tab == SettingsTab::Notifications) {
            let due = self.recording_space_checked.as_ref().is_none_or(|(_, last)| last.elapsed() >= Duration::from_secs(30));
            if due && !self.async_rt.is_pending("recording.space") {
                let directory = directory.clone();
                self.recording_space_checked = Some((directory.clone(), Instant::now()));
                self.async_rt.spawn(self.backend.clone(), "recording.space", true, None, move |_| {
                    let available = bililiveloom_core::backend::recording_available_bytes(Path::new(&directory)).ok();
                    Ok(Payload::RecordingSpace { directory, available })
                });
            }
            ui.request_repaint_after(Duration::from_secs(30));
        }
        // Monitoring is driven by the recorder. Only visible clocks need a tick.
        if active || (live_page && self.snapshot.stats.active_recordings > 0) {
            ui.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn show_toast(&mut self, ui: &mut Ui<'_>) {
        while let Some(toast) = self.async_rt.pop_toast() {
            let mut t = ui.toast(&toast.text);
            if !toast.detail.is_empty() {
                t = t.description(&toast.detail);
            }
            match toast.tone {
                ToastTone::Info => { t.primary(); }
                ToastTone::Success => { t.success(); }
                ToastTone::Warning => { t.warning(); }
                ToastTone::Danger => { t.danger(); }
            }
        }
    }

    fn toast(&mut self, text: impl Into<String>, detail: impl Into<String>, tone: ToastTone) {
        self.async_rt.toast(text, detail, tone);
    }

    // ---------------------------------------------------------------------
    // File dialogs and drag/drop
    // ---------------------------------------------------------------------

    fn handle_file_dialogs(&mut self, ui: &Ui<'_>) {
        let one = |key: &str| ui.file_dialog_result(key).and_then(|p| p.first().cloned());
        let many = |key: &str| ui.file_dialog_result(key).map(|p| p.to_vec()).unwrap_or_default();

        if let Some(p) = one("create.video") {
            self.create.video = p.to_string_lossy().into_owned();
            self.create.auto_upload = false;
            self.create.sync_output(&self.backend);
        }
        let create_files = many("create.files");
        if !create_files.is_empty() {
            let paths: Vec<std::path::PathBuf> = create_files.into_iter().map(std::path::PathBuf::from).collect();
            self.handle_dropped(&paths);
        }
        if let Some(p) = one("create.subtitle") {
            self.create.subtitle = p.to_string_lossy().into_owned();
        }
        if let Some(p) = one("create.output") {
            self.create.output = p.to_string_lossy().into_owned();
            self.create.output_edited = true;
            self.create.auto_upload = false;
        }
        if let Some(p) = one("create.fonts_dir") {
            self.create.fonts_dir = p.to_string_lossy().into_owned();
        }
        for key in ["clip.open", "clip.save", "clip.editor", "clip.bind"] {
            if let Some(path) = one(key) {
                let backend = self.backend.clone();
                let draft = self.tool_draft_mut(ToolsTab::Clip);
                crate::pages::tools::clip::dialog_result(draft, &backend, key, &path);
            }
        }
        for (tab, _, _) in ToolsTab::ALL {
            let input = one(&tab.request_key("input"));
            let output = one(&tab.request_key("output"));
            let merge = many(&tab.request_key("merge"));
            let batch = many(&tab.request_key("sources"));
            if input.is_none() && output.is_none() && merge.is_empty() && batch.is_empty() {
                continue;
            }
            let backend = self.backend.clone();
            let draft = self.tool_draft_mut(tab);
            if let Some(path) = input {
                draft.input = path.to_string_lossy().into_owned();
                draft.sync_output(&backend);
            }
            if let Some(path) = output {
                draft.output = path.to_string_lossy().into_owned();
                draft.output_edited = true;
            }
            for path in merge {
                let path = path.to_string_lossy().into_owned();
                if !draft.merge_inputs.contains(&path) {
                    draft.merge_inputs.push(path);
                }
            }
            if !batch.is_empty() {
                draft.set_inputs(&backend, batch.iter().filter(|path| path.is_file()).map(|path| path.to_string_lossy().into_owned()).collect());
            }
        }
        if let Some(path) = one("live.relocate_video") {
            if let Some(id) = self.live.relocate_history_id.take() {
                self.async_rt.spawn(self.backend.clone(), "live.relocate_video", false, Some("录像位置已更新"), move |backend| {
                    backend.relocate_recorded_video(&id, &path).map(|_| Payload::None)
                });
            }
        }
        let upload_added = many("publish.upload.add");
        if !upload_added.is_empty() {
            self.publish.upload_view = UploadView::Edit;
            for p in upload_added {
                self.add_upload_file(&p);
            }
            if self.publish.upload_title.trim().is_empty() {
                if let Some(first) = self.publish.upload_files.first() {
                    self.publish.upload_title = Path::new(first)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                }
            }
            self.publish.preflight = None;
        }
        if let Some(p) = one("publish.upload.cover") {
            self.publish.upload_cover = p.to_string_lossy().into_owned();
            self.publish.upload_cover_cleared = false;
            self.publish.preflight = None;
        }
        if let Some(p) = one("publish.download.dir") {
            self.publish.download_dir = p.to_string_lossy().into_owned();
        }
        if let Some(p) = one("publish.sub.dir") {
            self.publish.sub_dir = p.to_string_lossy().into_owned();
        }
        if let Some(p) = one("publish.sub.edit.dir") {
            // Only apply when the inline subscription editor that opened the
            // dialog is still active; a stale result must not overwrite it.
            if self.publish.sub_edit_id.is_some() {
                self.publish.sub_edit_dir = p.to_string_lossy().into_owned();
            }
        }
        self.publish.add_sync_sources(many("publish.sync.files").into_iter().chain(one("publish.sync.source")));
        if let Some(p) = one("publish.sync.destination") {
            if let Some(editor) = &mut self.publish.sync_editor {
                editor.directory = p.to_string_lossy().into_owned();
            }
        }

        // Settings path pickers.
        let d = &mut self.settings.draft;
        if let Some(p) = one("settings.ffmpeg") { d.ffmpeg_path = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.ffprobe") { d.ffprobe_path = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.danmaku") { d.danmaku_factory_path = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.mesio") { d.mesio_path = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.biliup") { d.biliup_path = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.output_dir") { d.output_dir = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.records_dir") { d.records_dir = p.to_string_lossy().into_owned(); }
        if let Some(p) = one("settings.downloads_dir") { d.downloads_dir = p.to_string_lossy().into_owned(); }

        if let Some(p) = one("settings.backup_export") {
            match self.backend.export_settings() {
                Ok(text) => match fsutil::write_atomic(&p, text.as_bytes()) {
                    Ok(()) => {
                        let text = format!("设置备份已保存到 {}。不含通知渠道和登录凭据。", p.display());
                        self.settings.backup_message = text.clone();
                        self.toast("设置备份已导出", "不含通知渠道、登录凭据和任务记录", ToastTone::Success);
                    }
                    Err(err) => self.toast("写入设置备份失败", &err.to_string(), ToastTone::Danger),
                },
                Err(err) => self.toast("导出设置失败", &err, ToastTone::Danger),
            }
        }
        if let Some(p) = one("settings.backup_import") {
            match fs::read_to_string(&p).map_err(|e| format!("无法读取备份：{e}")).and_then(|text| self.backend.import_settings(&text)) {
                Ok(settings) => {
                    self.settings.backup_message = backup_preview(&self.snapshot.settings, &settings);
                    self.settings.save.import = Some(settings);
                }
                Err(err) => self.toast("导入设置备份失败", &err, ToastTone::Danger),
            }
        }
        if let Some(p) = one("tasks.diag_export") {
            self.export_task_diagnostics(&p);
        }
    }

    fn export_task_diagnostics(&mut self, path: &Path) {
        let Some(id) = self.tasks.selected_id.clone() else {
            self.toast("请选择任务", "先选中一条任务再导出诊断", ToastTone::Warning);
            return;
        };
        let Some(task) = self.snapshot.tasks.iter().find(|t| t.id == id) else {
            self.toast("任务不存在", "", ToastTone::Warning);
            return;
        };
        let tools: Vec<_> = self.snapshot.tools.tools.iter()
            .map(|tool| serde_json::json!({"key": tool.key, "available": tool.available}))
            .collect();
        let doc = serde_json::json!({
            "schema": "bililiveloom/task-diagnostics",
            "version": 2,
            "exported_at": chrono::Utc::now(),
            "application_version": env!("CARGO_PKG_VERSION"),
            "task": {
                "kind": task.spec.kind().label(),
                "status": task.status.label(),
                "progress": task.progress,
                "created_at": task.created_at,
                "started_at": task.started_at,
                "finished_at": task.finished_at,
                "outputs": task.outputs.len(),
                "has_error": task.error.is_some(),
                "retained_log_lines": task.logs.len(),
                "automated": task.automated,
            },
            "tools": tools,
            "recorder_running": self.snapshot.recorder.running,
        });
        match serde_json::to_string_pretty(&doc) {
            Ok(text) => match fsutil::write_atomic(path, text.as_bytes()) {
                Ok(()) => self.toast("诊断报告已导出", path.to_string_lossy().into_owned(), ToastTone::Success),
                Err(err) => self.toast("写入诊断报告失败", &err.to_string(), ToastTone::Danger),
            },
            Err(err) => self.toast("生成诊断报告失败", &err.to_string(), ToastTone::Danger),
        }
    }

    fn handle_dropped(&mut self, paths: &[PathBuf]) {
        match self.page {
            Page::Create => {
                let mut picked = 0usize;
                for path in paths {
                    if path.is_dir() {
                        continue;
                    }
                    let ext = extension_lower(&path.to_string_lossy());
                    if is_video_ext(&ext) && self.create.video.trim().is_empty() {
                        self.create.video = path.to_string_lossy().into_owned();
                        self.create.auto_upload = false;
                        picked += 1;
                    } else if is_subtitle_ext(&ext) && self.create.subtitle.trim().is_empty() {
                        self.create.subtitle = path.to_string_lossy().into_owned();
                        picked += 1;
                    }
                }
                self.create.sync_output(&self.backend);
                if picked > 0 {
                    self.toast("已放入工作台", "路径较长时可在页面里直接修改", ToastTone::Info);
                }
            }
            Page::Tools => {
                if self.tools.tab == ToolsTab::Clip && paths.iter().filter(|path| path.is_file()).take(2).count() > 1 {
                    self.toast("切片只接受一个视频", "请拖入单个视频文件", ToastTone::Warning);
                    return;
                }
                if self.tools.tab.accepts_batch() {
                    let inputs: Vec<_> = paths.iter().filter(|path| path.is_file())
                        .map(|path| path.to_string_lossy().into_owned()).collect();
                    self.tools.set_inputs(&self.backend, inputs);
                    return;
                }
                let mut picked = false;
                for path in paths {
                    if path.is_dir() {
                        continue;
                    }
                    let count = if self.tools.tab == ToolsTab::Merge {
                        let s = path.to_string_lossy().into_owned();
                        if !self.tools.merge_inputs.contains(&s) {
                            self.tools.merge_inputs.push(s);
                        }
                        self.tools.merge_inputs.len()
                    } else {
                        self.tools.input = path.to_string_lossy().into_owned();
                        1
                    };
                    picked = count > 0;
                }
                if picked {
                    self.tools.sync_output(&self.backend);
                    self.toast("素材已放入当前工具", "", ToastTone::Info);
                }
            }
            Page::Publish => {
                if self.publish.tab == PublishTab::Sync {
                    if self.publish.sync_editor.is_none() {
                        self.publish.add_sync_sources(paths.iter().cloned());
                    }
                    return;
                }
                let mut added = 0usize;
                for path in paths {
                    let extension = extension_lower(&path.to_string_lossy());
                    if !self.publish.upload_append_mode && path.is_file()
                        && matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp")
                    {
                        self.publish.upload_cover = path.to_string_lossy().into_owned();
                        self.publish.upload_cover_cleared = false;
                        self.publish.preflight = None;
                        continue;
                    }
                    if path.is_file() && is_video_ext(&extension) && self.add_upload_file(path) {
                        added += 1;
                    }
                }
                if added > 0 {
                    self.publish.tab = PublishTab::Upload;
                    self.publish.upload_view = UploadView::Edit;
                    self.publish.preflight = None;
                    if self.publish.upload_title.trim().is_empty() {
                        if let Some(first) = self.publish.upload_files.first() {
                            self.publish.upload_title = Path::new(first)
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default();
                        }
                    }
                    self.toast("文件已加入上传列表", "", ToastTone::Info);
                }
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------------
    // Worker operations (called from page actions)
    // ---------------------------------------------------------------------


    pub fn refresh_live(&mut self) {
        self.live.covers.refresh();
        self.live.avatars.refresh();
        self.async_rt.last_live_sync = Instant::now();
        self.async_rt.spawn(self.backend.clone(), "live.sync", false, Some("直播状态已刷新"), |b| {
            b.sync_live().map(|_| Payload::None)
        });
    }

    pub fn ensure_room_image(&mut self, room_id: u32, url: &str, avatar: bool) {
        let url = url.trim();
        let images = if avatar { &mut self.live.avatars } else { &mut self.live.covers };
        if !images.needs_request(room_id, url)
            || !self.async_rt.image_worker_available() {
            return;
        }
        let key = format!("live.cover.{avatar}.{:016x}", crate::covers::url_key(url));
        if self.async_rt.is_pending(&key) { return; }
        let (generation, after) = images.request_version();
        let cache = crate::covers::cache_dir(&self.snapshot.data_dir);
        let url = url.to_string();
        self.async_rt.spawn(self.backend.clone(), key, true, None, move |_| {
            let bitmap = crate::covers::fetch_cover(&url, &cache, after, avatar);
            Ok(Payload::Cover { avatar, generation, url, bitmap })
        });
    }

    pub fn open_room_cover(&mut self, url: &str) {
        if !url.trim().is_empty() {
            self.image_preview.open(url.trim().to_string(), true);
        }
    }

    pub fn add_live_room(&mut self, retry: bool) {
        if self.async_rt.is_pending("live.add_room") {
            return;
        }
        let (input, auto_record, retry_indices) = if retry {
            let (indices, references): (Vec<_>, Vec<_>) = self
                .live
                .add_results
                .iter()
                .enumerate()
                .filter(|(_, result)| result.status.can_retry())
                .map(|(index, result)| (index, result.reference.as_str()))
                .unzip();
            (references.join("\n"), self.live.add_results_auto_record, indices)
        } else {
            (self.live.add_room_input.trim().to_string(), self.live.auto_record, Vec::new())
        };
        if input.is_empty() {
            self.toast("请输入直播间号或直播链接", "", ToastTone::Warning);
            return;
        }
        self.live.add_request_seq = self.live.add_request_seq.wrapping_add(1);
        let token = self.live.add_request_seq;
        self.live.add_pending_request = Some(token);
        self.async_rt.spawn(self.backend.clone(), "live.add_room", false, None, move |b| {
            Ok(Payload::Rooms {
                token,
                auto_record,
                retry_indices,
                results: b.add_rooms(&input, auto_record),
            })
        });
        if !self.async_rt.is_pending("live.add_room") {
            self.live.add_pending_request = None;
        }
    }

    pub fn refresh_accounts(&mut self, silent: bool) {
        if self.async_rt.is_pending("accounts.refresh") {
            return;
        }
        self.accounts.validation_error = None;
        self.async_rt.spawn(
            self.backend.clone(),
            "accounts.refresh",
            silent,
            if silent { None } else { Some("账户列表已刷新") },
            |b| b.refresh_accounts().map(|_| Payload::None),
        );
    }

    pub fn login_alias(&mut self, name: &str) {
        self.accounts.validation_error = self.backend.launch_account_login(name).err();
        if self.page != Page::Accounts && self.accounts.validation_error.is_none() {
            self.navigate(Page::Accounts);
        }
    }

    pub fn check_upload_record(&mut self, id: &str) {
        let key = format!("publish.record.check.{id}");
        if self.async_rt.is_pending(&key) {
            return;
        }
        let id = id.to_string();
        self.async_rt.spawn(self.backend.clone(), key, false, None, move |b| {
            b.check_upload_record(&id).map(|_| Payload::None)
        });
    }

    pub fn run_upload_post_step(&mut self, id: &str, kind: &str, confirmed_missing: bool) {
        let key = format!("publish.record.step.{id}.{kind}");
        if self.async_rt.is_pending(&key) {
            return;
        }
        let id = id.to_string();
        let kind = kind.to_string();
        self.async_rt.spawn(self.backend.clone(), key, false, None, move |b| {
            if confirmed_missing {
                b.retry_unknown_upload_post_step(&id, &kind).map(|_| Payload::None)
            } else {
                b.run_upload_post_step(&id, &kind).map(|_| Payload::None)
            }
        });
    }

    pub fn recycle_upload_sources(&mut self, id: &str, explicit: bool) {
        let key = format!("publish.record.recycle.{id}");
        if self.async_rt.is_pending(&key) {
            return;
        }
        let id = id.to_string();
        self.async_rt.spawn(self.backend.clone(), key, false, None, move |b| {
            b.recycle_upload_sources(&id, explicit).map(|_| Payload::None)
        });
    }

    pub fn confirm_upload_record_not_submitted(&mut self, id: &str) {
        let key = format!("publish.record.confirm.{id}");
        if self.async_rt.is_pending(&key) {
            return;
        }
        let id = id.to_string();
        self.async_rt.spawn(self.backend.clone(), key, false, None, move |b| {
            b.confirm_upload_record_not_submitted(&id).map(|_| Payload::None)
        });
    }

    pub fn retry_upload_record(&mut self, id: &str) {
        let key = format!("publish.record.retry.{id}");
        if self.async_rt.is_pending(&key) {
            return;
        }
        let id = id.to_string();
        self.async_rt.spawn(self.backend.clone(), key, false, None, move |b| {
            b.retry_upload_record(&id).map(|_| Payload::None)
        });
    }

    pub fn upload_account_uid(&self, account_id: &str) -> Option<u64> {
        self.snapshot
            .accounts
            .accounts
            .iter()
            .find(|account| account.id == account_id.trim())
            .and_then(|account| account.uid)
    }

    /// Read-only lookup of the append target: original title, owner UID and
    /// current parts, used to confirm the target belongs to the selected
    /// account before appending parts.
    pub fn lookup_remote_video(&mut self) {
        let account_id = self.publish.upload_account.trim().to_string();
        let target = self.publish.upload_append_to.trim().to_string();
        if target.is_empty() {
            self.toast("无法核对目标稿件", "请先填写目标稿件 BV / av 号", ToastTone::Warning);
            return;
        }
        if account_id.is_empty() {
            self.toast("无法核对目标稿件", "请先选择上传账户", ToastTone::Warning);
            return;
        }
        if let Err(target_error) = bililiveloom_core::biliup::normalize_video_target(&target) {
            self.toast("目标稿件格式无效", target_error, ToastTone::Warning);
            return;
        }
        self.publish.remote_video = None;
        let lookup_target = target.clone();
        self.async_rt.spawn(self.backend.clone(), "publish.remote_video", false, None, move |b| {
            let result = b.get_remote_video(&account_id, &lookup_target);
            Ok(Payload::RemoteVideo {
                account_id,
                target: lookup_target,
                result,
            })
        });
    }

    /// Read-only listing of the selected account's submissions for picking an
    /// append target. Selecting an entry still triggers a fresh detail lookup
    /// so ownership and current parts are verified before appending.
    pub fn list_remote_videos(&mut self) {
        let account_id = self.publish.upload_account.trim().to_string();
        if account_id.is_empty() {
            self.toast("无法列出稿件", "请先选择上传账户", ToastTone::Warning);
            return;
        }
        if !self.upload_account_ready(&account_id) {
            self.toast("无法列出稿件", "所选账户不可用，请先在账户页登录", ToastTone::Warning);
            return;
        }
        self.publish.remote_videos = None;
        let list_account = account_id.clone();
        self.async_rt.spawn(self.backend.clone(), "publish.remote_videos", false, None, move |b| {
            let result = b.list_remote_videos(&list_account);
            Ok(Payload::RemoteVideoList { account_id: list_account, result })
        });
    }

    pub fn load_upload_categories(&mut self) {
        let account_id = self.publish.upload_account.trim().to_string();
        if account_id.is_empty() || !self.upload_account_ready(&account_id) {
            self.toast("无法获取分区", "请先选择可用的上传账户", ToastTone::Warning);
            return;
        }
        self.publish.upload_categories = None;
        let query_account = account_id.clone();
        self.async_rt.spawn(self.backend.clone(), "publish.categories", false, None, move |b| {
            let result = b.list_upload_categories(&query_account);
            Ok(Payload::UploadCategories { account_id: query_account, result })
        });
    }

    pub fn load_tag_suggestions(&mut self) {
        let account_id = self.publish.upload_account.trim().to_string();
        if account_id.is_empty() || !self.upload_account_ready(&account_id) {
            self.toast("无法获取推荐标签", "请先选择可用的上传账户", ToastTone::Warning);
            return;
        }
        let title = self.publish.upload_title.trim().to_string();
        let tid = self.publish.upload_tid;
        self.publish.upload_tag_suggestions = None;
        let query_account = account_id.clone();
        self.async_rt.spawn(self.backend.clone(), "publish.recommend_tags", false, None, move |b| {
            let result = b.recommend_upload_tags(&query_account, &title, tid);
            Ok(Payload::UploadTagSuggestions { account_id: query_account, title, tid, result })
        });
    }

    pub fn upload_account_ready(&self, account_id: &str) -> bool {
        self.snapshot.accounts.accounts.iter().any(|account| {
            account.id == account_id.trim() && account.is_usable()
        })
    }

    pub fn preflight_upload(&mut self, spec: UploadSpec) {
        if self.async_rt.is_pending("publish.preflight") || self.async_rt.is_pending("publish.upload")
            || !self.publish.upload_status.matches(&spec, self.upload_account_uid(&spec.account_id)) {
            return;
        }
        self.publish.preflight = None;
        self.publish.preflight_spec = Some(spec.clone());
        self.publish.upload_status.preflight_revision = Some(self.publish.upload_status.revision);
        let verify = self.publish.upload_status.verifier();
        let verify_after = self.publish.upload_status.verifier();
        self.async_rt.spawn(self.backend.clone(), "publish.preflight", false, None, move |b| {
            verify()?;
            let outcome = b.preflight_upload(&spec)?;
            verify_after()?;
            Ok(Payload::Preflight { spec, outcome })
        });
    }

    /// Generate a single burn-in preview frame for the current Create draft.
    /// The worker uses the same subtitle conversion and libass path as Burn.
    pub fn render_create_preview(&mut self) {
        let spec = self.create.preview_spec();
        if let Err(err) = spec.validate() {
            self.create.preview_error = Some(err);
            return;
        }
        self.create.preview_error = None;
        self.create.preview_pending_spec = Some(spec.clone());
        self.async_rt.spawn(self.backend.clone(), "create.preview", false, None, move |b| {
            let path = b.render_preview(&spec)?;
            let bitmap = crate::covers::read_image(Path::new(&path), crate::covers::Layout::Original)?;
            Ok(Payload::Preview { spec, path, bitmap })
        });
    }

    pub fn submit_upload(&mut self) {
        let status = &self.publish.upload_status;
        if self.async_rt.is_pending("publish.upload") || self.async_rt.is_pending("publish.preflight")
            || status.already_sent() {
            return;
        }
        let Some(spec) = status.spec.clone() else { return; };
        let plan = self.publish.upload_plan();
        if plan.spec != spec || !status.matches(&spec, self.upload_account_uid(&spec.account_id))
            || (spec.append_only && status.confirming != Some(status.revision)) {
            self.toast("投稿资料已变化", "请重新核对投稿预览", ToastTone::Warning);
            return;
        }
        if let Err(err) = self.publish.validate_upload_variables(&plan)
            .and_then(|_| validate_spec(&TaskSpec::Upload(spec.clone()))) {
            self.toast("请检查投稿资料", err, ToastTone::Warning);
            return;
        }
        let append_mode = spec.append_only || !spec.append_to.trim().is_empty();
        if append_mode {
            // Appending mutates an existing video's part list. The target must
            // have been looked up for this account and confirmed as owned.
            let uid = self.upload_account_uid(&spec.account_id);
            if let Err(err) = self.publish.remote_video_verified(uid) {
                self.toast("追加前需要核对目标稿件", err, ToastTone::Warning);
                return;
            }
        }
        if !self.upload_account_ready(&spec.account_id) {
            self.toast(
                "上传账户不可用",
                "请先在账户页登录可用的 B 站账号，并在上传页选择该账户",
                ToastTone::Warning,
            );
            return;
        }
        let verify = self.publish.upload_status.verifier();
        let uid = self.upload_account_uid(&spec.account_id);
        self.publish.upload_status.submitting = Some(self.publish.upload_status.revision);
        self.publish.upload_status.confirming = None;
        self.async_rt.spawn(self.backend.clone(), "publish.upload", false, Some(if append_mode { "已加入追加分 P 队列" } else { "已加入上传队列" }), move |b| {
            verify()?;
            if let Some(issue) = upload_source_issues(&spec, true).into_iter().next() { return Err(issue); }
            if !b.snapshot().accounts.accounts.iter().any(|a| a.id == spec.account_id && a.uid == uid && a.is_usable()) {
                return Err("上传账户已变化，请重新核对".into());
            }
            b.add_manual_upload(spec).map(|task| Payload::Text(task.id))
        });
        self.publish.preflight = None;
    }

    /// Persist the current upload draft as a named metadata template. Called
    /// after the overwrite confirmation when a template with this name exists.
    pub fn save_upload_template_named(&mut self, name: &str, existed: bool) {
        let name = name.trim().to_string();
        match self.backend.save_upload_template(&name, self.publish.upload_template()) {
            Ok(saved) => {
                self.publish.upload_template_id = saved.id.clone();
                self.publish.upload_template_name.clear();
                self.toast(
                    if existed { "投稿模板已更新" } else { "投稿模板已保存" },
                    format!("{} · 只保存文案与发布选项，不含文件、账号、封面", saved.name),
                    ToastTone::Success,
                );
            }
            Err(err) => self.toast("保存投稿模板失败", err, ToastTone::Warning),
        }
    }

    pub fn delete_upload_template_by_id(&mut self, id: &str) {
        match self.backend.delete_upload_template(id) {
            Ok(()) => {
                if self.publish.upload_template_id == id {
                    self.publish.upload_template_id.clear();
                }
                self.toast("投稿模板已删除", "当前上传表单的内容不受影响", ToastTone::Info);
            }
            Err(err) => self.toast("删除投稿模板失败", err, ToastTone::Warning),
        }
    }

    pub fn submit_download(&mut self) {
        let entries = self.publish.download_batch();
        if !entries.iter().any(|(_, result)| result.is_ok()) {
            self.toast("下载信息不完整", "请填写至少一条有效链接", ToastTone::Warning);
            return;
        }
        self.async_rt.spawn(self.backend.clone(), "publish.download", false, None, move |backend| {
            let mut added = 0;
            let mut skipped = 0;
            let mut errors = Vec::new();
            let mut seen = Vec::new();
            for task in backend.snapshot().tasks {
                if !matches!(task.status, TaskStatus::Failed | TaskStatus::Cancelled) {
                    if let TaskSpec::Download(mut spec) = task.spec {
                        spec.account.clear();
                        seen.push(spec);
                    }
                }
            }
            for (line, result) in entries {
                let spec = match result {
                    Ok(spec) => spec,
                    Err(error) => {
                        errors.push(format!("第 {line} 行 {error}"));
                        continue;
                    }
                };
                if seen.iter().any(|existing| bililiveloom_core::download_batch::same_download_request(existing, &spec)) {
                    skipped += 1;
                    continue;
                }
                match backend.add_task(TaskSpec::Download(spec.clone())) {
                    Ok(_) => { added += 1; seen.push(spec); }
                    Err(error) => errors.push(format!("第 {line} 行 {error}")),
                }
            }
            let summary = format!("已入队 {added} 项，跳过重复 {skipped} 项");
            if errors.is_empty() {
                Ok(Payload::Text(summary))
            } else {
                Err(format!("{summary}，失败 {} 项。{}", errors.len(),
                    errors.into_iter().take(3).collect::<Vec<_>>().join(" / ")))
            }
        });
    }

    pub fn preview_sync(&mut self) {
        let (preset, spec) = match self.publish.checked_sync_task(&self.backend.synchronizers()) {
            Ok(task) => task,
            Err(error) => return self.toast("同步信息不完整", error, ToastTone::Warning),
        };
        self.publish.clear_sync_preview();
        self.async_rt.spawn(self.backend.clone(), "publish.sync_preview", false, None, move |b| {
            let preview = match spec {
                TaskSpec::Sync(spec) => {
                    let plan = plan_sync(&spec, 50_000)?;
                    Payload::SyncPreview { spec, plan }
                }
                TaskSpec::Webdav(spec) => {
                    let files = bililiveloom_core::webdav::collect_files(&spec)?;
                    Payload::WebdavPreview { spec, files }
                }
                _ => return Err("同步方式无效".into()),
            };
            PublishForm::check_sync_target(&preset, &b.synchronizers())?;
            Ok(preview)
        });
    }

    pub fn submit_sync(&mut self) {
        let (preset, spec) = match self.publish.checked_sync_task(&self.backend.synchronizers()) {
            Ok(task) => task,
            Err(error) => return self.toast("同步信息不完整", error, ToastTone::Warning),
        };
        self.async_rt.spawn(self.backend.clone(), "publish.sync_start", false, Some("已加入同步队列"), move |b| {
            match &spec {
                TaskSpec::Sync(local) => { plan_sync(local, 50_000)?; }
                TaskSpec::Webdav(remote) => {
                    bililiveloom_core::webdav::check_saved_credential(remote)?;
                    bililiveloom_core::webdav::collect_files(remote)?;
                }
                _ => return Err("同步方式无效".into()),
            }
            // Planning large folders can outlive edits made in the flow editor.
            PublishForm::check_sync_target(&preset, &b.synchronizers())?;
            b.add_task(spec).map(|_| Payload::None)
        });
    }

    pub fn add_subscription(&mut self) {
        let url = self.publish.sub_url.trim().to_string();
        let include_existing = self.publish.sub_include_existing;
        let quality = self.publish.sub_quality().to_string();
        let dir = self.publish.sub_dir.trim().to_string();
        let account = self.publish.sub_account.trim().to_string();
        let account = if account.is_empty() {
            ANONYMOUS_ACCOUNT_ID.to_string()
        } else {
            account
        };
        if let Err(err) = bililiveloom_core::subscription::parse_subscription_url(&url) {
            self.toast("订阅链接不正确", err, ToastTone::Warning);
            return;
        }
        self.async_rt.spawn(self.backend.clone(), "publish.sub.add", false, None, move |b| {
            b.add_subscription_with_history(&url, &quality, &dir, &account, include_existing)
                .map(Payload::Subscription)
        });
    }

    pub fn check_subscription(&mut self, id: &str) {
        let key = format!("publish.sub.check.{id}");
        if self.async_rt.is_pending(&key) {
            return;
        }
        let id = id.to_string();
        self.async_rt.spawn(self.backend.clone(), key, false, None, move |b| {
            b.check_subscription(&id).map(Payload::SubscriptionCheck)
        });
    }

    pub fn check_all_subscriptions(&mut self, force: bool) {
        if self.async_rt.is_pending("publish.sub.check_all") {
            return;
        }
        self.async_rt.spawn(self.backend.clone(), "publish.sub.check_all", false, None, move |b| {
            Ok(Payload::SubscriptionsChecked(b.check_due_subscriptions(force)))
        });
    }

    fn show_subscription_checks(&mut self, checks: Vec<SubscriptionCheck>, manual: bool) {
        if checks.is_empty() {
            if manual {
                self.toast("没有可检查的订阅", "先添加一个 B 站合集或系列，或启用已有订阅", ToastTone::Info);
            }
            return;
        }
        if checks.len() == 1 && checks[0].error.is_none() && checks[0].baseline {
            let c = &checks[0];
            self.toast(
                "订阅基线已建立",
                format!("{}：记录 {} 条已有投稿；之后的检查只下载新发布的内容", c.name, c.listed),
                ToastTone::Success,
            );
            return;
        }
        let queued: usize = checks.iter().map(|c| c.queued_task_ids.len()).sum();
        if queued > 0 {
            let names: Vec<&str> = checks.iter().filter(|c| !c.queued_task_ids.is_empty()).map(|c| c.name.as_str()).collect();
            self.toast(
                format!("已加入 {queued} 条订阅下载"),
                if self.backend.queue_paused() {
                    format!("{}：已加入下载队列 · 队列当前已暂停，请到任务队列点击“继续队列”后才会启动", names.join("、"))
                } else {
                    format!("{}：已加入下载队列", names.join("、"))
                },
                ToastTone::Success,
            );
        }
        let failed: Vec<&SubscriptionCheck> = checks.iter().filter(|c| c.error.is_some()).collect();
        for c in failed.iter().take(3) {
            let detail = c.error.as_deref().unwrap_or("").chars().take(300).collect::<String>();
            self.toast("订阅检查出错", format!("{}：{detail}", c.name), ToastTone::Warning);
        }
        if queued == 0 && failed.is_empty() && manual {
            self.toast("订阅检查完成", format!("已检查 {} 个订阅，没有新投稿", checks.len()), ToastTone::Info);
        }
    }

    pub fn navigate(&mut self, page: Page) {
        if self.page != page { self.image_preview.close(); }
        if self.page == page {
            return;
        }
        self.previous_page = self.page;
        self.page = page;
        self.on_page_enter();
    }

    fn on_page_enter(&mut self) {
        if self.page == Page::Settings {
            self.recovery.entries = None;
        }
        if self.page == Page::Accounts && !self.backend.account_logins().iter().any(|op| op.phase.pending()) {
            self.refresh_accounts(true);
        }
    }

    pub fn open_recovery(&mut self) {
        self.navigate(Page::Settings);
        self.settings.tab = SettingsTab::Backup;
        self.recovery.entries = None;
    }

    /// Seed the task detail / Create / Tools forms with an existing file.
    pub fn use_in_create(&mut self, video: &str, subtitle: Option<&str>) {
        self.create.auto_upload = false;
        self.create.video = video.to_string();
        self.create.subtitle = subtitle.unwrap_or("").to_string();
        self.create.output_edited = false;
        self.create.sync_output(&self.backend);
        self.navigate(Page::Create);
    }

    fn tool_draft_mut(&mut self, tab: ToolsTab) -> &mut ToolsForm {
        if tab == self.tools.tab {
            return &mut self.tools;
        }
        self.tool_drafts.entry(tab).or_insert_with(|| {
            let mut draft = ToolsForm::new(&self.snapshot.settings);
            draft.tab = tab;
            draft
        })
    }

    pub fn select_tool(&mut self, tab: ToolsTab) {
        if tab == self.tools.tab {
            return;
        }
        let next = self.tool_drafts.remove(&tab).unwrap_or_else(|| {
            let mut draft = ToolsForm::new(&self.snapshot.settings);
            draft.tab = tab;
            draft
        });
        let previous = std::mem::replace(&mut self.tools, next);
        self.tool_drafts.insert(previous.tab, previous);
    }

    pub fn use_in_tools(&mut self, tab: ToolsTab, input: &str) {
        self.select_tool(tab);
        self.tools.batch_inputs.clear();
        self.tools.input = input.to_string();
        self.tools.output_edited = false;
        self.tools.output.clear();
        self.tools.overwrite = false;
        self.tools.sync_output(&self.backend);
        self.navigate(Page::Tools);
    }

    pub fn open_upload_record(&mut self, task: String) {
        self.publish.tab = PublishTab::Upload;
        self.publish.upload_view = UploadView::Records;
        self.publish.upload_record_task_filter = Some(task);
        self.navigate(Page::Publish);
    }

    pub fn use_in_upload(&mut self, files: Vec<String>, title: Option<String>) {
        self.publish.upload_files = files;
        self.publish.upload_recording = None;
        if let Some(title) = title {
            self.publish.upload_title = title;
        }
        self.publish.preflight = None;
        self.publish.tab = PublishTab::Upload;
        self.publish.upload_view = UploadView::Edit;
        self.navigate(Page::Publish);
    }

    pub fn use_recording_in_upload(&mut self, files: Vec<String>, context: UploadRecordingContext) {
        let title = self.publish.upload_title.trim().is_empty().then(|| {
            if context.title.trim().is_empty() { "{{stem}}" } else { "{{title}}" }.into()
        });
        self.use_in_upload(files, title);
        self.publish.upload_recording = Some(context);
    }

    /// Resolve recording scene/time/danmaku/cover metadata for one local file
    /// from the known sessions (history, workbench outputs, library). Returns
    /// `None` for files that were never recorded here.
    fn local_file_scene(&self, path: &str) -> Option<UploadFileScene> {
        let mut path = Path::new(path.trim());
        let store = &self.snapshot.recording;
        let mut hops = 0;
        let media = loop {
            if path.as_os_str().is_empty() {
                return None;
            }
            if let Some(media) = store.media_files.iter().find(|file|
                file.kind == bililiveloom_core::recording::MediaFileKind::Video
                    && Path::new(file.path.trim()) == path
            ) {
                break media;
            }
            if hops >= 8 {
                return None;
            }
            let task = self.snapshot.tasks.iter().rev().find(|task| {
                task.status == TaskStatus::Succeeded
                    && matches!(task.spec.kind(), TaskKind::Transcode | TaskKind::Burn | TaskKind::Clip | TaskKind::Repair)
                    && task.outputs.iter().any(|output| Path::new(output.trim()) == path)
            })?;
            path = Path::new(task.spec.primary_input().trim());
            hops += 1;
        };
        let session = store.sessions.iter().find(|session| session.id == media.session_id)?;
        let xml = path.with_extension("xml");
        let has_danmaku = xml.is_file();
        let cover = store
            .media_files
            .iter()
            .filter(|file| {
                file.session_id == session.id
                    && file.kind == bililiveloom_core::recording::MediaFileKind::Cover
                    && file.state == bililiveloom_core::recording::MediaFileState::Closed
                    && !file.path.trim().is_empty()
                    && std::path::Path::new(file.path.trim()).is_file()
            })
            .min_by(|left, right| left.opened_at.cmp(&right.opened_at).then_with(|| left.id.cmp(&right.id)))
            .map(|file| file.path.clone())
            .or_else(|| {
                let sidecar = path.with_extension("cover.jpg");
                sidecar.is_file().then(|| sidecar.to_string_lossy().into_owned())
            });
        Some(UploadFileScene {
            title: session.title.clone(),
            user: session.room_name.clone(),
            room_id: session.room_id,
            started_at: session.started_at,
            has_danmaku: Some(has_danmaku),
            cover,
        })
    }

    /// Bring local files into the upload draft while preserving whatever scene
    /// metadata is known for each file (history session, workbench output,
    /// library file). Missing live variables stay unresolved for local files.
    pub fn use_files_in_upload(&mut self, files: Vec<String>, title: Option<String>) {
        let mut recording = None;
        for file in &files {
            if let Some(scene) = self.local_file_scene(file) {
                UploadRecordingContext::bind(&mut recording, file, scene);
            }
        }
        self.use_in_upload(files, title);
        self.publish.upload_recording = recording;
    }

    /// File chooser and drop target append without clearing an existing draft.
    fn add_upload_file(&mut self, path: &Path) -> bool {
        let file = path.to_string_lossy().into_owned();
        if self.publish.upload_files.contains(&file) {
            return false;
        }
        if let Some(scene) = self.local_file_scene(&file) {
            UploadRecordingContext::bind(&mut self.publish.upload_recording, &file, scene);
        }
        self.publish.upload_files.push(file);
        true
    }

    /// A planned output uses the input's recording scene and its own filename.
    pub(crate) fn workbench_recording(&mut self, source: &str) -> Option<UploadRecordingContext> {
        let video = self.create.video.trim();
        if source.trim().is_empty() || video.is_empty() {
            return None;
        }
        if !self.create.upload_scene.as_ref().is_some_and(|(path, rev, _)| {
            path == video && *rev == self.last_rev
        }) {
            self.create.upload_scene = Some((video.to_owned(), self.last_rev, self.local_file_scene(video)));
        }
        let mut context = None;
        if let Some((_, _, Some(scene))) = &self.create.upload_scene {
            UploadRecordingContext::bind(&mut context, source, scene.clone());
        }
        context
    }
}

fn is_video_ext(ext: &str) -> bool {
    bililiveloom_core::media::VIDEO_EXTENSIONS.contains(&ext)
}

fn is_subtitle_ext(ext: &str) -> bool {
    matches!(ext, "xml" | "ass" | "ssa" | "srt")
}

impl App for DesktopApp {
    fn update(&mut self, app: &mut AppControl<'_>) {
        if self.shutdown_started {
            if self.shutdown_worker.as_ref().is_none_or(|(_,rx)|
                !matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty))) {
                self.finish_shutdown();
                app.quit();
            }
            return;
        }
        self.drain_async();
        pages::live::poll_room_edits(self);
        self.refresh_snapshot();
        // A just-acknowledged settings edit may have enabled tray mode.
        self.ensure_waker(app.waker());
        if self.started_hidden && self.tray.is_none() && self.tray_error.is_some() {
            // Silent autostart must never leave an invisible window without a
            // tray icon: if tray setup fails, show the window as a fallback.
            self.started_hidden = false;
            app.focus_window(Window::MAIN);
        }
        let mut show_requested = false;
        if let Some(events) = self.tray_events.as_ref() {
            while let Ok(event) = events.try_recv() {
                match event {
                    TrayEvent::Show => show_requested = true,
                    TrayEvent::Exit => self.pending_close = Some(CloseBehavior::Exit),
                }
            }
        }
        if show_requested && self.pending_close != Some(CloseBehavior::Exit) {
            self.pending_close = None;
            self.started_hidden = false;
            app.focus_window(Window::MAIN);
        }

        let minimized = app.is_window_minimized(Window::MAIN);
        let became_minimized = minimized && !self.was_minimized;
        self.was_minimized = minimized;
        if became_minimized && self.pending_close.is_none() && !show_requested {
            self.pending_close = match plan_minimize(self.snapshot.settings.minimize_behavior, self.tray.is_some()) {
                WindowMinimizePlan::NormalMinimize => None,
                WindowMinimizePlan::HideToTray => Some(CloseBehavior::Background),
                WindowMinimizePlan::ExitNow => Some(CloseBehavior::Exit),
            };
        }
        if app.windows().is_empty() {
            self.finish_shutdown();
            app.quit();
            return;
        }

        let flush = self.pending_close.is_some() || minimized || self.started_hidden;
        if flush {
            self.pump_settings(true);
        }
        pages::flows::pump(self, flush || self.page != Page::Flows);
        let Some(request) = self.pending_close else { return };
        let plan = plan_close(request, self.tray.is_some());
        let room_ready = pages::live::flush_room_edits(self, plan == WindowClosePlan::ExitNow);
        // Keep the request until every in-flight write has acknowledged.
        // Workers wake update again, including for edits queued during a save.
        if self.async_rt.is_pending(pages::settings::save::SAVE_KEY)
            || self.async_rt.is_pending("live.room.settings")
            || self.async_rt.is_pending(pages::flows::KEY)
        {
            return;
        }
        self.pending_close = None;
        if let Some(page) = unsaved_page(self.settings.save.has_changes(), !room_ready, self.flows.dirty()) {
            self.started_hidden = false;
            app.focus_window(Window::MAIN);
            self.navigate(page);
            self.async_rt.toast("有更改未保存", "请处理后再关闭窗口", ToastTone::Warning);
            return;
        }
        match plan {
            WindowClosePlan::ExitNow => self.start_exit(app),
            WindowClosePlan::Minimize => {
                // AppControl applies this after update returns. Consume that
                // transition here so the user's minimize policy won't run too.
                self.was_minimized = true;
                app.minimize_window(Window::MAIN);
            }
            WindowClosePlan::HideToTray => {
                self.started_hidden = true;
                app.hide_window(Window::MAIN);
            }
        }
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        if self.shutdown_started { return false; }
        defer_close(&mut self.pending_close, self.settings.draft.close_behavior, &self.async_rt);
        false
    }

    fn ui(&mut self, ui: &mut Ui<'_>) {
        if self.shutdown_started {
            ui.container(cpui::Style::column().w_fill().h_fill().items_center().justify_center().gap(12)).children(|ui| {
                ui.spinner().size(20.0);
                ui.text("正在结束后台任务并退出…");
            });
            return;
        }
        let waker = ui.waker();
        self.ensure_waker(waker);
        self.refresh_snapshot();
        self.handle_file_dialogs(ui);
        let dropped: Vec<PathBuf> = ui.dropped_files().to_vec();
        if !dropped.is_empty() {
            self.handle_dropped(&dropped);
        }
        let preferences = theme::Preferences::from(&self.snapshot.settings);
        let first_frame = self.applied_preferences.is_none();
        if self.applied_preferences != Some(preferences) {
            let (light, dark) = preferences.themes();
            ui.set_themes(light, dark);
            self.applied_preferences = Some(preferences);
        }
        let appearance = self.snapshot.settings.appearance;
        if first_frame || appearance != self.applied_appearance {
            ui.set_appearance(match appearance {
                AppearancePref::System => Appearance::System,
                AppearancePref::Light => Appearance::Light,
                AppearancePref::Dark => Appearance::Dark,
            });
            self.applied_appearance = appearance;
        }
        let t = ui.theme();
        let (window_w, window_h) = ui.window_size();
        let side_w = if self.sidebar_collapsed { 62.0 } else { sidebar_width(window_w) };
        ui.row().fill().bg(t.background).children(|ui| {
            sidebar(self, ui, side_w);
            ui.column().w(window_w - side_w).h_fill().bg(t.background).children(|ui| {
                topbar(self, ui);
                ui.container(Style::column().w_fill().h((window_h - 70.0).max(0.0)).overflow_hidden())
                    .children(|ui| page_frame(self, ui));
                status_bar(self, ui);
            });
        });
        self.draw_confirmations(ui);
        crate::covers::show_original(self, ui);
        self.draw_toasts(ui);
        if self.page != Page::Settings { self.settings.save.editing = None; }
        self.schedule_settings(ui);
        self.maybe_periodic(ui);
    }
}

impl Drop for DesktopApp {
    fn drop(&mut self) {
        // Idempotent safety net for paths that drop the app without
        // close_requested (tests, offscreen harness, abnormal exits).
        self.finish_shutdown();
    }
}

/// Keep the hit target on the same centre line for every item. The expanded
/// indicator and group indentation never take part in this layout.
fn collapsed_nav_item(ui: &mut Ui<'_>, label: &str, icon: IconName, selected: bool) -> bool {
    let mut clicked = false;
    ui.container(Style::row().w_fill().h(38.0).justify_center().items_center()).children(|ui| {
        let button = ui.button(label).icon(icon).icon_only().w(38.0).tooltip(label);
        clicked = if selected { button.primary() } else { button.ghost() }.clicked();
    });
    clicked
}

fn nav_row(
    app: &mut DesktopApp,
    ui: &mut Ui<'_>,
    page: Page,
    label: &str,
    icon: IconName,
    badge: Option<usize>,
) {
    if primary_nav_item(ui, app.sidebar_collapsed, app.page == page, label, icon, badge) {
        app.navigate(page);
    }
}

/// Top-level links share one geometry, including destinations backed by a subview.
fn primary_nav_item(
    ui: &mut Ui<'_>, collapsed: bool, mut selected: bool,
    label: &str, icon: IconName, badge: Option<usize>,
) -> bool {
    if collapsed {
        return collapsed_nav_item(ui, label, icon, selected);
    }
    ui.container(Style::row().w_fill().items_center().gap(4)).children(|ui| {
        sidebar_indicator(ui, selected);
        let item = ui.sidebar_item(&mut selected, true, label).icon(icon);
        match badge.filter(|&n| n > 0) {
            Some(n) => item.badge(n).changed(),
            None => item.changed(),
        }
    })
}

fn sidebar(app: &mut DesktopApp, ui: &mut Ui<'_>, width: f32) {
    // A short window fits one expanded group plus the fixed footer. Keep
    // the current destination visible without moving the collapsed icons.
    let narrow_height = ui.window_size().1 < 880.0;
    if narrow_height && app.sidebar_media_open && app.sidebar_tools_open {
        app.sidebar_media_open = app.page == Page::Tools;
        app.sidebar_tools_open = app.page == Page::Publish && app.publish.tab != PublishTab::Sync;
    }
    let t = ui.theme();
    let data = &app.snapshot;
    let active = data.stats.running + data.stats.queued;
    let recording = data.stats.active_recordings;
    let mut menu_action = SidebarAction::None;
    ui.container(
        Style::column()
            .w(width)
            .h_fill()
            .p(if app.sidebar_collapsed { 6 } else { 12 })
            .gap(2)
            .bg(theme::sidebar_bg(&t)),
    )
    .children(|ui| {
        if app.sidebar_collapsed {
            if collapsed_nav_item(ui, "展开导航", IconName::Menu, false) {
                menu_action = SidebarAction::ToggleCollapsed;
            }
        } else {
            ui.container(Style::row().w_fill().gap(6).items_center().pt(6).pb(12)).children(|ui| {
                if ui.button("折叠导航").icon(IconName::Menu).icon_only().ghost().small().tooltip("折叠导航").clicked() {
                    menu_action = SidebarAction::ToggleCollapsed;
                }
                ui.text("BiliLiveLoom").font_semibold().text_size(15.0);
            });
        }
        ui.container(Style::row().w_fill().h(1.0).bg(t.border).mb(4)).children(|_| {});
        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                nav_row(app, ui, Page::Dashboard, "概览", IconName::Home, None);
                nav_row(app, ui, Page::Live, "直播录制", IconName::Video, Some(recording));
                nav_row(app, ui, Page::Create, "工作台", IconName::Film, None);

                let sync = app.page == Page::Publish && app.publish.tab == PublishTab::Sync;
                if app.sidebar_collapsed {
                    for (label, icon, selected, action) in [
                        ("媒体处理", IconName::Scissors, app.page == Page::Tools, SidebarAction::ToggleMedia),
                        ("下载与投稿", IconName::Upload, app.page == Page::Publish && !sync, SidebarAction::ToggleTools),
                    ] {
                        if collapsed_nav_item(ui, label, icon, selected) {
                            menu_action = action;
                        }
                    }
                } else {
                    if sidebar_dropdown(ui, "媒体处理", IconName::Scissors, app.sidebar_media_open) {
                        menu_action = SidebarAction::ToggleMedia;
                    }
                    if app.sidebar_media_open {
                        ui.container(Style::column().w_fill().gap(1)).children(|ui| {
                            for (tab, label) in [
                                (ToolsTab::Clip, "切片"),
                                (ToolsTab::Transcode, "转码"),
                                (ToolsTab::Merge, "视频合并"),
                                (ToolsTab::Repair, "FLV修复"),
                                (ToolsTab::Danmaku, "弹幕转换"),
                                (ToolsTab::Audio, "音频提取"),
                                (ToolsTab::HotProgress, "高能进度"),
                            ] {
                                if sidebar_subitem(ui, label, app.page == Page::Tools && app.tools.tab == tab) {
                                    menu_action = SidebarAction::ToolTab(tab);
                                }
                            }
                        });
                    }
                    if sidebar_dropdown(ui, "下载与投稿", IconName::Upload, app.sidebar_tools_open) {
                        menu_action = SidebarAction::ToggleTools;
                    }
                    if app.sidebar_tools_open {
                        ui.container(Style::column().w_fill().gap(1)).children(|ui| {
                            for (tab, label) in [
                                (PublishTab::Upload, "B站投稿"),
                                (PublishTab::Download, "视频下载"),
                                (PublishTab::Subscribe, "视频订阅"),
                            ] {
                                if sidebar_subitem(ui, label, app.page == Page::Publish && app.publish.tab == tab) {
                                    menu_action = SidebarAction::PublishTab(tab);
                                }
                            }
                        });
                    }
                }
                if primary_nav_item(ui, app.sidebar_collapsed, sync, "文件同步", IconName::Folder, None) {
                    menu_action = SidebarAction::PublishTab(PublishTab::Sync);
                }

                nav_row(app, ui, Page::Flows, "自动化", IconName::Zap, None);
                nav_row(app, ui, Page::Accounts, "账户", IconName::User, None);
            });
        });
        ui.container(Style::row().w_fill().h(1.0).bg(t.border).my(8)).children(|_| {});
        nav_row(app, ui, Page::Tasks, "任务队列", IconName::Layers, Some(active));
        nav_row(app, ui, Page::Settings, "设置", IconName::Settings, None);
        nav_row(app, ui, Page::About, "关于", IconName::Info, None);
    });
    let previous = SidebarState::current(app);
    match menu_action {
        SidebarAction::None => {}
        SidebarAction::ToggleCollapsed => app.sidebar_collapsed = !app.sidebar_collapsed,
        SidebarAction::ToggleMedia => {
            app.sidebar_media_open = app.sidebar_collapsed || !app.sidebar_media_open;
            if app.sidebar_media_open && narrow_height { app.sidebar_tools_open = false; }
            app.sidebar_collapsed = false;
        }
        SidebarAction::ToggleTools => {
            app.sidebar_tools_open = app.sidebar_collapsed || !app.sidebar_tools_open;
            if app.sidebar_tools_open && narrow_height { app.sidebar_media_open = false; }
            app.sidebar_collapsed = false;
        }
        SidebarAction::ToolTab(tab) => {
            app.select_tool(tab);
            app.navigate(Page::Tools);
        }
        SidebarAction::PublishTab(tab) => {
            app.publish.tab = tab;
            app.navigate(Page::Publish);
        }
    }
    let sidebar = SidebarState::current(app);
    if sidebar != previous {
        let file = Path::new(&app.snapshot.data_dir).join("sidebar.json");
        if let Err(error) = fsutil::write_json(&file, &sidebar) {
            app.toast("未能保存导航状态", &error.to_string(), ToastTone::Warning);
        }
    }
    if app.page != app.previous_page {
        app.previous_page = app.page;
    }
}

enum SidebarAction {
    None,
    ToggleCollapsed,
    ToggleMedia,
    ToggleTools,
    ToolTab(ToolsTab),
    PublishTab(PublishTab),
}

/// Shared 3px indicator column so every sidebar row (nav item, dropdown parent
/// and subitem) starts its icon slot at exactly the same x coordinate.
fn sidebar_indicator(ui: &mut Ui<'_>, active: bool) {
    let accent = ui.theme().accent;
    ui.canvas(3.0, 28.0).paint(move |p| {
        if active {
            p.rounded(cpui::Rect::new(0.0, 0.0, 3.0, 28.0), 1.5, accent);
        }
    });
}

fn sidebar_dropdown(ui: &mut Ui<'_>, label: &str, icon: IconName, open: bool) -> bool {
    let t = ui.theme();
    let style = Style::row()
        .w_fill()
        .min_h(t.row_height)
        .px(8)
        .gap(8)
        .items_center()
        .bg(if open { theme::nav_active_bg(&t) } else { t.muted.alpha(0.0) })
        .rounded(t.radius_sm);
    let (_, response) = ui
        .container(Style::row().w_fill().items_center().gap(4))
        .children(|ui| {
            sidebar_indicator(ui, false);
            ui.container(style)
                .hover(|s| s.bg(t.muted))
                .children_with_response(|ui| {
                    ui.icon(icon)
                        .size(t.font_size + 2.0)
                        .text_color(if open { t.accent } else { t.muted_foreground });
                    ui.text(label)
                        .font_medium()
                        .text_color(if open { t.accent } else { t.foreground });
                    ui.spacer();
                    ui.icon(if open { IconName::ChevronUp } else { IconName::ChevronDown })
                        .size(14.0)
                        .text_color(t.muted_foreground);
                })
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response.clicked()
}

fn sidebar_subitem(ui: &mut Ui<'_>, label: &str, active: bool) -> bool {
    let t = ui.theme();
    let style = Style::row()
        .w_fill()
        .h(28.0)
        .px(8)
        .gap(8)
        .items_center()
        .bg(if active { theme::nav_active_bg(&t) } else { t.muted.alpha(0.0) })
        .rounded(t.radius_sm);
    let (_, response) = ui
        .container(Style::row().w_fill().items_center().gap(4))
        .children(|ui| {
            sidebar_indicator(ui, active);
            ui.container(style)
                .hover(|s| s.bg(t.muted))
                .children_with_response(|ui| {
                    // Matches the 16px icon slot of parent rows.
                    ui.container(Style::row().w(t.font_size + 2.0)).children(|_| {});
                    ui.text(label)
                        .text_sm()
                        .font_medium()
                        .text_color(if active { t.accent } else { t.muted_foreground })
                        .truncate();
                })
        });
    if response.hovered() {
        ui.set_cursor(cpui::CursorIcon::Pointer);
    }
    response.clicked()
}

fn sidebar_width(window_w: f32) -> f32 {
    if window_w < 1250.0 { 172.0 } else { 196.0 }
}

fn topbar(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let unread = app.snapshot.stats.unread_notifications;
    let pending = app.async_rt.pending_count();
    ui.container(Style::row().w_fill().h(40).px(20).gap(8).items_center().bg(t.background)).children(|ui| {
        ui.spacer();
        if app.pending_close.is_some() {
            ui.spinner().size(14.0);
            ui.text("正在保存，完成后关闭窗口…").text_sm().muted();
        } else if pending > 0 {
            ui.spinner().size(14.0);
            ui.text(format!("后台处理中 {pending}")).text_sm().muted();
        }
        let bell = if unread > 0 {
            ui.button(format!("{unread}")).icon(IconName::Bell).outline().small()
        } else {
            ui.button("通知收件箱").icon(IconName::Bell).ghost().small().icon_only().tooltip("通知收件箱")
        };
        if bell.clicked() {
            app.page = Page::Inbox;
            app.unread_only = unread > 0;
        }
    });
}

fn status_bar(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    let t = ui.theme();
    let stats = &app.snapshot.stats;
    let recording = stats.active_recordings;
    let tasks = stats.running + stats.queued;
    let failed = stats.failed;
    ui.container(Style::row().w_fill().h(30).px(14).gap(10).items_center().bg(t.surface))
        .children(|ui| {
            ui.text(concat!("v", env!("CARGO_PKG_VERSION"))).text_sm().muted();
            if ui.button(format!("录制中 {recording}")).ghost().small().clicked() {
                app.navigate(Page::Live);
            }
            ui.text(format!("任务 {tasks}")).text_sm().muted();
            if failed > 0 {
                ui.text(format!("失败 {failed}")).text_sm().text_color(t.danger);
            }
            ui.spacer();
            if let Some(bytes) = app.recording_space {
                let low = bytes < (app.snapshot.settings.recording_space_threshold_gib as u64) << 30;
                let label = if low { "录制磁盘空间不足" } else { "录制磁盘可用" };
                ui.text(format!("{label} · {}", human_size(bytes)))
                    .text_sm().text_color(if low { t.warning } else { t.muted_foreground });
            }
        });
}

fn page_frame(app: &mut DesktopApp, ui: &mut Ui<'_>) {
    match app.page {
        Page::Dashboard => pages::dashboard::show(app, ui),
        Page::Live => pages::live::show(app, ui),
        Page::Create => pages::create::show(app, ui),
        Page::Tools => pages::tools::show(app, ui),
        Page::Publish => pages::publish::show(app, ui),
        Page::Flows => pages::flows::show(app, ui),
        Page::Inbox => pages::inbox::show(app, ui),
        Page::Tasks => pages::tasks::show(app, ui),
        Page::Accounts => pages::accounts::show(app, ui),
        Page::Settings => pages::settings::show(app, ui),
        Page::About => pages::about::show(app, ui),
    }
}

impl DesktopApp {
    fn draw_confirmations(&mut self, ui: &mut Ui<'_>) {
        if let Some(id) = self.confirm_account_delete.clone() {
            let account = self
                .snapshot
                .accounts
                .accounts
                .iter()
                .find(|account| account.id == id)
                .cloned();
            if let Some(account) = account {
                if !ui.is_dialog_open("confirm.account_delete") {
                    ui.open_dialog("confirm.account_delete");
                }
                let impact = pages::accounts::deletion_impact(self, &account);
                let confirmed = ui
                    .alert_dialog(
                        "confirm.account_delete",
                        format!("删除 B 站账户「{}」？", account.display_name()),
                    )
                    .description(format!(
                        "将从 biliup 中移除命名账户「{}」的本地凭据。不会删除直播文件、任务记录或仅保留在本机的其他数据；之后需要重新扫码登录。{}",
                        account.backend_key, impact
                    ))
                    .cancel("保留账户")
                    .confirm("删除账户")
                    .danger()
                    .confirmed();
                if confirmed {
                    self.confirm_account_delete = None;
                    let key = "accounts.delete";
                    self.async_rt.spawn(self.backend.clone(), key, false, Some("账户已删除"), move |b| {
                        b.delete_account(&id).map(|_| Payload::None)
                    });
                } else if !ui.is_dialog_open("confirm.account_delete") {
                    self.confirm_account_delete = None;
                }
            } else {
                self.confirm_account_delete = None;
            }
        }
        if let Some(id) = self.confirm_held_task.clone() {
            let key = "confirm.held_task";
            if !ui.is_dialog_open(key) {
                ui.open_dialog(key);
            }
            let title = self.snapshot.tasks.iter().find(|task| task.id == id)
                .map(|task| task.title.as_str()).unwrap_or("旧版暂停任务");
            if ui.alert_dialog(key, format!("执行「{title}」？"))
                .description("此任务由旧版本保留。确认后会按队列顺序执行，包括已配置的后续任务。")
                .cancel("暂不执行")
                .confirm("确认执行")
                .confirmed()
            {
                self.confirm_held_task = None;
                match self.backend.confirm_held_task(&id) {
                    Ok(()) => self.toast("已恢复该任务", "", ToastTone::Success),
                    Err(err) => self.toast("无法恢复任务", err, ToastTone::Warning),
                }
            } else if !ui.is_dialog_open(key) {
                self.confirm_held_task = None;
            }
        }
        if let Some(id) = self.confirm_task_remove.clone() {
            if !ui.is_dialog_open("confirm.task_remove") {
                ui.open_dialog("confirm.task_remove");
            }
            let confirmed = ui
                .alert_dialog("confirm.task_remove", "移除这条任务记录？")
                .description("只会删除任务历史，不会删除已经生成的成片或录制文件。")
                .cancel("保留记录")
                .confirm("移除记录")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_task_remove = None;
                match self.backend.remove_task(&id) {
                    Ok(()) => {
                        if self.tasks.selected_id.as_deref() == Some(id.as_str()) {
                            self.tasks.selected_id = None;
                        }
                        self.toast("任务记录已移除", "", ToastTone::Success);
                    }
                    Err(err) => self.toast("移除任务失败", &err, ToastTone::Danger),
                }
            } else if !ui.is_dialog_open("confirm.task_remove") {
                self.confirm_task_remove = None;
            }
        }
        if let Some(room_id) = self.confirm_room_remove {
            if !ui.is_dialog_open("confirm.room_remove") {
                ui.open_dialog("confirm.room_remove");
            }
            let confirmed = ui
                .alert_dialog("confirm.room_remove", format!("从录制池移除直播间 {room_id}？"))
                .description("不会删除已录制文件与直播记录。之后如需继续录制，可以重新添加。")
                .cancel("保留")
                .confirm("移除直播间")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_room_remove = None;
                let key = format!("live.remove_room.{room_id}");
                self.async_rt.spawn(self.backend.clone(), key, false, Some("直播间已移除"), move |b| {
                    b.remove_room(room_id).map(|_| Payload::None)
                });
            } else if !ui.is_dialog_open("confirm.room_remove") {
                self.confirm_room_remove = None;
            }
        }
        if let Some(room_id) = self.confirm_stop_room {
            let auto_record = self
                .snapshot
                .recorder
                .rooms
                .iter()
                .find(|room| room.room_id == room_id)
                .map(|room| room.auto_record)
                .or_else(|| {
                    self.snapshot
                        .recording
                        .rooms
                        .iter()
                        .find(|room| room.room_id == room_id)
                        .map(|room| room.auto_record)
                })
                .unwrap_or(false);
            if !ui.is_dialog_open("confirm.stop_room") {
                ui.open_dialog("confirm.stop_room");
            }
            let confirmed = ui
                .alert_dialog("confirm.stop_room", format!("停止直播间 {room_id} 的录制？"))
                .description(if auto_record {
                    "已写入的录制文件会保留。停止只跳过本场直播，“自动录制”保持开启；下次开播会再次自动录制，也可以随时在房间卡片上手动重新开始。"
                } else {
                    "已写入的录制文件会保留。停止只结束本次录制，“自动录制”保持关闭；之后仍可在房间卡片上手动开始录制。"
                })
                .cancel("继续录制")
                .confirm("停止录制")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_stop_room = None;
                let key = format!("live.room.stop.{room_id}");
                let done = if auto_record {
                    "已停止本场录制；下次开播将自动录制"
                } else {
                    "已停止本场录制"
                };
                self.async_rt.spawn(self.backend.clone(), key, false, Some(done), move |b| {
                    b.stop_room_recording(room_id).map(|_| Payload::None)
                });
            } else if !ui.is_dialog_open("confirm.stop_room") {
                self.confirm_stop_room = None;
            }
        }
        if let Some(sub_id) = self.confirm_subscription_remove.clone() {
            if !ui.is_dialog_open("confirm.subscription_remove") {
                ui.open_dialog("confirm.subscription_remove");
            }
            let name = self
                .snapshot
                .subscriptions
                .iter()
                .find(|s| s.id == sub_id)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| "这个订阅".into());
            let confirmed = ui
                .alert_dialog("confirm.subscription_remove", format!("移除订阅“{name}”？"))
                .description("只停止后续检查与自动下载；已经下载的文件、队列里的任务和已记录的历史都不会被删除。之后重新添加会重新建立基线。")
                .cancel("保留订阅")
                .confirm("移除订阅")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_subscription_remove = None;
                let id = sub_id.clone();
                self.async_rt.spawn(self.backend.clone(), "publish.sub.remove", false, Some("订阅已移除"), move |b| {
                    b.remove_subscription(&id).map(|_| Payload::None)
                });
            } else if !ui.is_dialog_open("confirm.subscription_remove") {
                self.confirm_subscription_remove = None;
            }
        }
        if let Some(name) = self.confirm_upload_template_overwrite.clone() {
            if !ui.is_dialog_open("confirm.upload_template_overwrite") {
                ui.open_dialog("confirm.upload_template_overwrite");
            }
            let confirmed = ui
                .alert_dialog("confirm.upload_template_overwrite", format!("更新已有投稿模板“{name}”？"))
                .description("会用当前表单的文案与发布选项覆盖同名模板，原模板内容不可恢复；不会改变文件、账号、封面或当前上传草稿。")
                .cancel("保留旧模板")
                .confirm("覆盖并更新")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_upload_template_overwrite = None;
                self.save_upload_template_named(&name, true);
            } else if !ui.is_dialog_open("confirm.upload_template_overwrite") {
                self.confirm_upload_template_overwrite = None;
            }
        }
        if let Some(template_id) = self.confirm_upload_template_delete.clone() {
            if !ui.is_dialog_open("confirm.upload_template_delete") {
                ui.open_dialog("confirm.upload_template_delete");
            }
            let name = self
                .snapshot
                .presets
                .uploads
                .iter()
                .find(|t| t.id == template_id)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| "这个模板".into());
            let confirmed = ui
                .alert_dialog("confirm.upload_template_delete", format!("删除投稿模板“{name}”？"))
                .description("只删除保存的模板，不会改变当前表单、上传文件或账号；删除后不可恢复。")
                .cancel("保留模板")
                .confirm("删除模板")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_upload_template_delete = None;
                self.delete_upload_template_by_id(&template_id);
            } else if !ui.is_dialog_open("confirm.upload_template_delete") {
                self.confirm_upload_template_delete = None;
            }
        }
        if let Some((id, kind, already_done)) = self.confirm_upload_post_retry.clone() {
            let dialog = "confirm.upload_post_retry";
            if !ui.is_dialog_open(dialog) {
                ui.open_dialog(dialog);
            }
            let label = bililiveloom_core::upload_records::step_label(&kind);
            let (title, detail, confirm) = if already_done {
                (format!("标记「{label}」已在平台完成？"), "应用会保存核对结果。若评论 ID 未知，请在 B 站完成置顶。", "标为已完成")
            } else {
                (format!("确认重新执行「{label}」？"), "请先在 B 站核对这一步是否已经生效。只有确认尚未执行时才可重试。", "已核对，重试")
            };
            let confirmed = ui.alert_dialog(dialog, title)
                .description(detail)
                .cancel("取消")
                .confirm(confirm)
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_upload_post_retry = None;
                if already_done {
                    self.async_rt.spawn(self.backend.clone(), "publish.record.mark_step_done", false, None, move |b| {
                        b.mark_upload_post_step_done(&id, &kind).map(|_| Payload::None)
                    });
                } else {
                    self.run_upload_post_step(&id, &kind, true);
                }
            } else if !ui.is_dialog_open(dialog) {
                self.confirm_upload_post_retry = None;
            }
        }
        if let Some(target) = self.confirm_append_upload.clone() {
            if !ui.is_dialog_open("confirm.append_upload") {
                ui.open_dialog("confirm.append_upload");
            }
            let count = self.publish.upload_files.len();
            let submit = if self.publish.upload_submit_pref == 1 { "web" } else { "app" };
            let confirmed = ui
                .alert_dialog("confirm.append_upload", format!("确认追加分 P 到 {target}？"))
                .description(format!("将把 {count} 个文件作为新分 P 追加到已有稿件 {target}（提交接口 {submit}）。\n提交成功后会直接修改线上稿件，本应用不能撤回或删除新增分 P，如需移除请到 B 站稿件管理。请确认该稿件属于当前登录账号。"))
                .cancel("先不追加")
                .confirm("确认追加")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_append_upload = None;
                self.submit_upload();
            } else if !ui.is_dialog_open("confirm.append_upload") {
                self.confirm_append_upload = None;
                self.publish.upload_status.confirming = None;
            }
        }
        if let Some(target_id) = self.confirm_sub_edit_switch.clone() {
            if !ui.is_dialog_open("confirm.sub_edit_switch") {
                ui.open_dialog("confirm.sub_edit_switch");
            }
            let target_name = self.snapshot.subscriptions.iter().find(|s| s.id == target_id).map(|s| s.name.clone()).unwrap_or_else(|| "另一个订阅".into());
            let confirmed = ui
                .alert_dialog("confirm.sub_edit_switch", format!("切换到“{target_name}”的编辑？"))
                .description("当前订阅编辑有未保存的清晰度或保存目录修改；切换会丢弃这些修改（不会改动已保存的设置）。")
                .cancel("继续当前编辑")
                .confirm("丢弃并切换")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_sub_edit_switch = None;
                if let Some(sub) = self.snapshot.subscriptions.iter().find(|s| s.id == target_id).cloned() {
                    self.publish.begin_subscription_edit(&sub);
                } else {
                    self.publish.cancel_subscription_edit();
                }
            } else if !ui.is_dialog_open("confirm.sub_edit_switch") {
                self.confirm_sub_edit_switch = None;
            }
        }
        if self.confirm_sub_edit_cancel {
            if !ui.is_dialog_open("confirm.sub_edit_cancel") {
                ui.open_dialog("confirm.sub_edit_cancel");
            }
            let confirmed = ui
                .alert_dialog("confirm.sub_edit_cancel", "放弃未保存的订阅修改？")
                .description("清晰度或保存目录的修改尚未保存；放弃后会恢复为已保存的订阅设置。")
                .cancel("继续编辑")
                .confirm("丢弃修改")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_sub_edit_cancel = false;
                self.publish.cancel_subscription_edit();
            } else if !ui.is_dialog_open("confirm.sub_edit_cancel") {
                self.confirm_sub_edit_cancel = false;
            }
        }
        if let Some((id, path)) = self.confirm_recovery_trash.clone() {
            let key = "confirm.recovery_trash";
            if !ui.is_dialog_open(key) {
                ui.open_dialog(key);
            }
            if ui.alert_dialog(key, "将恢复用的源 FLV 移到应用回收站？")
                .description(format!("请先检查恢复的视频。仅移动 {path}，保留成片与历史。可从「设置 → 数据与恢复」的应用回收站还原。"))
                .cancel("保留源文件").confirm("移到回收站").danger().confirmed()
            {
                self.confirm_recovery_trash = None;
                self.async_rt.spawn(self.backend.clone(), format!("live.recycle.{id}"), false,
                    Some("源 FLV 已移到应用回收站".into()), move |b| {
                        b.recycle_recovered_source(&id, &path)?;
                        Ok(Payload::None)
                    });
            } else if !ui.is_dialog_open(key) {
                self.confirm_recovery_trash = None;
            }
        }
        if self.confirm_clear_tasks {
            if !ui.is_dialog_open("confirm.clear_tasks") {
                ui.open_dialog("confirm.clear_tasks");
            }
            let confirmed = ui
                .alert_dialog("confirm.clear_tasks", "清除所有已结束的任务记录？")
                .description("进行中和排队中的任务不受影响，输出文件与日志会保留在磁盘上。")
                .cancel("取消")
                .confirm("清除已结束")
                .danger()
                .confirmed();
            if confirmed {
                self.confirm_clear_tasks = false;
                match self.backend.clear_finished_tasks() {
                    Ok(n) => {
                        self.tasks.selected_id = None;
                        self.toast(format!("已清除 {n} 条已结束记录"), "", ToastTone::Success);
                    }
                    Err(err) => self.toast("清除任务失败", &err, ToastTone::Danger),
                }
            } else if !ui.is_dialog_open("confirm.clear_tasks") {
                self.confirm_clear_tasks = false;
            }
        }
    }

    fn draw_toasts(&mut self, ui: &mut Ui<'_>) {
        self.show_toast(ui);
    }
}

fn defer_close(pending: &mut Option<CloseBehavior>, behavior: CloseBehavior, runtime: &AsyncRuntime) {
    // CPUI redraws after a veto but does not call update. Explicitly
    // schedule the AppControl pass even on an otherwise idle desktop.
    pending.get_or_insert(behavior);
    runtime.wake();
}

fn unsaved_page(settings: bool, room: bool, flow: bool) -> Option<Page> {
    if room {
        Some(Page::Live)
    } else if settings {
        Some(Page::Settings)
    } else if flow {
        Some(Page::Flows)
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowClosePlan {
    ExitNow,
    Minimize,
    HideToTray,
}

/// Decide what the close button should do. Never hide to a nonexistent tray:
/// when tray creation failed background close degrades to a clean exit.
pub fn plan_close(behavior: CloseBehavior, tray_ready: bool) -> WindowClosePlan {
    match behavior {
        CloseBehavior::Exit => WindowClosePlan::ExitNow,
        CloseBehavior::Minimize => WindowClosePlan::Minimize,
        CloseBehavior::Background if tray_ready => WindowClosePlan::HideToTray,
        CloseBehavior::Background => WindowClosePlan::ExitNow,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMinimizePlan {
    NormalMinimize,
    HideToTray,
    ExitNow,
}

/// Decide what a user minimize should do. Background without a tray degrades
/// to ordinary taskbar minimization so the window never becomes unreachable.
pub fn plan_minimize(behavior: MinimizeBehavior, tray_ready: bool) -> WindowMinimizePlan {
    match behavior {
        MinimizeBehavior::Minimize => WindowMinimizePlan::NormalMinimize,
        MinimizeBehavior::Background if tray_ready => WindowMinimizePlan::HideToTray,
        MinimizeBehavior::Background => WindowMinimizePlan::NormalMinimize,
        MinimizeBehavior::Exit => WindowMinimizePlan::ExitNow,
    }
}

pub fn options(visible: bool) -> cpui::Options {
    let (light, dark) = theme::themes();
    cpui::Options::new("BiliLiveLoom")
        .size(1440, 900)
        .min_size(1180, 720)
        .centered()
        .locale(Locale::zh_cn())
        .themes(light, dark)
        .app_id("io.github.bililiveloom.desktop")
        .visible(visible)
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn sidebar_preferences_round_trip_and_default_missing_groups() {
        let pref: SidebarState = serde_json::from_str(r#"{"collapsed":true,"media":true}"#).unwrap();
        assert!(pref.collapsed && pref.media && !pref.tools);
        let data = serde_json::to_string(&pref).unwrap();
        assert_eq!(serde_json::from_str::<SidebarState>(&data).unwrap(), pref);
    }

    #[test]
    fn backup_summary_only_shows_changed_categories() {
        let local = Settings::default();
        let mut draft = local.clone();
        draft.notify_webhook_url = "https://example.org/secret".into();
        draft.max_concurrent = 1;
        let preview = backup_preview(&local, &draft);
        assert!(preview.contains("2 项") && preview.contains("通知渠道") && preview.contains("常规与性能"));
        assert!(!preview.contains("secret"));
        let mut draft = local.clone();
        draft.recording_space_threshold_gib = 5;
        draft.recorder_notify_start = !local.recorder_notify_start;
        let preview = backup_preview(&local, &draft);
        assert!(preview.contains("通知（录制与磁盘）"));
        assert!(!preview.contains("直播录制") && !preview.contains("常规与性能"));
    }

    #[test]
    fn deferred_window_close_always_wakes_update_and_keeps_the_first_request() {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let mut runtime = AsyncRuntime::new();
        let count = Arc::new(AtomicUsize::new(0));
        let woken = count.clone();
        runtime.set_waker(Waker::new(move || { woken.fetch_add(1, Ordering::Relaxed); }));
        for behavior in [CloseBehavior::Exit, CloseBehavior::Minimize, CloseBehavior::Background] {
            let mut pending = None;
            defer_close(&mut pending, behavior, &runtime);
            assert_eq!(count.swap(0, Ordering::Relaxed), 1);
            defer_close(&mut pending, CloseBehavior::Background, &runtime);
            assert_eq!(count.swap(0, Ordering::Relaxed), 1);
            assert_eq!(pending, Some(behavior));
        }
    }

    #[test]
    fn failed_close_returns_to_the_editor_that_needs_attention() {
        assert!(unsaved_page(false, false, false).is_none());
        assert!(unsaved_page(true, false, false) == Some(Page::Settings));
        assert!(unsaved_page(false, true, false) == Some(Page::Live));
        assert!(unsaved_page(false, false, true) == Some(Page::Flows));
        assert!(unsaved_page(true, true, true) == Some(Page::Live));
    }

    #[test]
    fn close_and_minimize_plans_cover_all_modes_and_tray_fallback() {
        assert_eq!(plan_close(CloseBehavior::Exit, true), WindowClosePlan::ExitNow);
        assert_eq!(plan_close(CloseBehavior::Exit, false), WindowClosePlan::ExitNow);
        assert_eq!(plan_close(CloseBehavior::Minimize, true), WindowClosePlan::Minimize);
        assert_eq!(plan_close(CloseBehavior::Background, true), WindowClosePlan::HideToTray);
        // Never hide without a way back from the tray.
        assert_eq!(plan_close(CloseBehavior::Background, false), WindowClosePlan::ExitNow);

        assert_eq!(plan_minimize(MinimizeBehavior::Minimize, true), WindowMinimizePlan::NormalMinimize);
        assert_eq!(plan_minimize(MinimizeBehavior::Minimize, false), WindowMinimizePlan::NormalMinimize);
        assert_eq!(plan_minimize(MinimizeBehavior::Background, true), WindowMinimizePlan::HideToTray);
        assert_eq!(plan_minimize(MinimizeBehavior::Background, false), WindowMinimizePlan::NormalMinimize);
        assert_eq!(plan_minimize(MinimizeBehavior::Exit, true), WindowMinimizePlan::ExitNow);
        assert_eq!(plan_minimize(MinimizeBehavior::Exit, false), WindowMinimizePlan::ExitNow);
    }

    #[test]
    fn window_preferences_default_to_safe_behaviors_and_round_trip() {
        let defaults = Settings::default();
        assert_eq!(defaults.close_behavior, CloseBehavior::Exit);
        assert_eq!(defaults.minimize_behavior, MinimizeBehavior::Minimize);
        assert!(!defaults.autostart_silent);
        let from_old_json: Settings = serde_json::from_str("{}").expect("missing new fields use defaults");
        assert_eq!(from_old_json.close_behavior, CloseBehavior::Exit);
        assert_eq!(from_old_json.minimize_behavior, MinimizeBehavior::Minimize);
        let mut changed = defaults;
        changed.autostart_silent = true;
        changed.close_behavior = CloseBehavior::Background;
        changed.minimize_behavior = MinimizeBehavior::Exit;
        let round: Settings = serde_json::from_str(&serde_json::to_string(&changed).unwrap()).unwrap();
        assert_eq!(round, changed);
        let labels: Vec<&str> = CloseBehavior::ALL.iter().map(|(_, l)| *l).collect();
        assert!(labels.iter().any(|l| l.contains("系统托盘")) && labels.iter().any(|l| l.contains("直接退出")));
    }

    #[test]
    fn removed_embedded_engine_directory_setting_is_ignored_and_not_written_back() {
        // The embedded engine path is resolved by packaging/dev tooling, not
        // stored in settings. Old settings.json rows still load cleanly.
        let loaded: Settings = serde_json::from_str(
            r#"{"bililive_engine_dir":"D:/old-engine","recorder_engine":"ffmpeg"}"#,
        )
        .expect("old settings load with defaults");
        assert_eq!(loaded.recorder_engine, RecorderEngine::Ffmpeg);
        let value = serde_json::to_value(&loaded).unwrap();
        assert!(value.get("bililive_engine_dir").is_none());
    }

    #[test]
    fn recording_danmaku_settings_defaults_and_content_flags_round_trip() {
        // The global recording-settings form binds directly to
        // `app.settings.draft: Settings`; these are the fields its switches use.
        let defaults = Settings::default();
        assert!(!defaults.recorder_danmaku_chat, "session-bound capture is opt-in");
        assert!(!defaults.recorder_danmaku_gift);
        assert!(!defaults.recorder_danmaku_superchat);
        assert!(!defaults.recorder_danmaku_guard);
        assert!(!defaults.recorder_danmaku_room_change);
        assert!(defaults.recorder_danmaku_server_timestamp);
        assert!(!defaults.recorder_danmaku_raw);
        assert_eq!(
            defaults.recording_account_id, "",
            "danmaku capture is anonymous by default; no account is selected implicitly"
        );

        // An older settings.json without any recorder_danmaku_chat* field loads with
        // the documented defaults (no migration step needed in the UI).
        let from_old_json: Settings = serde_json::from_str("{}").expect("missing fields use defaults");
        assert_eq!(from_old_json.recorder_danmaku_chat, defaults.recorder_danmaku_chat);
        assert_eq!(from_old_json.recorder_danmaku_gift, defaults.recorder_danmaku_gift);
        assert_eq!(from_old_json.recorder_danmaku_superchat, defaults.recorder_danmaku_superchat);
        assert_eq!(from_old_json.recorder_danmaku_guard, defaults.recorder_danmaku_guard);
        assert_eq!(from_old_json.recorder_danmaku_room_change, defaults.recorder_danmaku_room_change);
        assert_eq!(
            from_old_json.recorder_danmaku_server_timestamp,
            defaults.recorder_danmaku_server_timestamp
        );
        assert_eq!(from_old_json.recorder_danmaku_raw, defaults.recorder_danmaku_raw);
        assert_eq!(
            from_old_json.recording_account_id, "",
            "old settings load with the anonymous default, never the upload account"
        );

        // Every switch in the form writes its own field and survives a draft
        // save/reload round trip.
        let mut changed = defaults;
        changed.recorder_danmaku_chat = true;
        changed.recorder_danmaku_gift = true;
        changed.recorder_danmaku_superchat = true;
        changed.recorder_danmaku_guard = true;
        changed.recorder_danmaku_room_change = true;
        changed.recorder_danmaku_server_timestamp = false;
        changed.recorder_danmaku_raw = true;
        changed.recording_account_id = "acct-1".into();
        let round: Settings = serde_json::from_str(&serde_json::to_string(&changed).unwrap()).unwrap();
        assert_eq!(round, changed);
        let value = serde_json::to_value(&changed).unwrap();
        assert_eq!(value["recording_account_id"], "acct-1");
        assert_eq!(value["recorder_danmaku_chat"], true);
        assert_eq!(value["recorder_danmaku_gift"], true);
        assert_eq!(value["recorder_danmaku_superchat"], true);
        assert_eq!(value["recorder_danmaku_guard"], true);
        assert_eq!(value["recorder_danmaku_room_change"], true);
        assert_eq!(value["recorder_danmaku_server_timestamp"], false);
        assert_eq!(value["recorder_danmaku_raw"], true);
    }

    #[test]
    fn room_config_chat_override_inherits_or_selects_independently_for_all_engines() {
        use bililiveloom_core::recording::{ConfigSource, EffectiveConfig, RoomOverrides};
        // Ordinary chat is independent of paid messages. Resetting restores inheritance.
        assert_eq!(
            serde_json::to_value(RoomOverrides::default()).unwrap(),
            serde_json::json!({})
        );
        let inherited: RoomOverrides = serde_json::from_str("{}").unwrap();
        assert_eq!(inherited.danmaku_chat, None);
        let enabled: RoomOverrides =
            serde_json::from_str(r#"{"danmaku_chat":true}"#).unwrap();
        assert_eq!(enabled.danmaku_chat, Some(true));
        let disabled: RoomOverrides =
            serde_json::from_str(r#"{"danmaku_chat":false}"#).unwrap();
        assert_eq!(disabled.danmaku_chat, Some(false));
        let round: RoomOverrides =
            serde_json::from_str(&serde_json::to_string(&disabled).unwrap()).unwrap();
        assert_eq!(round, disabled);

        for engine in [
            RecorderEngine::Ffmpeg,
            RecorderEngine::Mesio,
            RecorderEngine::BililiveFlv,
        ] {
            let mut settings = Settings::default();
            settings.recorder_engine = engine;
            settings.records_dir = "D:/rec".into();
            settings.recorder_danmaku_chat = false;
            let resolve_inherited =
                EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
            assert_eq!(resolve_inherited.danmaku_chat.value, false);
            assert_eq!(resolve_inherited.danmaku_chat.source, ConfigSource::Global);
            let resolve_enabled = EffectiveConfig::resolve(&settings, &enabled).unwrap();
            assert_eq!(resolve_enabled.danmaku_chat.value, true, "{engine:?}");
            assert_eq!(resolve_enabled.danmaku_chat.source, ConfigSource::Room);

            settings.recorder_danmaku_chat = true;
            let resolve_inherited =
                EffectiveConfig::resolve(&settings, &RoomOverrides::default()).unwrap();
            assert_eq!(resolve_inherited.danmaku_chat.value, true, "{engine:?}");
            assert_eq!(resolve_inherited.danmaku_chat.source, ConfigSource::Global);
            let resolve_disabled = EffectiveConfig::resolve(&settings, &disabled).unwrap();
            assert_eq!(resolve_disabled.danmaku_chat.value, false, "{engine:?}");
            assert_eq!(resolve_disabled.danmaku_chat.source, ConfigSource::Room);
        }
    }

    #[test]
    fn room_config_recording_account_is_tri_state_inherit_anonymous_or_account() {
        use bililiveloom_core::recording::{
            ConfigSource, RecordingAccountSelection, EffectiveConfig, RoomOverrides,
        };
        // The room config sheet maps "继承全局" -> None, "匿名" ->
        // Some(Anonymous) and an account option -> Some(Account(id)).
        let inherited: RoomOverrides = serde_json::from_str("{}").unwrap();
        assert_eq!(inherited.recording_account, None);
        let anonymous: RoomOverrides =
            serde_json::from_str(r#"{"recording_account":"anonymous"}"#).unwrap();
        assert_eq!(
            anonymous.recording_account,
            Some(RecordingAccountSelection::Anonymous)
        );
        let account: RoomOverrides =
            serde_json::from_str(r#"{"recording_account":{"account":"acct-room"}}"#).unwrap();
        assert_eq!(
            account.recording_account,
            Some(RecordingAccountSelection::Account("acct-room".into()))
        );
        for selection in [&anonymous, &account] {
            let round: RoomOverrides =
                serde_json::from_str(&serde_json::to_string(selection).unwrap()).unwrap();
            assert_eq!(&round, selection);
        }

        let mut settings = Settings::default();
        settings.records_dir = "D:/rec".into();
        settings.recording_account_id = "acct-global".into();
        let effective = EffectiveConfig::resolve(&settings, &inherited).unwrap();
        assert_eq!(effective.recording_account.value, "acct-global");
        assert_eq!(effective.recording_account.source, ConfigSource::Global);
        let effective = EffectiveConfig::resolve(&settings, &anonymous).unwrap();
        assert_eq!(effective.recording_account.value, "");
        assert_eq!(effective.recording_account.source, ConfigSource::Room);
        // A room account wins over a different global account.
        let effective = EffectiveConfig::resolve(&settings, &account).unwrap();
        assert_eq!(effective.recording_account.value, "acct-room");
        assert_eq!(effective.recording_account.source, ConfigSource::Room);
    }
    #[test]
    fn auto_record_projection_round_trips_and_rooms_stay_polled() {
        use bililiveloom_core::models::RecorderRoom;
        use bililiveloom_core::recording::{project_recorder_room, Room};

        // Old room rows carrying the removed monitor_mode key and a
        // current-live skip marker still load; auto_record is authoritative,
        // monitor_mode is never written back, and skip_live round-trips.
        let legacy: Room = serde_json::from_str(
            r#"{"room_id":5440,"auto_record":true,"monitor_mode":"auto","skip_live":{"skipped_at":"2026-12-28T10:00:00Z"}}"#,
        )
        .unwrap();
        assert!(legacy.auto_record);
        assert!(legacy.skip_live.is_some());
        let disabled: Room =
            serde_json::from_str(r#"{"room_id":5441,"auto_record":false,"monitor_mode":"manual"}"#)
                .unwrap();
        assert!(!disabled.auto_record);
        let round: Room =
            serde_json::from_str(&serde_json::to_string(&legacy).unwrap()).unwrap();
        let value = serde_json::to_value(&round).unwrap();
        assert!(value.get("monitor_mode").is_none());
        assert_eq!(value["skip_live"]["skipped_at"], "2026-12-28T10:00:00Z");

        // Every room is polled: auto_record only controls the auto start, not
        // whether live status is reported/shown.
        let mut room = RecorderRoom::default();
        project_recorder_room(&mut room, false, 1);
        assert!(!room.auto_record && room.is_streaming, "auto-record off still reports live");
        project_recorder_room(&mut room, true, 1);
        assert!(room.auto_record && room.is_streaming);
        project_recorder_room(&mut room, true, 0);
        assert!(room.auto_record && !room.is_streaming);

        // The room card view carries the latest cover URL.
        room.cover = "https://example.invalid/cover.jpg".into();
        let value = serde_json::to_value(&room).unwrap();
        assert_eq!(value["autoRecord"], true);
        assert_eq!(value["cover"], "https://example.invalid/cover.jpg");

        // The add-room dialog switch seeds the authoritative auto-record flag.
        assert!(crate::forms::LiveForm::new().auto_record);
    }
}
