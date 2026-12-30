//! Offscreen screenshot harness for design review. It renders the exact CPUI
//! interface into PNG files using CPUI's CPU renderer, so it also works when
//! desktop automation approval is unavailable.
//!
//! Run: `cargo run -p bililiveloom-desktop --bin screenshots`

#[path = "../app.rs"]
mod app;
#[path = "../async_rt.rs"]
mod async_rt;
#[path = "../covers.rs"]
mod covers;
#[path = "../forms.rs"]
mod forms;
#[path = "../pages/mod.rs"]
mod pages;
#[path = "../theme.rs"]
mod theme;
#[path = "../tray.rs"]
mod tray;
#[path = "../widgets.rs"]
mod widgets;

use app::{DesktopApp, Page};
use bililiveloom_core::models::*;
use bililiveloom_core::MediaInfo;
use chrono::{Duration as ChronoDuration, Utc};
use cpui::{Context, Offscreen, Theme};
use forms::*;
use bililiveloom_core::recording::{
    self, AttemptConfigSnapshot, AttemptEndCause, AttemptState, AttemptTrigger, EngineKind,
    LiveEndReason, LiveSession, LiveSessionState, MediaFileKind, MediaFileOwner, MediaFileState,
    RecordingAttempt, RecordingStore, Room,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn main() {
    if let Err(err) = run() {
        eprintln!("screenshots failed: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().to_path_buf();
    let out_dir = std::env::var("BLT_SCREENSHOT_DIR").map(PathBuf::from).unwrap_or_else(|_| project.join("docs").join("screenshots"));
    let data_dir = std::env::var("BLT_SCREENSHOT_DATA_DIR").map(PathBuf::from).unwrap_or_else(|_| project.join("target").join("ui-shots").join("data"));
    let _ = fs::remove_dir_all(&data_dir);
    fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;

    // Prepare a clean workspace before opening the app.
    let mut settings = Settings::for_dir(&data_dir);
    settings.auto_start_webhook = false;
    settings.max_concurrent = 2;
    settings.webhook_port = 23972;
    settings.appearance = AppearancePref::Light;
    fs::write(data_dir.join("settings.json"), serde_json::to_vec_pretty(&settings).unwrap()).map_err(|e| e.to_string())?;
    unsafe { std::env::set_var("BLT_DATA_DIR", &data_dir); }
    unsafe { std::env::set_var("BLT_NO_AUTO_RECORDER", "1"); }
    let mut app = DesktopApp::new_with_startup(false)?;
    // Deterministic local cover thumbnails for the room-card wall; the card
    // code sees a matching memory-cache entry and never touches the network.
    seed_synthetic_covers(&mut app);
    let (light, dark) = theme::themes();

    // Warm up the CPUI context (layout cache, fonts) before patching display state.
    {
        let mut target = Offscreen::new(1440.0, 900.0, 1.0).map_err(|e| e.to_string())?;
        let mut ctx = Context::new(light);
        ctx.frame(&mut target, &mut app);
        ctx.frame(&mut target, &mut app);
    }
    let base = app.snapshot.clone();
    let records = PathBuf::from(&base.settings.records_dir);
    let outputs = PathBuf::from(&base.settings.output_dir);
    // A placeholder output file lets the synthetic upload draft show a real
    // non-empty local size; it is deliberately not a valid video.
    let _ = fs::create_dir_all(&outputs);
    let _ = fs::write(outputs.join("深夜电台_成片.mp4"), vec![0u8; 96 * 1024]);

    // Bring up the real recorder + one real room for an honest engine-state screenshot.
    // If a host cannot start it, visuals still fall back to synthetic room data below.
    let _ = app.backend.start_webhook();
    if app.backend.start_recorder().is_ok() {
        let _ = app.backend.add_room("5440", true);
        let _ = app.backend.refresh_recorder();
    }
    app.refresh_snapshot();
    let recorder_base = app.snapshot.recorder.clone();
    let webhook_base = app.snapshot.webhook.clone();
    let tools_base = app.snapshot.tools.clone();
    let rev = app.backend.revision();

    // Seed library display data (actual files are not needed for the screenshot).
    app.library.root = records.to_string_lossy().into_owned();
    app.library.loaded = true;
    app.library.files = synthetic_media(&records);
    app.library.selected_path = Some(app.library.files[0].path.clone());
    app.library.notes = "扫描了 3 个子目录；仅显示前 500 个支持的媒体文件".into();

    // 01 / 02 dashboard in both themes.
    for (name, pref, theme) in [
        ("01-dashboard-light.png", AppearancePref::Light, light),
        ("02-dashboard-dark.png", AppearancePref::Dark, dark),
    ] {
        let mut snap = base.clone();
        apply_display(&mut snap, pref, &records, &outputs, &recorder_base, &webhook_base, &tools_base, true);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = pref;
        app.settings.draft.appearance = pref;
        app.page = Page::Dashboard;
        app.async_rt.last_live_sync = Instant::now();
        capture(&mut app, theme, &out_dir.join(name))?;
    }

    // 03 Create page (light) with an honest auto-upload draft.
    {
        let snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap.clone();
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.page = Page::Create;
        app.create.video = records.join("5440").join("深夜电台_20261226.mp4").to_string_lossy().into_owned();
        app.create.subtitle = records.join("5440").join("深夜电台_20261226.xml").to_string_lossy().into_owned();
        app.create.output = outputs.join("深夜电台_成片.mp4").to_string_lossy().into_owned();
        app.create.output_edited = true;
        app.create.encode = EncodeOptions { encoder: Encoder::H264, quality: QualityMode::Crf { value: 23 }, audio: AudioCodec::Aac, preset: "medium".into(), resolution: None, hardware_decode: false, fps: 0, audio_bitrate_kbps: 0 };
        app.create.auto_upload = true;
        app.create.upload_output = true;
        app.publish.upload_title = "【弹幕版】深夜电台：把这一年聊完".into();
        app.publish.upload_tags = "录播,电台,弹幕版".into();
        app.publish.upload_tid = 171;
        app.create.tab = CreateTab::Basic;
        capture(&mut app, light, &out_dir.join("03-create-light.png"))?;
        app.create.tab = CreateTab::Upload;
        capture_sized(&mut app, light, &out_dir.join("35-create-publish-light.png"), 1440.0, 1300.0)?;
        // 26 Burn advanced options: hot-progress overlay enabled.
        app.create.tab = CreateTab::Basic;
        app.create.burn_hot_progress = true;
        app.create.burn_hot_progress_interval = 10.0;
        app.create.burn_hot_progress_height = 60;
        capture(&mut app, light, &out_dir.join("26-create-burn-overlay-light.png"))?;
        app.create.burn_hot_progress = false;
    }

    // 04 Tools / hot-progress (dark).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap.clone();
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.draft.appearance = AppearancePref::Dark;
        app.page = Page::Tools;
        app.sidebar_media_open = true;
        app.sidebar_tools_open = true;
        app.tools.tab = ToolsTab::HotProgress;
        app.tools.last_tab = ToolsTab::HotProgress;
        app.tools.input = records.join("5440").join("深夜电台_20261226.xml").to_string_lossy().into_owned();
        app.tools.output = outputs.join("深夜电台_高能进度.png").to_string_lossy().into_owned();
        app.tools.output_edited = true;
        app.tools.hot_width = 1280;
        app.tools.hot_height = 60;
        app.tools.hot_interval = 10.0;
        app.tools.hot_duration = 4521.0;
        app.tools.overwrite = false;
        capture(&mut app, dark, &out_dir.join("04-tools-hotprogress-dark.png"))?;
    }

    // 05 Library (dark).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.page = Page::Library;
        app.library.query.clear();
        app.library.filter = LibKindFilter::All;
        capture(&mut app, dark, &out_dir.join("05-library-dark.png"))?;
        // 27 Restore banner for the most recent app-trash move (synthetic state).
        app.library.last_trash = Some(crate::forms::TrashUndo {
            original: outputs.join("已移除示例.mp4").to_string_lossy().into_owned(),
            trashed: std::path::Path::new(&app.snapshot.data_dir).join("library-trash").join("demo-00000000-已移除示例.mp4").to_string_lossy().into_owned(),
        });
        capture_sized(&mut app, dark, &out_dir.join("27-library-restore-banner-dark.png"), 1440.0, 1000.0)?;
        app.library.last_trash = None;
        // 28 Cross-restart trash list, including one legacy entry without metadata.
        let shots_data = app.snapshot.data_dir.clone();
        app.library.trash_list_open = true;
        app.library.trash_entries = vec![
            TrashEntry {
                trashed_path: std::path::Path::new(&shots_data).join("library-trash").join("demo-00000001-已移除示例.mp4").to_string_lossy().into_owned(),
                name: "已移除示例.mp4".into(),
                original_path: Some(outputs.join("已移除示例.mp4").to_string_lossy().into_owned()),
                size_bytes: 1_920_000_000,
                trashed_at_ms: 1_790_000_000_000,
            },
            TrashEntry {
                trashed_path: std::path::Path::new(&shots_data).join("library-trash").join("1700000000000-deadbeef-legacy clip.mp4").to_string_lossy().into_owned(),
                name: "legacy clip.mp4".into(),
                original_path: None,
                size_bytes: 64_000_000,
                trashed_at_ms: 1_700_000_000_000,
            },
        ];
        capture_sized(&mut app, dark, &out_dir.join("28-library-trash-list-dark.png"), 1440.0, 1200.0)?;
        app.library.trash_list_open = false;
        app.library.trash_entries.clear();
    }

    // 06–08 Live page tabs.
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap.clone();
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.live.tab = LiveTab::Rooms;
        app.page = Page::Live;
        app.async_rt.last_live_sync = Instant::now();
        capture(&mut app, dark, &out_dir.join("06-live-rooms-dark.png"))?;

        // Add-room and per-room configuration sheets (the redesigned flows).
        app.live.add_open = true;
        app.sheet_room_add_open = true;
        app.live.add_room_input = "https://live.bilibili.com/5440".into();
        let previous_auto_record = app.live.auto_record;
        app.live.auto_record = true;
        capture(&mut app, dark, &out_dir.join("33-live-add-sheet-dark.png"))?;
        app.live.add_open = false;
        app.sheet_room_add_open = false;
        app.live.add_room_input.clear();
        app.live.add_pending_request = None;
        app.live.auto_record = previous_auto_record;

        app.live.room_config_id = Some(5440);
        app.live.room_overrides = bililiveloom_core::recording::RoomOverrides {
            save_cover: Some(true),
            danmaku_gift: Some(false),
            danmaku_raw: Some(true),
            danmaku_account: Some(bililiveloom_core::recording::DanmakuAccountSelection::Anonymous),
            ..Default::default()
        };
        app.sheet_room_open = true;
        capture_sized(&mut app, dark, &out_dir.join("34-live-room-config-dark.png"), 1440.0, 1500.0)?;
        app.live.room_config_id = None;
        app.live.room_overrides = Default::default();
        app.sheet_room_open = false;
        app.live.room_config_error = None;

        let mut dark_snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        dark_snap.settings.appearance = AppearancePref::Dark;
        app.snapshot = dark_snap;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.draft.appearance = AppearancePref::Dark;
        app.live.tab = LiveTab::History;
        app.live.selected_session = Some("sess-live-1226".into());
        app.page = Page::Live;
        capture(&mut app, dark, &out_dir.join("08-live-history-dark.png"))?;
    }

    // 09 Tasks (dark).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.tasks.group = TaskGroup::All;
        app.tasks.kind_filter = None;
        app.tasks.search.clear();
        app.tasks.selected_id = Some("t-burn-0001".into());
        app.page = Page::Tasks;
        capture(&mut app, dark, &out_dir.join("09-tasks-dark.png"))?;
    }

    // 10 Automation rules (light) and 11 events (dark).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.automation.tab = AutomationTab::Rules;
        app.page = Page::Automation;
        capture(&mut app, light, &out_dir.join("10-automation-rules-light.png"))?;

        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.draft.appearance = AppearancePref::Dark;
        app.automation.tab = AutomationTab::Events;
        app.page = Page::Automation;
        capture(&mut app, dark, &out_dir.join("11-automation-events-dark.png"))?;
    }

    // 12 Publish upload (light), honest not-logged-in state.
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.publish.tab = PublishTab::Upload;
        app.publish.upload_files = vec![
            outputs.join("深夜电台_成片.mp4").to_string_lossy().into_owned(),
        ];
        app.publish.upload_title = "【弹幕版】深夜电台：把这一年聊完".into();
        app.publish.upload_desc = "录播原片加了弹幕，留作这一年的结尾。\n\n时间轴：00:00 开场 · 12:30 读评论 · 38:10 晚安".into();
        app.publish.upload_tags = "录播,电台,弹幕版".into();
        app.publish.upload_tid = 171;
        app.publish.upload_copyright = 1;
        app.publish.upload_cover.clear();
        app.publish.upload_submit_pref = 0;
        app.publish.upload_template_id = "tpl-readcomments-demo".into();
        app.publish.upload_template_name.clear();
        app.publish.upload_dynamic = "今晚八点，读评论见。".into();
        app.publish.upload_no_reprint = true;
        app.publish.upload_only_self = false;
        app.publish.preflight = None;
        app.page = Page::Publish;
        capture(&mut app, light, &out_dir.join("12-publish-upload-light.png"))?;
        let original_files = app.publish.upload_files.clone();
        app.publish.upload_files.extend([
            outputs.join("深夜电台_第02段.mp4").to_string_lossy().into_owned(),
            outputs.join("深夜电台_第03段.mp4").to_string_lossy().into_owned(),
        ]);
        app.publish.upload_part_title = "第 {{index}} 段".into();
        capture_sized(&mut app, light, &out_dir.join("37-publish-parts-light.png"), 1180.0, 1700.0)?;
        app.publish.upload_files = original_files;
        app.publish.upload_part_title.clear();
    }

    // 13 Settings tools (light).
    {
        apply_base(&mut app, &base, AppearancePref::Light);
        app.last_rev = rev;
        app.page = Page::Settings;
        app.settings.tab = SettingsTab::Tools;
        app.settings.load(&app.snapshot.settings);
        capture(&mut app, light, &out_dir.join("13-settings-tools-light.png"))?;
    }

    // 14 About (dark).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.tools = tools_base.clone();
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.draft.appearance = AppearancePref::Dark;
        app.page = Page::About;
        capture(&mut app, dark, &out_dir.join("14-about-dark.png"))?;
    }

    // 15 Rule editor sheet (light) – exercises the modal editing form.
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.webhook = webhook_base.clone();
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.page = Page::Automation;
        app.automation.tab = AutomationTab::Rules;
        let rule = app.snapshot.automation.rules.iter().find(|r| r.id == "rule-upload").cloned().unwrap();
        app.automation.draft = RuleDraft::from_rule(&rule);
        app.automation.editing_id = Some(rule.id.clone());
        app.sheet_rule_open = true;
        capture(&mut app, light, &out_dir.join("15-rule-editor-light.png"))?;
    }

    // 16–17 Compact 1180×720 captures at the minimum supported window size.
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.page = Page::Dashboard;
        app.async_rt.last_live_sync = Instant::now();
        capture_sized(&mut app, light, &out_dir.join("16-dashboard-compact.png"), 1180.0, 720.0)?;
        app.page = Page::Tasks;
        app.tasks.selected_id = Some("t-burn-0001".into());
        capture_sized(&mut app, light, &out_dir.join("17-tasks-compact.png"), 1180.0, 720.0)?;
    }

    // 18–19 Subscriptions and the expanded download options (new in 0.2).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.subscription_check_minutes = 60;
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.page = Page::Publish;
        app.publish.tab = PublishTab::Subscribe;
        app.publish.sub_dir = outputs.to_string_lossy().into_owned();
        capture(&mut app, light, &out_dir.join("18-publish-subscriptions-light.png"))?;
        // 25 Subscription inline editor: quality/download directory only; baseline/seen stay intact.
        app.publish.sub_edit_id = Some("sub-season-demo".into());
        app.publish.sub_edit_quality = 2;
        app.publish.sub_edit_dir = outputs.join("订阅新目录").to_string_lossy().into_owned();
        capture(&mut app, light, &out_dir.join("25-publish-subscription-edit-light.png"))?;
        app.publish.sub_edit_id = None;
        app.publish.tab = PublishTab::Records;
        capture(&mut app, light, &out_dir.join("36-publish-records-light.png"))?;
        app.publish.tab = PublishTab::Download;
        app.publish.download_url = "https://www.bilibili.com/video/BV1demo0000001".into();
        app.publish.download_dir = outputs.to_string_lossy().into_owned();
        app.publish.download_mode = 0;
        app.publish.download_pages = "1-3,5".into();
        app.publish.download_all_pages = false;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.draft.appearance = AppearancePref::Dark;
        app.snapshot.settings.appearance = AppearancePref::Dark;
        capture(&mut app, dark, &out_dir.join("19-publish-download-dark.png"))?;
    }

    // 20 WebDAV remote sync tab (dark).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.draft.appearance = AppearancePref::Dark;
        app.page = Page::Publish;
        app.publish.tab = PublishTab::Webdav;
        app.publish.webdav_source = records.to_string_lossy().into_owned();
        app.publish.webdav_url = "https://dav.example.com/dav/backup".into();
        app.publish.webdav_username = "recorder".into();
        app.publish.webdav_password.clear();
        app.publish.webdav_remote_dir = "BiliLiveLoom/录播".into();
        capture(&mut app, dark, &out_dir.join("20-publish-webdav-dark.png"))?;
    }

    // 21 Settings → notification channels (light, first separate tab).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.notify_task_finished = true;
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.load(&app.snapshot.settings);
        app.settings.tab = SettingsTab::Notifications;
        app.page = Page::Settings;
        app.settings.notify_new_kind = NotificationChannelKind::Telegram;
        app.settings.notify_new_name = "录播告警 · Telegram".into();
        app.settings.notify_new_url.clear();
        app.settings.notify_new_token = "placeholder-token".into();
        app.settings.notify_new_target = "123456789".into();
        capture(&mut app, light, &out_dir.join("21-settings-notifications-light.png"))?;
    }

    // 29 Settings → General with the per-user autostart card (light).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.load(&app.snapshot.settings);
        app.settings.tab = SettingsTab::General;
        app.page = Page::Settings;
        app.settings.autostart_enabled = false;
        app.settings.autostart_notice = None;
        capture_sized(&mut app, light, &out_dir.join("29-settings-autostart-light.png"), 1440.0, 1200.0)?;
    }

    // 30 Settings → Recorder with FFmpeg engine options and WebHook card.
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.recorder_engine = RecorderEngine::Ffmpeg;
        snap.settings.recorder_segment_mode = RecorderSegmentMode::TimeOrSize;
        snap.settings.recorder_quality = 25000;
        snap.settings.recorder_stream_format = RecorderStreamFormat::Fmp4;
        snap.settings.recorder_stream_codec = RecorderStreamCodec::Av1;
        snap.settings.auto_start_webhook = true;
        snap.settings.webhook_blacklist.clear();
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.load(&app.snapshot.settings);
        app.settings.tab = SettingsTab::Recorder;
        app.settings.recorder_tab = 0;
        app.page = Page::Settings;
        capture_sized(&mut app, light, &out_dir.join("30-recorder-settings-light.png"), 1440.0, 2200.0)?;
        app.settings.recorder_tab = 1;
        capture_sized(&mut app, light, &out_dir.join("32-recorder-bilibili-light.png"), 1440.0, 1200.0)?;
    }

    // 31 Live recording page with the FFmpeg engine selected (no global start button).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Dark, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.recorder_engine = RecorderEngine::Ffmpeg;
        snap.recorder.engine = RecorderEngine::Ffmpeg;
        snap.recorder.version = "FFmpeg 直播录制".into();
        snap.settings.auto_start_webhook = true;
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Dark;
        app.settings.load(&app.snapshot.settings);
        app.page = Page::Live;
        app.live.tab = LiveTab::Rooms;
        capture(&mut app, dark, &out_dir.join("31-live-ffmpeg-dark.png"))?;
    }

    // 22 Upload page at the 1180×720 minimum window (template row wraps).
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.appearance = AppearancePref::Light;
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.page = Page::Publish;
        app.publish.tab = PublishTab::Upload;
        app.publish.upload_files = vec![outputs.join("深夜电台_成片.mp4").to_string_lossy().into_owned()];
        app.publish.upload_title = "【弹幕版】深夜电台：把这一年聊完".into();
        app.publish.upload_desc = "录播原片加了弹幕，留作这一年的结尾。\n\n时间轴：00:00 开场 · 12:30 读评论 · 38:10 晚安".into();
        app.publish.upload_tags = "录播,电台,弹幕版".into();
        app.publish.upload_tid = 171;
        app.publish.upload_copyright = 1;
        app.publish.upload_source.clear();
        app.publish.upload_cover.clear();
        app.publish.upload_submit_pref = 0;
        app.publish.upload_dynamic = "今晚八点，读评论见。".into();
        app.publish.upload_no_reprint = true;
        app.publish.upload_only_self = false;
        app.publish.upload_template_id = "tpl-readcomments-demo".into();
        app.publish.upload_template_name.clear();
        app.publish.preflight = None;
        capture_sized(&mut app, light, &out_dir.join("22-publish-upload-compact.png"), 1180.0, 720.0)?;
    }

    // 23 Append parts to an existing submission (light): only target/account/submit matter.
    {
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.appearance = AppearancePref::Light;
        app.snapshot = snap;
        app.last_rev = rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.page = Page::Publish;
        app.publish.tab = PublishTab::Upload;
        app.publish.upload_files = vec![outputs.join("深夜电台_成片.mp4").to_string_lossy().into_owned()];
        app.publish.upload_title = "【弹幕版】深夜电台：把这一年聊完".into();
        app.publish.upload_append_mode = true;
        app.publish.upload_append_to = "BV1GJ411x7h7".into();
        app.publish.upload_account.clear();
        app.publish.upload_submit_pref = 0;
        app.publish.upload_submit = "app".into();
        app.publish.preflight = None;
        capture(&mut app, light, &out_dir.join("23-publish-append-light.png"))?;
    }

    // 24 Tasks page while the queue is paused (light): running work continues, queued work waits.
    {
        app.backend.set_queue_paused(true);
        let paused_rev = app.backend.revision();
        let mut snap = display_snapshot(&base, AppearancePref::Light, &records, &outputs, &recorder_base, &webhook_base, &tools_base);
        snap.settings.appearance = AppearancePref::Light;
        app.snapshot = snap;
        app.last_rev = paused_rev;
        app.applied_appearance = AppearancePref::Light;
        app.settings.draft.appearance = AppearancePref::Light;
        app.page = Page::Tasks;
        app.tasks.selected_id = Some("t-burn-0001".into());
        capture(&mut app, light, &out_dir.join("24-tasks-paused-light.png"))?;
        app.backend.set_queue_paused(false);
    }

    app.backend.shutdown();
    println!("Screenshots written to {}", out_dir.display());
    Ok(())
}

fn apply_base(app: &mut DesktopApp, base: &AppSnapshot, pref: AppearancePref) {
    app.snapshot = base.clone();
    app.snapshot.settings.appearance = pref;
    app.applied_appearance = pref;
    app.settings.draft.appearance = pref;
}

fn display_snapshot(
    base: &AppSnapshot,
    pref: AppearancePref,
    records: &Path,
    outputs: &Path,
    recorder: &RecorderCached,
    webhook: &WebhookStatus,
    tools: &ToolsStatus,
) -> AppSnapshot {
    let mut snap = base.clone();
    apply_display(&mut snap, pref, records, outputs, recorder, webhook, tools, true);
    snap
}

fn apply_display(
    snap: &mut AppSnapshot,
    pref: AppearancePref,
    records: &Path,
    outputs: &Path,
    recorder: &RecorderCached,
    webhook: &WebhookStatus,
    tools: &ToolsStatus,
    _with_recorder: bool,
) {
    snap.settings.appearance = pref;
    snap.settings.notification_channels = synthetic_notification_channels();
    snap.presets.uploads = synthetic_upload_templates();
    snap.tools = tools.clone();
    snap.webhook = webhook.clone();
    snap.tasks = synthetic_tasks(records, outputs);
    // Recording history/stats come from a valid recording-domain store fixture
    // only; there is no legacy live store to populate.
    snap.recording = synthetic_recording(records);
    snap.automation = synthetic_automation();
    snap.inbox = synthetic_inbox();
    snap.subscriptions = synthetic_subscriptions(outputs);
    snap.upload_records = synthetic_upload_records(outputs);
    snap.room_cache = synthetic_rooms();
    snap.recorder = synthetic_recorder(recorder);
    snap.stats = dashboard_stats(&snap);
    snap.state_error = None;
}

fn synthetic_notification_channels() -> Vec<NotificationChannel> {
    vec![
        NotificationChannel {
            id: "notify-tg-demo".into(), name: "主力 Telegram".into(), kind: NotificationChannelKind::Telegram,
            enabled: true, url: String::new(), token: "demo-telegram-token".into(), target: "123456789".into(), username: String::new(),
        },
        NotificationChannel {
            id: "notify-ntfy-demo".into(), name: "手机上追录播".into(), kind: NotificationChannelKind::Ntfy,
            enabled: true, url: "https://ntfy.sh".into(), token: String::new(), target: "blt-demo-topic".into(), username: String::new(),
        },
        NotificationChannel {
            id: "notify-wecom-demo".into(), name: "录播组群通知".into(), kind: NotificationChannelKind::Wecom,
            enabled: false, url: "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=demo".into(), token: String::new(), target: String::new(), username: String::new(),
        },
    ]
}

fn synthetic_upload_records(outputs: &Path) -> Vec<bililiveloom_core::upload_records::UploadRecord> {
    use bililiveloom_core::upload_records::*;
    let now = Utc::now();
    let file = |name: &str, size: u64| UploadFileFingerprint {
        path: outputs.join(name).to_string_lossy().into_owned(),
        size,
        modified_ms: 0,
    };
    let approved = UploadRecord {
        id: "rec-demo-approved".into(),
        task_id: Some("t-upload-0002".into()),
        account_id: "main".into(),
        kind: "new".into(),
        target: "BV1demo0000001".into(),
        bvid: Some("BV1demo0000001".into()),
        title: "【弹幕版】周五夜谈 · 读评论".into(),
        status: UploadRecordStatus::Approved,
        status_message: "审核通过".into(),
        reject_reason: String::new(),
        parts: vec![UploadPartInfo { index: 1, title: "周五夜谈_成片".into(), cid: 1 }],
        files: vec![file("周五夜谈_成片.mp4", 96 * 1024)],
        plan: UploadPost {
            season_section: "12345".into(),
            comment: "本期已更新，感谢观看。".into(),
            pin_comment: true,
            recycle_source: true,
        },
        steps: vec![
            PostStep { kind: STEP_SEASON.into(), status: PostStepStatus::Succeeded, attempts: 1, message: "已加入合集小节 12345".into(), result: "12345".into(), updated_at: Some(now) },
            PostStep { kind: STEP_COMMENT.into(), status: PostStepStatus::Succeeded, attempts: 1, message: "已发布评论（rpid 123456）".into(), result: "123456".into(), updated_at: Some(now) },
            PostStep { kind: STEP_PIN.into(), status: PostStepStatus::Failed, attempts: 1, message: "biliup 评论置顶失败：需要重新登录".into(), result: String::new(), updated_at: Some(now) },
        ],
        recycle: RecycleState { status: RecycleStatus::Pending, message: String::new(), receipts: Vec::new(), updated_at: None },
        spec: None,
        created_at: now - chrono::Duration::hours(3),
        updated_at: now - chrono::Duration::minutes(12),
        last_checked_at: Some(now - chrono::Duration::minutes(12)),
        last_check_error: None,
        ..Default::default()
    };
    let unknown = UploadRecord {
        retry_claimed: false,
        id: "rec-demo-unknown".into(),
        task_id: Some("t-upload-0007".into()),
        account_id: "main".into(),
        kind: "append".into(),
        target: "BV1demo0000002".into(),
        bvid: Some("BV1demo0000002".into()),
        title: "追加分 P · 深夜电台_第二部分".into(),
        status: UploadRecordStatus::Unknown,
        status_message: "上传任务被取消；平台可能已收到部分数据，请先核对稿件或确认未提交".into(),
        reject_reason: String::new(),
        parts: Vec::new(),
        files: vec![file("深夜电台_第二部分.mp4", 96 * 1024)],
        plan: UploadPost::default(),
        steps: Vec::new(),
        recycle: RecycleState::default(),
        spec: None,
        created_at: now - chrono::Duration::minutes(40),
        updated_at: now - chrono::Duration::minutes(30),
        last_checked_at: None,
        audit_failures: 0,
        event_source: String::new(),
        last_check_error: None,
        room_id: Some(5440),
        rule_id: Some("rule-auto-upload".into()),
        recorded_started_at: Some(now - chrono::Duration::minutes(120)),
        recorded_ended_at: Some(now - chrono::Duration::minutes(45)),
        auto_merge: true,
    };
    vec![approved, unknown]
}

fn synthetic_upload_templates() -> Vec<UploadTemplate> {
    vec![
        UploadTemplate {
            part_title: String::new(),
            id: "tpl-readcomments-demo".into(), name: "读评论 · 周四夜谈".into(),
            title: "【弹幕版】周五夜谈 · 读评论".into(),
            desc: "由 BiliLiveLoom 自动投稿。\n评论区精选合辑".into(),
            tags: "录播,读评论,杂谈".into(), tid: 171, copyright: 1, source: String::new(), submit: "app".into(),
            dynamic: "今晚八点，读评论见。".into(), no_reprint: true, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, line: String::new(), limit: 3, created_at: Utc::now(),
            no_watermark: false,
            cover_ratio: 0,
            cover_fit: 0,
},
        UploadTemplate {
            part_title: String::new(),
            id: "tpl-daily-demo".into(), name: "日常录播 · 自制".into(),
            title: "【录播】日常直播回放".into(), desc: "录播原片弹幕版".into(), tags: "录播,弹幕版".into(),
            tid: 171, copyright: 1, source: String::new(), submit: "app".into(),
            dynamic: String::new(), no_reprint: false, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, line: String::new(), limit: 3, created_at: Utc::now(),
            no_watermark: false,
            cover_ratio: 0,
            cover_fit: 0,
},
    ]
}

fn synthetic_subscriptions(outputs: &Path) -> Vec<Subscription> {
    let now = Utc::now();
    let dir = outputs.to_string_lossy().into_owned();
    vec![
        Subscription {
            id: "sub-season-demo".into(),
            name: "深夜电台 · 完整录播".into(),
            url: "https://space.bilibili.com/2132180406/lists/576913?type=season".into(),
            kind: "season".into(), mid: 2132180406, sub_id: 576913,
            quality: "1080p".into(), account: "main".into(), account_id: "main".into(), download_dir: dir.clone(),
            enabled: true, baseline_done: true, include_existing: false, seen: (0..6).map(|i| format!("BV1demo{i:07}")).collect(),
            last_checked: Some(now - chrono::Duration::minutes(12)), last_error: None, last_found: 2,
            last_listed: 0,
            created_at: now - chrono::Duration::days(4),
        },
        Subscription {
            id: "sub-series-demo".into(),
            name: "周五夜谈 · 切片系列".into(),
            url: "https://space.bilibili.com/1891335475/lists/5157111?type=series".into(),
            kind: "series".into(), mid: 1891335475, sub_id: 5157111,
            quality: "best".into(), account: "main".into(), account_id: "main".into(), download_dir: dir,
            enabled: true, baseline_done: true, include_existing: false, seen: (0..128).map(|i| format!("BV1series{i:06}")).collect(),
            last_checked: Some(now - chrono::Duration::minutes(28)), last_error: Some("读取 B 站合集/系列失败：请求超时（下轮会自动重试）".into()),
            last_found: 0, created_at: now - chrono::Duration::days(12),
            last_listed: 0,
        },
    ]
}

fn dashboard_stats(snap: &AppSnapshot) -> DashboardStats {
    let mut s = DashboardStats::default();
    for t in &snap.tasks {
        match t.status {
            TaskStatus::Queued => s.queued += 1,
            TaskStatus::Running => s.running += 1,
            TaskStatus::Failed => s.failed += 1,
            TaskStatus::Succeeded => s.completed += 1,
            TaskStatus::Cancelled => {}
        }
    }
    let recording = recording::history::dashboard_recording_stats(&snap.recording);
    s.recordings = recording.recordings;
    s.active_recordings = recording.active_recordings;
    s.recorded_bytes = recording.recorded_bytes;
    s.recordings_duration = recording.recordings_duration;
    s.unread_notifications = snap.inbox.items.iter().filter(|n| !n.read).count();
    s
}

fn synthetic_recorder(base: &RecorderCached) -> RecorderCached {
    let mut rec = base.clone();
    rec.running = true;
    rec.pid = rec.pid.or(Some(48216));
    rec.version = if rec.version.trim().is_empty() { "FFmpeg 直播录制".into() } else { rec.version.clone() };
    let mut rooms = vec![
        RecorderRoom {
            id: "01KFR7A2".into(), room_id: 5440, short_id: 5440, uid: 123456, group_id: None,
            name: "阿岚的测试频道".into(), title: "晚安，明天见".into(),
            cover: fixture_cover_url(5440),
            parent_area_name: Some("生活".into()), area_name: Some("电台".into()),
            is_streaming: false, is_recording: false, auto_record: true, retry: None,
        },
        RecorderRoom {
            id: "01KFR7A3".into(), room_id: 223344, short_id: 0, uid: 778899, group_id: None,
            name: "星野记录员".into(), title: "周五夜谈 · 读评论".into(),
            cover: fixture_cover_url(223344),
            parent_area_name: Some("虚拟主播".into()), area_name: Some("杂谈".into()),
            is_streaming: true, is_recording: true, auto_record: true, retry: None,
        },
        // Auto-record off: the room is still polled and can be started manually.
        RecorderRoom {
            id: "01KFR7A4".into(), room_id: 334455, short_id: 0, uid: 334455, group_id: None,
            name: "手动录制的频道".into(), title: "想录的时候再手动开始".into(),
            cover: fixture_cover_url(334455),
            parent_area_name: Some("游戏".into()), area_name: Some("单机".into()),
            is_streaming: true, is_recording: false, auto_record: false, retry: None,
        },
        // Recording started manually with auto-record off: shows 录制中 but no
        // 自动录制 badge.
        RecorderRoom {
            id: "01KFR7A5".into(), room_id: 445566, short_id: 0, uid: 445566, group_id: None,
            name: "手动开始的频道".into(), title: "手动开始后正在录制".into(),
            cover: fixture_cover_url(445566),
            parent_area_name: Some("生活".into()), area_name: Some("户外".into()),
            is_streaming: true, is_recording: true, auto_record: false, retry: None,
        },
    ];
    if base.rooms.iter().any(|r| r.room_id == 5440) {
        // keep synthetic metadata deterministic
    }
    rooms.dedup_by_key(|r| r.room_id);
    rec.rooms = rooms;
    rec.error = None;
    rec.last_sync = Some(Utc::now());
    rec
}

fn synthetic_rooms() -> Vec<(u32, LiveRoomInfo)> {
    vec![
        (5440, LiveRoomInfo { room_id: 5440, short_id: 5440, uid: 123456, uname: "阿岚的测试频道".into(), title: "晚安，明天见".into(), area: "生活 · 电台".into(), live_status: 0, online: 0, cover: fixture_cover_url(5440), live_started_at: None }),
        (223344, LiveRoomInfo { room_id: 223344, short_id: 0, uid: 778899, uname: "星野记录员".into(), title: "周五夜谈 · 读评论，以及一些没来得及回答的问题".into(), area: "虚拟主播 · 杂谈".into(), live_status: 1, online: 18420, cover: fixture_cover_url(223344), live_started_at: Some(Utc::now() - ChronoDuration::minutes(75)) }),
        (334455, LiveRoomInfo { room_id: 334455, short_id: 0, uid: 334455, uname: "手动录制的频道".into(), title: "想录的时候再手动开始".into(), area: "游戏 · 单机".into(), live_status: 1, online: 2310, cover: fixture_cover_url(334455), live_started_at: Some(Utc::now() - ChronoDuration::minutes(28)) }),
        (445566, LiveRoomInfo { room_id: 445566, short_id: 0, uid: 445566, uname: "手动开始的频道".into(), title: "手动开始后正在录制".into(), area: "生活 · 户外".into(), live_status: 1, online: 980, cover: fixture_cover_url(445566), live_started_at: Some(Utc::now() - ChronoDuration::minutes(140)) }),
    ]
}

fn fixture_cover_url(room_id: u32) -> String {
    format!("https://cover.invalid/{room_id}.png")
}

/// Preload deterministic generated cover thumbnails for the synthetic rooms
/// so the room-card wall never performs network I/O during screenshots.
fn seed_synthetic_covers(app: &mut DesktopApp) {
    for room_id in [5440u32, 223344, 334455, 445566] {
        let url = fixture_cover_url(room_id);
        app.live.set_cover(room_id, url, Some(synthetic_cover(room_id)));
    }
}

/// A small deterministic gradient cover (480×216, the same aspect the real
/// thumbnail cache produces).
fn synthetic_cover(room_id: u32) -> cpui::Bitmap {
    let (from, to) = match room_id {
        5440 => ([24, 40, 84], [64, 110, 230]),
        223344 => ([84, 28, 44], [240, 122, 89]),
        334455 => ([16, 70, 78], [60, 170, 140]),
        _ => ([58, 36, 92], [190, 100, 190]),
    };
    let (w, h) = (480u32, 216u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            // Diagonal progress plus a soft horizontal band for visual depth.
            let mut t = (x as f32 / w as f32) * 0.65 + (y as f32 / h as f32) * 0.35;
            let band = ((x as f32 / w as f32 - 0.62).abs() * 7.0).min(1.0);
            t = (t * 0.85 + (1.0 - band) * 0.22).clamp(0.0, 1.0);
            for channel in 0..3 {
                let value = from[channel] as f32 + (to[channel] as f32 - from[channel] as f32) * t;
                rgba.push(value.clamp(0.0, 255.0) as u8);
            }
            rgba.push(255);
        }
    }
    cpui::Bitmap::from_rgba(w, h, rgba).expect("cover fixture dimensions match RGBA data")
}

fn item_relative(room: &str, name: &str) -> String {
    format!("{room}\\{name}")
}

fn synthetic_media(records: &Path) -> Vec<MediaInfo> {
    let base = records.to_string_lossy().into_owned();
    vec![
        MediaInfo { path: format!("{base}\\5440\\深夜电台_20261226.mp4"), name: "深夜电台_20261226.mp4".into(), extension: "mp4".into(), kind: "video".into(), size_bytes: 1_842_331_648, duration_seconds: Some(4521.0), width: Some(1920), height: Some(1080), video_codec: "h264".into(), audio_codec: "aac".into(), fps: Some(60.0), bit_rate: Some(3_260_000), modified_epoch_ms: Some(1_798_200_000_000), probe_error: None },
        MediaInfo { path: format!("{base}\\5440\\深夜电台_20261226.xml"), name: "深夜电台_20261226.xml".into(), extension: "xml".into(), kind: "danmaku".into(), size_bytes: 8_438_112, modified_epoch_ms: Some(1_798_200_100_000), ..Default::default() },
        MediaInfo { path: format!("{base}\\223344\\周五夜谈_20261225.flv"), name: "周五夜谈_20261225.flv".into(), extension: "flv".into(), kind: "video".into(), size_bytes: 2_106_667_212, duration_seconds: Some(5412.0), width: Some(1920), height: Some(1080), video_codec: "h264".into(), audio_codec: "aac".into(), fps: Some(30.0), bit_rate: Some(3_110_000), modified_epoch_ms: Some(1_798_200_200_000), probe_error: None },
        MediaInfo { path: format!("{base}\\223344\\周五夜谈_20261225.ass"), name: "周五夜谈_20261225.ass".into(), extension: "ass".into(), kind: "subtitle".into(), size_bytes: 1_204_320, modified_epoch_ms: Some(1_798_200_300_000), ..Default::default() },
    ]
}

fn synthetic_tasks(records: &Path, outputs: &Path) -> Vec<TaskSnapshot> {
    let now = Utc::now();
    let rec = records.to_string_lossy().into_owned();
    let out = outputs.to_string_lossy().into_owned();
    let mut tasks = Vec::new();
    let add = |id: &str, spec: TaskSpec, status: TaskStatus, progress: f64, stage: &str, ago_min: i64, logs: Vec<&str>| -> TaskSnapshot {
        let mut t = TaskSnapshot::new(spec.clone(), false);
        t.id = id.into();
        t.created_at = now - ChronoDuration::minutes(ago_min);
        t.started_at = if status == TaskStatus::Queued { None } else { Some(now - ChronoDuration::minutes(ago_min - 1)) };
        t.finished_at = if status.is_terminal() { Some(now - ChronoDuration::minutes((ago_min - 3).max(0))) } else { None };
        t.status = status;
        t.progress = progress;
        t.stage = stage.into();
        t.logs = logs.into_iter().map(str::to_string).collect();
        if status == TaskStatus::Succeeded {
            if let Some(o) = t.spec.output_path() { t.outputs = vec![o.to_string()]; }
        }
        t
    };

    let burn = BurnSpec {
        input: format!("{rec}\\5440\\深夜电台_20261226.mp4"),
        subtitle: format!("{rec}\\5440\\深夜电台_20261226.xml"),
        output: format!("{out}\\深夜电台_成片.mp4"),
        encode: EncodeOptions::default(),
        danmaku: DanmakuOptions::default(),
        subtitle_offset_seconds: 0.0, trim_start: 0.0, trim_duration: None, fonts_dir: String::new(), overwrite: false,
    
        hot_progress_overlay: None,};
    let mut t1 = add("t-burn-0001", TaskSpec::Burn(burn), TaskStatus::Running, 0.46, "压制中 · 1.8x · 已处理 00:05:42 / 00:12:24", 2, vec![
        "[开始] 弹幕压制 深夜电台_20261226.mp4（深夜电台_20261226.xml）→ 深夜电台_成片.mp4",
        "[命令] C:\\BiliLive\\tools\\ffmpeg.exe -hide_banner -nostdin -y -loglevel warning -nostats -progress pipe:1 -i 深夜电台_20261226.mp4 -map 0:v:0 -map 0:a:0? -vf ass=filename=sub.ass -c:v libx264 -crf 23 -preset medium -c:a aac -b:a 192k -movflags +faststart 深夜电台_成片.mp4",
        "[弹幕] DanmakuFactory 2.1.2 · XML → ASS 完成（31,842 个事件）",
        "[压制] 正在编码视频帧，已处理 00:05:42，速度 1.8x",
    ]);
    t1.follow_up = Some(Box::new(TaskSpec::Upload(UploadSpec {
        part_titles: Vec::new(),
        append_expected_parts: None,
        files: vec![format!("{out}\\深夜电台_成片.mp4")],
        title: "【弹幕版】深夜电台：把这一年聊完".into(), desc: String::new(),
        tags: "录播,电台,弹幕版".into(), tid: 171, copyright: 1, source: String::new(),
        cover: String::new(), account_id: "main".into(), account: String::new(), submit: "app".into(),
        dynamic: String::new(), no_reprint: false, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, dtime: 0, append_to: String::new(), append_only: false, line: String::new(), limit: 3,
        no_watermark: false,
            post: Default::default(),
        })));
    tasks.push(t1);
    let upload = UploadSpec { part_titles: Vec::new(), append_expected_parts: None, files: vec![format!("{out}\\周五夜谈_成片.mp4")], title: "【弹幕版】周五夜谈 · 读评论".into(), desc: "由 BiliLiveLoom 自动投稿。".into(), tags: "录播,杂谈".into(), tid: 171, copyright: 1, source: String::new(), cover: String::new(), account_id: "main".into(), account: String::new(), submit: "app".into(), dynamic: String::new(), no_reprint: false, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, dtime: 0, append_to: String::new(), append_only: false, line: String::new(), limit: 3,
        no_watermark: false,
            post: Default::default(),
        };
    let mut t2 = add("t-upload-0002", TaskSpec::Upload(upload), TaskStatus::Queued, 0.0, "等待执行", 1, vec!["[排队] 等待可用并发槽位"]);
    t2.automated = true;
    t2.follow_up = None;
    tasks.push(t2);
    tasks.push(add("t-ass-0003", TaskSpec::DanmakuConvert(DanmakuConvertSpec { input: format!("{rec}\\5440\\深夜电台_20261226.xml"), output: format!("{out}\\深夜电台_20261226.ass"), options: DanmakuOptions::default(), overwrite: false }), TaskStatus::Succeeded, 1.0, "已完成", 14, vec!["[开始] XML 弹幕转 ASS", "[命令] DanmakuFactory -i xml 深夜电台_20261226.xml -o ass 深夜电台_20261226.ass", "[完成] 已生成 ASS 字幕（12.6 MB）"]));
    tasks.push(add("t-hot-0004", TaskSpec::HotProgress(HotProgressSpec { input: format!("{rec}\\5440\\深夜电台_20261226.xml"), output: format!("{out}\\深夜电台_高能进度.png"), width: 1280, height: 60, interval_seconds: 10.0, duration_seconds: 4521.0, color: "#F9F5F3".into(), fill_color: "#333333".into(), overwrite: false }), TaskStatus::Succeeded, 1.0, "已完成", 26, vec!["[开始] 生成高能进度 PNG", "[输出] 深夜电台_高能进度.png（1280×120，透明）"]));
    let mut failed = add("t-clip-0005", TaskSpec::Clip(ClipSpec { input: format!("{rec}\\5440\\深夜电台_20261226.mp4"), output: format!("{out}\\切片_等等这段太好笑了.mp4"), start_seconds: 1830.0, duration_seconds: Some(18.0), encode: None, overwrite: false }), TaskStatus::Failed, 0.12, "失败", 42, vec!["[开始] 切片 深夜电台_20261226.mp4（起点 1830.00s）", "[命令] ffmpeg -hide_banner -ss 1830.000 -i 深夜电台_20261226.mp4 -t 18.000 -map 0:v:0 -map 0:a:0? -c copy ...", "[失败] FFmpeg 切片失败（退出码 1）：Invalid data found when processing input"]);
    failed.error = Some("FFmpeg 切片失败（退出码 1）：Invalid data found when processing input".into());
    tasks.push(failed);
    tasks.push(add("t-transcode-0006", TaskSpec::Transcode(TranscodeSpec { input: format!("{rec}\\223344\\周五夜谈_20261225.flv"), output: format!("{out}\\周五夜谈_转码.mp4"), encode: EncodeOptions { encoder: Encoder::H264, quality: QualityMode::Crf { value: 24 }, audio: AudioCodec::Aac, preset: "medium".into(), resolution: Some([1920, 1080]), hardware_decode: false, fps: 0, audio_bitrate_kbps: 0 }, trim_start: 0.0, trim_duration: None, overwrite: false }), TaskStatus::Succeeded, 1.0, "已完成", 68, vec!["[开始] 转码 周五夜谈_20261225.flv → 周五夜谈_转码.mp4", "[完成] libx264 / CRF 24 / AAC 192k，输出 2.0 GB"]));
    tasks.push(add("t-sync-0007", TaskSpec::Sync(SyncSpec { source: format!("{rec}\\5440"), destination: "D:\\录播归档\\阿岚".into(), recursive: true, conflict: SyncConflict::Skip }), TaskStatus::Succeeded, 1.0, "同步完成", 128, vec!["[计划] 共 5 项：复制 4 项（2.6 GB），跳过 1 项", "[同步完成] 复制 4 个，跳过 1 个"]));
    tasks
}

/// A valid recording-domain fixture: two rooms, one live session with a
/// completed (rotated) attempt and a running attempt owning two video rows,
/// and one ended session with a single completed attempt. `validate()` is
/// checked so the History screenshot shows exactly what the real store accepts.
fn synthetic_recording(records: &Path) -> RecordingStore {
    let now = Utc::now();
    let rec = records.to_string_lossy().into_owned();
    let mut store = RecordingStore::default();
    for (room_id, name, title) in [
        (5440u32, "阿岚的测试频道", "晚安，明天见"),
        (223344, "星野记录员", "周五夜谈 · 读评论"),
    ] {
        let mut room = Room::new(room_id, true, now - ChronoDuration::days(30));
        room.name = name.into();
        room.title = title.into();
        store.rooms.push(room);
    }
    // Content snapshot frozen at the recording session start. The second
    // attempt below is a Retry/new session and carries the same snapshot; the
    // ended-session attempt is left without one to show the old-record label.
    let attempt_snapshot = AttemptConfigSnapshot {
        captured_at: now - ChronoDuration::minutes(126),
        engine: RecorderEngine::BililiveFlv,
        records_dir: rec.clone(),
        quality: 10000,
        segment_mode: RecorderSegmentMode::Time,
        segment_minutes: 120,
        danmaku_enabled: true,
        ..Default::default()
    };

    // Live session: attempt 1 completed when the segment rotated; attempt 2 is
    // still running and owns one closed part plus one part being written.
    let mut live = LiveSession::start("sess-live-1226", 5440, now - ChronoDuration::minutes(126));
    live.room_name = "阿岚的测试频道".into();
    live.title = "深夜电台：把这一年聊完".into();
    live.state = LiveSessionState::Live;
    live.updated_at = now - ChronoDuration::seconds(12);
    let mut first_attempt = RecordingAttempt::new(
        "sess-live-1226:attempt:1",
        "sess-live-1226",
        5440,
        1,
        AttemptTrigger::Auto,
        EngineKind::BililiveFlv,
        now - ChronoDuration::minutes(126),
    );
    first_attempt.state = AttemptState::Completed;
    first_attempt.started_at = Some(now - ChronoDuration::minutes(126));
    first_attempt.ended_at = Some(now - ChronoDuration::minutes(42));
    first_attempt.end_cause = Some(AttemptEndCause::OutputRotated);
    first_attempt.config = Some(attempt_snapshot.clone());
    add_video(
        &mut store,
        &mut live,
        &mut first_attempt,
        "sess-live-1226:attempt:1:media:1",
        "5440",
        "深夜电台_20261226_2100.flv",
        &rec,
        MediaFileState::Closed,
        1_842_331_648,
        Some(2538.0),
        now - ChronoDuration::minutes(126),
        Some(now - ChronoDuration::minutes(42)),
    );
    live.attempts.push(first_attempt.id.clone());
    store.attempts.push(first_attempt);
    let mut second_attempt = RecordingAttempt::new(
        "sess-live-1226:attempt:2",
        "sess-live-1226",
        5440,
        2,
        AttemptTrigger::Retry,
        EngineKind::BililiveFlv,
        now - ChronoDuration::minutes(42),
    );
    second_attempt.state = AttemptState::Running;
    second_attempt.started_at = Some(now - ChronoDuration::minutes(42));
    second_attempt.retry_of = Some("sess-live-1226:attempt:1".into());
    second_attempt.config = Some(attempt_snapshot);
    add_video(
        &mut store,
        &mut live,
        &mut second_attempt,
        "sess-live-1226:attempt:2:media:1",
        "5440",
        "深夜电台_20261226_2242.flv",
        &rec,
        MediaFileState::Closed,
        512_000_000,
        Some(990.0),
        now - ChronoDuration::minutes(42),
        Some(now - ChronoDuration::minutes(2)),
    );
    add_video(
        &mut store,
        &mut live,
        &mut second_attempt,
        "sess-live-1226:attempt:2:media:2",
        "5440",
        "深夜电台_20261226_2300.flv",
        &rec,
        MediaFileState::Writing,
        48_000_000,
        None,
        now - ChronoDuration::minutes(2),
        None,
    );
    live.attempts.push(second_attempt.id.clone());
    store.attempts.push(second_attempt);
    store.sessions.push(live);

    // Ended session, one completed attempt with one closed video file.
    let mut ended = LiveSession::start(
        "sess-live-1225",
        223344,
        now - ChronoDuration::days(1) - ChronoDuration::minutes(92),
    );
    ended.room_name = "星野记录员".into();
    ended.title = "周五夜谈 · 读评论".into();
    ended.state = LiveSessionState::Ended;
    ended.ended_at = Some(now - ChronoDuration::days(1));
    ended.end_reason = Some(LiveEndReason::Offline);
    ended.updated_at = now - ChronoDuration::days(1);
    let mut ended_attempt = RecordingAttempt::new(
        "sess-live-1225:attempt:1",
        "sess-live-1225",
        223344,
        1,
        AttemptTrigger::Auto,
        EngineKind::BililiveFlv,
        now - ChronoDuration::days(1) - ChronoDuration::minutes(92),
    );
    ended_attempt.state = AttemptState::Completed;
    ended_attempt.started_at = Some(now - ChronoDuration::days(1) - ChronoDuration::minutes(92));
    ended_attempt.ended_at = Some(now - ChronoDuration::days(1));
    ended_attempt.end_cause = Some(AttemptEndCause::StreamEnded);
    add_video(
        &mut store,
        &mut ended,
        &mut ended_attempt,
        "sess-live-1225:attempt:1:media:1",
        "223344",
        "周五夜谈_20261225.flv",
        &rec,
        MediaFileState::Closed,
        2_106_667_212,
        Some(5412.0),
        now - ChronoDuration::days(1) - ChronoDuration::minutes(92),
        Some(now - ChronoDuration::days(1)),
    );
    ended.attempts.push(ended_attempt.id.clone());
    store.attempts.push(ended_attempt);
    store.sessions.push(ended);

    let violations = store.validate();
    assert!(
        violations.is_empty(),
        "screenshot recording fixture must be valid: {violations:?}"
    );
    // The History view marks a row "盘上未找到" when its path is not a file.
    // These are synthetic rows with synthetic gigabyte sizes, so materialize
    // empty placeholders under the throwaway screenshot data directory to show
    // the normal closed/writing state instead of a missing-file warning.
    for media in store
        .media_files
        .iter()
        .filter(|media| media.kind == MediaFileKind::Video)
    {
        if let Some(parent) = Path::new(&media.path).parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&media.path, b"");
    }
    store
}

#[allow(clippy::too_many_arguments)]
fn add_video(
    store: &mut RecordingStore,
    session: &mut LiveSession,
    attempt: &mut RecordingAttempt,
    id: &str,
    room_dir: &str,
    file_name: &str,
    records: &str,
    state: MediaFileState,
    size_bytes: u64,
    duration_seconds: Option<f64>,
    opened_at: chrono::DateTime<Utc>,
    closed_at: Option<chrono::DateTime<Utc>>,
) {
    let mut media = bililiveloom_core::recording::MediaFile::new(
        id,
        session.id.clone(),
        MediaFileOwner::attempt(attempt.id.clone()),
        MediaFileKind::Video,
        format!("{records}\\{room_dir}\\{file_name}"),
        format!("{room_dir}/{file_name}"),
        opened_at,
    );
    media.state = state;
    media.size_bytes = size_bytes;
    media.duration_seconds = duration_seconds;
    media.closed_at = closed_at;
    attempt.media_files.push(media.id.clone());
    session.media_files.push(media.id.clone());
    store.media_files.push(media);
}

fn synthetic_automation() -> AutomationStore {
    let now = Utc::now();
    let rules = vec![
        AutomationRule {
            id: "rule-transcode".into(), name: "录播完成后转成 MP4".into(), enabled: true,
            event_type: "FileClosed".into(), room_id: None, title_contains: String::new(),
            action: RuleAction::Transcode { encode: EncodeOptions { encoder: Encoder::H264, quality: QualityMode::Crf { value: 24 }, audio: AudioCodec::Aac, preset: "medium".into(), resolution: Some([1920, 1080]), hardware_decode: false, fps: 0, audio_bitrate_kbps: 0 } },
            created_at: now - ChronoDuration::days(6),
        },
        AutomationRule {
            id: "rule-upload".into(), name: "阿岚的电台 · 压制后自动投稿".into(), enabled: true,
            event_type: "FileClosed".into(), room_id: Some(5440), title_contains: "电台".into(),
            action: RuleAction::Upload { title_template: "【弹幕版】{title}".into(), tid: 171, tags: "录播,电台,弹幕版".into(), copyright: 1, source: String::new(), account: String::new(), account_id: "main".into() },
            created_at: now - ChronoDuration::days(4),
        },
        AutomationRule {
            id: "rule-sync".into(), name: "归档到 D 盘（已暂时停用）".into(), enabled: false,
            event_type: "StreamEnded".into(), room_id: None, title_contains: String::new(),
            action: RuleAction::Sync { destination: "D:\\录播归档\\阿岚".into(), recursive: true, conflict: SyncConflict::Skip },
            created_at: now - ChronoDuration::days(2),
        },
    ];
    let runs = vec![
        RuleRun { id: "run-1".into(), rule_id: "rule-transcode".into(), rule_name: "录播完成后转成 MP4".into(), event_id: "evt-0004".into(), status: "success".into(), message: "已创建任务：转码 · 周五夜谈_20261225.flv".into(), task_id: Some("t-transcode-0006".into()), created_at: now - ChronoDuration::minutes(121), ..Default::default() },
        RuleRun { id: "run-2".into(), rule_id: "rule-upload".into(), rule_name: "阿岚的电台 · 压制后自动投稿".into(), event_id: "evt-0002".into(), status: "failed".into(), message: "无法创建任务：未检测到 biliup 登录凭据".into(), task_id: None, created_at: now - ChronoDuration::minutes(42), ..Default::default() },
    ];
    AutomationStore { rules, runs, processed: vec!["rule-transcode:evt-0004".into()] }
}

fn synthetic_inbox() -> InboxStore {
    let now = Utc::now();
    InboxStore { items: vec![
        Notification { id: "n-1".into(), title: "任务失败".into(), body: "切片 · 深夜电台_20261226.mp4\nFFmpeg 切片失败：Invalid data found when processing input".into(), tone: "danger".into(), created_at: now - ChronoDuration::minutes(40), read: false },
        Notification { id: "n-2".into(), title: "录播文件已完成".into(), body: "星野记录员 · 周五夜谈 · 读评论 · 周五夜谈_20261225.flv".into(), tone: "info".into(), created_at: now - ChronoDuration::minutes(121), read: false },
        Notification { id: "n-3".into(), title: "任务完成".into(), body: "高能进度 · 深夜电台_20261226.xml".into(), tone: "success".into(), created_at: now - ChronoDuration::minutes(26), read: true },
    ] }
}

fn capture(app: &mut DesktopApp, theme: Theme, path: &Path) -> Result<(), String> {
    capture_sized(app, theme, path, 1440.0, 900.0)
}

fn capture_sized(app: &mut DesktopApp, theme: Theme, path: &Path, width: f32, height: f32) -> Result<(), String> {
    let mut target = Offscreen::new(width, height, 1.0).map_err(|e| e.to_string())?;
    let mut ctx = Context::new(theme);
    // Screenshot scenarios inject synthetic snapshots into `app.snapshot`. Keep
    // `last_rev` equal to the live backend revision before every frame so the
    // app's normal `refresh_snapshot()` path cannot replace that synthetic
    // display state with the (mostly empty) real background state.
    app.last_rev = app.backend.revision();
    ctx.frame(&mut target, app);
    app.last_rev = app.backend.revision();
    ctx.frame(&mut target, app);
    // Let CPUI's time-based open/selected/progress transitions settle.
    std::thread::sleep(std::time::Duration::from_millis(900));
    app.last_rev = app.backend.revision();
    ctx.frame(&mut target, app);
    app.last_rev = app.backend.revision();
    ctx.frame(&mut target, app);
    // One more frame lets the first declarative pass settle scrolling and list virtualization.
    app.last_rev = app.backend.revision();
    ctx.frame(&mut target, app);
    let snap = target.snapshot();
    let (w, h) = (snap.width, snap.height);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for px in &snap.pixels {
        let a = ((px >> 24) & 0xff) as u8;
        let r = ((px >> 16) & 0xff) as u8;
        let g = ((px >> 8) & 0xff) as u8;
        let b = (px & 0xff) as u8;
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, w, h);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
    }
    fs::write(path, out).map_err(|e| format!("write {}: {e}", path.display()))?;
    println!("wrote {} ({}×{})", path.display(), w, h);
    Ok(())
}
