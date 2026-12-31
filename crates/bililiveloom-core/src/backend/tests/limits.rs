use super::*;
use queue_limits::{Cursor, Limits};

fn clip(encode: Option<EncodeOptions>) -> TaskSpec {
    TaskSpec::Clip(ClipSpec {
        input: "in.flv".into(),
        output: "out.mp4".into(),
        start_seconds: 0.0,
        duration_seconds: None,
        encode,
        overwrite: false,
    })
}

fn queued(spec: TaskSpec) -> TaskSnapshot {
    TaskSnapshot::new(spec, false)
}

fn dispatch(tasks: &mut [TaskSnapshot], cursor: &mut Cursor, settings: &Settings) -> Option<usize> {
    let index = cursor.pick(tasks, &Limits::new(settings), 60)?;
    tasks[index].status = TaskStatus::Running;
    cursor.advance(&tasks[index]);
    Some(index)
}

#[test]
fn defaults_preserve_explicit_legacy_cap_and_validate_categories() {
    let mut fresh: Settings = serde_json::from_str("{}").unwrap();
    fresh.fill_missing(Path::new("data"));
    assert_eq!(fresh.max_concurrent, -1);
    assert_eq!(fresh.recording_space_threshold_gib, 0);
    assert_eq!(TaskCategory::ALL.map(|cat| cat.limit(&fresh)), [1, 1, 1, 2, 2]);
    validate_settings(&fresh).unwrap();
    let mut legacy: Settings = serde_json::from_str(r#"{"max_concurrent":2}"#).unwrap();
    legacy.fill_missing(Path::new("data"));
    assert_eq!(legacy.max_concurrent, 2);
    for name in [
        "max_concurrent_encode",
        "max_concurrent_sync",
        "max_concurrent_upload",
        "max_concurrent_download",
        "max_concurrent_other",
    ] {
        for invalid in [0, 17] {
            let mut value = serde_json::to_value(&fresh).unwrap();
            value[name] = json!(invalid);
            assert!(validate_settings(&serde_json::from_value(value).unwrap()).is_err());
        }
    }
    for cap in [-1, 1, 16] {
        fresh.max_concurrent = cap;
        validate_settings(&fresh).unwrap();
        let json = serde_json::to_string(&fresh).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap().max_concurrent, cap);
    }
    for invalid in [-2, 0, 17] {
        fresh.max_concurrent = invalid;
        assert!(validate_settings(&fresh).unwrap_err().contains("max_concurrent"));
    }
}

#[test]
fn invalid_total_does_not_overwrite_saved_settings() {
    let (b, dir) = backend();
    let mut settings = b.snapshot().settings;
    settings.max_concurrent = 1;
    b.save_settings(settings.clone()).unwrap();
    let file = settings_path(&dir);
    let saved = fs::read(&file).unwrap();
    settings.max_concurrent = 0;
    assert!(b.save_settings(settings).is_err());
    assert_eq!(b.snapshot().settings.max_concurrent, 1);
    assert_eq!(fs::read(&file).unwrap(), saved);
    b.shutdown();
    drop(b);
    let corrupt = br#"{"max_concurrent":0}"#;
    fs::write(&file, corrupt).unwrap();
    let error = Backend::open(&dir).err().expect("invalid aggregate cap");
    assert!(error.contains("max_concurrent"), "{error}");
    assert_eq!(fs::read(&file).unwrap(), corrupt);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn encoding_slots_follow_video_work_and_blocked_items_do_not_stall_later_downloads() {
    let settings = Settings {
        max_concurrent: 2,
        ..Default::default()
    };
    let copy = EncodeOptions {
        encoder: Encoder::Copy,
        ..Default::default()
    };
    let transcode = |encode| {
        TaskSpec::Transcode(TranscodeSpec {
            input: "in.flv".into(),
            output: "out.mp4".into(),
            encode,
            trim_start: 0.0,
            trim_duration: None,
            overwrite: false,
        })
    };
    let merge = |encode| {
        TaskSpec::Merge(MergeSpec {
            inputs: vec![],
            output: "out.mp4".into(),
            encode,
            overwrite: false,
        })
    };
    assert_eq!(transcode(copy.clone()).category(), TaskCategory::Other);
    assert_eq!(clip(None).category(), TaskCategory::Other);
    assert_eq!(clip(Some(copy)).category(), TaskCategory::Other);
    assert_eq!(merge(None).category(), TaskCategory::Other);
    assert_eq!(merge(Some(Default::default())).category(), TaskCategory::Encode);
    let mut tasks = [
        queued(transcode(Default::default())),
        queued(clip(Some(Default::default()))),
        queued(download_for("", "")),
        queued(clip(None)),
    ];
    let mut cursor = Cursor::default();
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(0));
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(2));
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), None);
    queue_limits::describe_waits(&mut tasks, &settings, false, false);
    assert_eq!(tasks[1].stage, "等待压制与编码名额 1/1");
    assert_eq!(tasks[3].stage, "等待总名额 2/2");
    tasks[0].status = TaskStatus::Failed;
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(1));
}

#[test]
fn categories_share_slots_across_sources_and_limits_can_change_while_running() {
    let mut settings = Settings {
        max_concurrent: 5,
        ..Default::default()
    };
    let local = TaskSpec::Sync(SyncSpec {
        source: "file.flv".into(),
        additional_sources: vec![],
        retry_skip_sources: vec![],
        directory_target: false,
        destination: "output".into(),
        recursive: true,
        conflict: SyncConflict::Skip,
    });
    let mut append = upload_for("", "");
    if let TaskSpec::Upload(spec) = &mut append {
        spec.append_to = "BV1".into();
        spec.limit = 3;
    }
    let mut subscription = queued(download_for("", ""));
    subscription.automated = true;
    subscription.origin = Some("订阅 · 测试".into());
    let mut tasks = vec![
        queued(clip(Some(Default::default()))),
        queued(local),
        queued(TaskSpec::Webdav(Default::default())),
        queued(upload_for("", "")),
        queued(append),
        queued(download_for("", "")),
        subscription,
        queued(download_for("", "")),
        queued(clip(None)),
        queued(clip(None)),
        queued(clip(None)),
    ];
    let mut cursor = Cursor::default();
    while dispatch(&mut tasks, &mut cursor, &settings).is_some() {}
    let counts = |tasks: &[TaskSnapshot]| {
        TaskCategory::ALL.map(|cat| {
            tasks
                .iter()
                .filter(|t| t.status == TaskStatus::Running && t.spec.category() == cat)
                .count()
        })
    };
    assert_eq!(counts(&tasks), [1, 1, 1, 2, 0]);
    assert_eq!(tasks[6].status, TaskStatus::Running);
    settings.max_concurrent = 2;
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), None);
    assert_eq!(counts(&tasks), [1, 1, 1, 2, 0]);
    settings.max_concurrent = 1;
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), None);
    assert_eq!(counts(&tasks), [1, 1, 1, 2, 0]);
    settings.max_concurrent = -1;
    while dispatch(&mut tasks, &mut cursor, &settings).is_some() {}
    assert_eq!(counts(&tasks), [1, 1, 1, 2, 2]);
    settings.max_concurrent_download = 3;
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(7));
    tasks[1].status = TaskStatus::Succeeded;
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(2));
    tasks[3].status = TaskStatus::Failed;
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(4));
}

#[test]
fn cursor_rotates_sources_skipping_held_and_out_of_window_tasks() {
    let settings = Settings {
        max_concurrent: 1,
        ..Default::default()
    };
    let mut cursor = Cursor::default();
    let mut tasks: Vec<_> = (0..7).map(|_| queued(clip(None))).collect();
    tasks[0].needs_confirmation = true;
    tasks[1].allowed_windows = vec![DailyWindow { start: 70, end: 100 }];
    tasks[4].origin = Some(WORKBENCH_FOLLOW_UP_ORIGIN.into());
    tasks[5].automated = true;
    tasks[5].origin = Some("订阅 · 测试".into());
    tasks[6].automated = true;
    for expected in [2, 4, 5, 6, 3] {
        assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), Some(expected));
        tasks[expected].status = TaskStatus::Succeeded;
    }
    assert_eq!(dispatch(&mut tasks, &mut cursor, &settings), None);
}

#[test]
fn trial_encode_holds_both_slots_and_releases_on_drop() {
    let (b, dir) = backend();
    let guard = b.reserve_encoding_preview().unwrap();
    assert!(b.encoding_preview_active());
    assert!(b.reserve_encoding_preview().is_err());
    let mut tasks = [queued(clip(Some(Default::default()))), queued(clip(None))];
    let mut settings = Settings::default();
    queue_limits::describe_waits(&mut tasks, &settings, false, true);
    assert!(tasks[0].stage.contains("等待压制"));
    assert_eq!(
        Cursor::default().pick(&tasks, &Limits::new(&settings).with_preview(true), 0),
        Some(1)
    );
    settings.max_concurrent = 1;
    assert_eq!(
        Cursor::default().pick(&tasks, &Limits::new(&settings).with_preview(true), 0),
        None
    );
    drop(guard);
    assert!(!b.encoding_preview_active());
    b.set_queue_paused(true);
    assert!(b.reserve_encoding_preview().is_err());
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn raising_saved_limit_dispatches_immediately_and_failed_worker_releases_slot() {
    let (b, dir) = backend();
    b.set_queue_paused(true);
    let mut settings = b.snapshot().settings;
    settings.max_concurrent_other = 1;
    settings.max_concurrent = 1;
    b.save_settings(settings.clone()).unwrap();
    let mut active = queued(clip(None));
    active.status = TaskStatus::Running;
    let missing = queued(TaskSpec::Repair(RepairSpec {
        input: dir.join("missing.flv").to_string_lossy().into_owned(),
        output: dir.join("out.flv").to_string_lossy().into_owned(),
        ..Default::default()
    }));
    let second = queued(missing.spec.clone());
    lock(&b.inner.tasks).tasks = vec![active.clone(), missing, second];
    lock(&b.inner.running).insert(active.id.clone(), CancelToken::new());
    b.set_queue_paused(false);
    assert_eq!(b.snapshot().tasks[1].stage, "等待其他处理名额 1/1");
    settings.max_concurrent_other = 2;
    b.save_settings(settings.clone()).unwrap();
    assert_eq!(b.snapshot().tasks[1].stage, "等待总名额 1/1");
    settings.max_concurrent = -1;
    b.save_settings(settings).unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    while lock(&b.inner.tasks).tasks[2].status != TaskStatus::Failed {
        assert!(Instant::now() < until, "second job should inherit the released slot");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(lock(&b.inner.tasks).tasks[1].status, TaskStatus::Failed);
    assert_eq!(lock(&b.inner.running).len(), 1);
    finish_task(&b.inner, &active.id, TaskRunResult::cancelled());
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn cancellation_holds_slot_until_finish_and_duplicate_completion_has_no_effect() {
    let (b, dir) = backend();
    b.set_queue_paused(true);
    let mut task = queued(clip(Some(Default::default())));
    task.status = TaskStatus::Running;
    let token = CancelToken::new();
    lock(&b.inner.running).insert(task.id.clone(), token.clone());
    lock(&b.inner.tasks).tasks = vec![task.clone(), queued(task.spec.clone())];
    b.cancel_task(&task.id).unwrap();
    assert!(token.is_cancelled());
    let pick = || Cursor::default().pick(&lock(&b.inner.tasks).tasks, &Limits::new(&Settings::default()), 0);
    assert_eq!(pick(), None);
    finish_task(&b.inner, &task.id, TaskRunResult::cancelled());
    finish_task(&b.inner, &task.id, TaskRunResult::failed("duplicate"));
    assert_eq!(pick(), Some(1));
    assert_eq!(lock(&b.inner.tasks).tasks[0].status, TaskStatus::Cancelled);
    assert!(lock(&b.inner.running).is_empty());
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn recording_space_warning_is_shared_and_recovery_allows_the_next_retry() {
    let (b, dir) = backend();
    install_play_info_seam(&b);
    for id in [9081, 9082] {
        add_live_room(&b, id, Some(RecorderEngine::Ffmpeg), true);
    }
    lock(&b.inner.settings).ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
    b.ffmpeg_start_recording(9081, recording::AttemptTrigger::Auto).unwrap();
    lock(&b.inner.settings).recording_space_threshold_gib = u32::MAX;
    b.inner.monitor_recording_space();
    for _ in 0..2 {
        let error = b
            .ffmpeg_start_recording(9082, recording::AttemptTrigger::Auto)
            .unwrap_err();
        assert!(error.contains("录制磁盘空间不足"), "{error}");
        assert!(recording::classify_start_error(&error).retryable());
        assert!(!b.start_in_flight(9082));
    }
    assert!(lock(&b.inner.ffmpeg_active).contains_key(&9081));
    assert_eq!(
        lock(&b.inner.inbox)
            .items
            .iter()
            .filter(|n| n.title == "录制磁盘空间提醒")
            .count(),
        1
    );
    lock(&b.inner.settings).recording_space_threshold_gib = 0;
    b.inner.monitor_recording_space();
    b.ffmpeg_start_recording(9082, recording::AttemptTrigger::Retry)
        .unwrap();
    assert!(lock(&b.inner.ffmpeg_active).contains_key(&9082));
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}
