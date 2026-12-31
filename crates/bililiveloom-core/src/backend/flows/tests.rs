use super::*;
use std::time::Instant;
const SAMPLE: &[u8] = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00";

fn test_app() -> (Backend, Settings, PathBuf) {
    let root = std::env::temp_dir().join(format!("flows-{}", new_id()));
    fs::create_dir_all(&root).unwrap();
    let mut settings = Settings::for_dir(&root);
    settings.auto_start_webhook = false;
    settings.notify_task_finished = false;
    write_json(&root.join("settings.json"), &settings).unwrap();
    let b = Backend::open(&root).unwrap();
    (b, settings, root)
}
fn fixture(name: &str, whole: bool) -> Flow {
    let mut flow = Flow::new(name);
    flow.whole = whole;
    flow.targets = vec![
        Target {
            source: "blrec".into(),
            room_id: 5440,
        },
        Target {
            source: "blrec".into(),
            room_id: 223344,
        },
    ];
    flow.add(None);
    flow
}
fn delivery(id: &str, kind: &str) -> WebhookEvent {
    WebhookEvent {
        id: id.into(),
        event_type: kind.into(),
        raw_type: kind.into(),
        room_id: Some(5440),
        title: "标题".into(),
        session_id: Some("show".into()),
        file_size: Some(SAMPLE.len() as u64),
        room_name: "房间".into(),
        relative_path: Some(format!("{id}.flv")),
        records_root: None,
        absolute_path: None,
        duration_seconds: Some(3.),
        raw: serde_json::Value::Null,
        occurred_at: None,
        received_at: now(),
    }
}
fn wait_for(test: impl Fn() -> bool) {
    let start = Instant::now();
    while !test() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "等待运行结果超时"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn two_segments_three_flows_and_frozen_group_survive_reopening() {
    let (b, s, root) = test_app();
    b.set_queue_paused(true);
    let mut a = fixture("A", false);
    a.targets.push(a.targets[0].clone());
    let mut c = fixture("C", true);
    for flow in [a.clone(), fixture("B", false), c.clone()] {
        b.save_flow(flow, true).unwrap();
    }
    let ingest = |id: &str, kind: &str| {
        let event = delivery(id, kind);
        b.inner
            .ingest_normalized_webhook(EventSource::Blrec, event, &s, Path::new(&s.records_dir))
            .unwrap();
    };
    for id in ["part1", "part2"] {
        fs::write(Path::new(&s.records_dir).join(format!("{id}.flv")), SAMPLE).unwrap();
        ingest(id, "FileClosed");
        ingest(id, "FileClosed");
        if id == "part1" {
            c.name = "新版 C".into();
            b.save_flow(c.clone(), true).unwrap();
        }
    }
    ingest("end", "SessionEnded");
    b.inner
        .flows
        .receive(EventSource::Custom, &delivery("extra", "FileClosed"), &s)
        .unwrap();
    let view = b.flows();
    assert_eq!(view.recent.len(), 5);
    assert_eq!(
        view.recent
            .iter()
            .filter(|v| v.name == "C" && v.version == 1)
            .count(),
        1
    );
    assert_eq!(view.recent.iter().filter(|v| v.name == "A").count(), 2);
    assert_eq!(view.recent.iter().filter(|v| v.name == "B").count(), 2);
    b.enable_flow(&a.id, false).unwrap();
    b.shutdown();
    drop(b);
    let mut opened = None;
    for _ in 0..100 {
        if let Ok(b) = Backend::open(&root) {
            opened = Some(b);
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let b = opened.unwrap();
    b.inner
        .flows
        .receive(EventSource::Blrec, &delivery("part1", "FileClosed"), &s)
        .unwrap();
    b.set_queue_paused(false);
    wait_for(|| b.flows().recent.iter().all(|v| v.done));
    assert_eq!(b.flows().recent.len(), 5);
    assert!(b.flows().recent.iter().all(|v| !v.can_retry));
    assert_eq!(
        lock(&b.inner.inbox)
            .items
            .iter()
            .filter(|item| item.title == "房间 5440 处理完成")
            .count(),
        5
    );
    b.shutdown();
}

fn local(directory: &Path) -> crate::models::SynchronizerTarget {
    crate::models::SynchronizerTarget::Local {
        directory: directory.display().to_string(),
        recursive: true,
        conflict: crate::models::SyncConflict::Skip,
    }
}

fn bind_sync(b: &Backend, step: &mut Step, name: &str, directory: &Path) {
    let preset = b.create_synchronizer(name, local(directory)).unwrap();
    step.synchronizer = Some(SynchronizerBinding::apply(&preset, &mut step.action).unwrap());
}

#[test]
fn a_paused_run_collects_outstanding_tickets_without_dispatching_more_steps() {
    let (b, s, _) = test_app();
    b.set_queue_paused(true);
    let mut flow = fixture("暂停", false);
    flow.add(None);
    let first = flow.steps[0].id.clone();
    b.save_flow(flow, true).unwrap();
    fs::write(Path::new(&s.records_dir).join("pause.flv"), SAMPLE).unwrap();
    b.inner.flows.receive(EventSource::Blrec, &delivery("pause", "FileClosed"), &s).unwrap();
    b.inner.flows.update(|book| {
        let run = &mut book.runs[0];
        run.paused = true;
        run.work.insert(first.clone(), Batch {
            ticket: Some("no-longer-in-queue".into()),
            ..Default::default()
        });
        Ok(())
    }).unwrap();
    b.set_queue_paused(false);
    b.inner.flows.signal();
    wait_for(|| lock(&b.inner.flows.book).runs[0].results.contains_key(&first));
    let run = lock(&b.inner.flows.book).runs[0].clone();
    assert!(run.paused && run.results.len() == 1);
    assert!(run.work[&first].ticket.is_none());
    b.shutdown();
}

#[test]
fn reject_overwrite_on_unmatched_branch_before_publication() {
    let (b, _, root) = test_app();
    let mut flow = fixture("禁止覆盖", false);
    flow.add(Some(crate::TaskKind::Sync));
    let step = flow.steps.last_mut().unwrap();
    step.gate = Gate::WithoutXml;
    step.inputs = vec![Input::Video];
    let preset = b.create_synchronizer("覆盖", crate::models::SynchronizerTarget::Local {
        directory: root.join("unsafe").display().to_string(),
        recursive: true, conflict: crate::models::SyncConflict::Overwrite,
    }).unwrap();
    step.synchronizer = Some(SynchronizerBinding::apply(&preset, &mut step.action).unwrap());
    assert!(b.save_flow(flow, true).unwrap_err().contains("覆盖"));
    b.shutdown();
}

#[test]
fn partial_copy_preserves_the_cover_receipt_and_retries_only_the_video() {
    let (b, s, root) = test_app();
    let records = Path::new(&s.records_dir);
    let mut flow = fixture("重试", false);
    flow.steps.clear();
    flow.add(Some(crate::TaskKind::Sync));
    let step = &mut flow.steps[0];
    step.inputs = vec![Input::Cover, Input::Video];
    let target = root.join("备份");
    bind_sync(&b, step, "备份", &target);
    b.save_flow(flow, true).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(records.join("concert.flv"), SAMPLE).unwrap();
    image::RgbImage::new(22, 19).save(records.join("concert.cover.jpg")).unwrap();
    fs::write(target.join("concert.flv"), b"already here").unwrap();
    b.inner.flows.receive(EventSource::Blrec, &delivery("concert", "FileClosed"), &s).unwrap();
    wait_for(|| b.flows().recent[0].done);
    let run = &b.flows().recent[0];
    assert!(run.can_retry, "{run:?}");
    {
        let tasks = lock(&b.inner.tasks);
        let first = tasks.tasks.iter().find(|t| t.id == run.tasks[0]).unwrap();
        assert_eq!(first.sync_completed_sources.len(), 1);
        assert_eq!(Path::new(&first.sync_completed_targets[0]), target.join("concert.cover.jpg"));
    }
    fs::rename(target.join("concert.flv"),target.join("old.flv")).unwrap();
    b.change_run(&run.id, true).unwrap();
    wait_for(|| b.flows().recent[0].done);
    let retried = &b.flows().recent[0];
    assert!(!retried.can_retry && retried.tasks.len() == 2, "{retried:?}");
    assert_eq!(fs::read(target.join("concert.flv")).unwrap(), SAMPLE);
    assert_eq!(fs::read_dir(target).unwrap().count(), 3);
    b.shutdown();
}

#[test]
fn target_changes_require_rebinding_and_cannot_redirect_a_published_flow() {
    let (b, s, root) = test_app();
    let mut f = fixture("同步器引用", false);
    f.add(Some(crate::TaskKind::Sync));
    let original = root.join("original");
    let changed = root.join("changed");
    f.steps[1].inputs = vec![Input::Video];
    assert!(b.save_flow(f.clone(), true).unwrap_err().contains("同步器"));
    bind_sync(&b, &mut f.steps[1], "存档", &original);
    b.save_flow(f.clone(), true).unwrap();
    let id = f.steps[1].synchronizer.clone().unwrap().id;
    assert!(
        b.delete_synchronizer(&id)
            .unwrap_err()
            .contains("同步器引用")
    );
    b.save_synchronizer(Some(&id), "改名", local(&original))
        .unwrap();
    b.save_flow(f.clone(), true).unwrap();
    let updated = b
        .save_synchronizer(Some(&id), "改名", local(&changed))
        .unwrap();
    assert!(b.save_flow(f.clone(), true).is_err());
    fs::write(Path::new(&s.records_dir).join("test.flv"), SAMPLE).unwrap();
    b.inner
        .flows
        .receive(EventSource::Blrec, &delivery("test", "FileClosed"), &s)
        .unwrap();
    wait_for(|| b.flows().recent[0].done);
    let view = &b.flows().recent[0];
    assert!(view.can_retry && view.tasks.is_empty(), "{view:?}");
    assert!(!original.exists() && !changed.exists());
    b.enable_flow(&f.id, false).unwrap();
    assert!(b.enable_flow(&f.id, true).is_err());
    f.steps[1].synchronizer =
        Some(SynchronizerBinding::apply(&updated, &mut f.steps[1].action).unwrap());
    b.save_flow(f, true).unwrap();
    b.shutdown();
}

#[test]
fn real_cover_arrives_late_shared_between_flows_and_segments() {
    let (b, s, root) = test_app();
    let records = Path::new(&s.records_dir);
    let target = root.join("封面");
    let preset = b.create_synchronizer("封面备份", local(&target)).unwrap();
    for name in ["一", "二"] {
        let mut flow = fixture(name, false);
        flow.steps.clear();
        flow.add(Some(crate::TaskKind::Sync));
        let step = &mut flow.steps[0];
        step.synchronizer = Some(SynchronizerBinding::apply(&preset, &mut step.action).unwrap());
        step.inputs = vec![Input::Cover];
        step.cover_required = true;
        b.save_flow(flow, true).unwrap();
    }
    for id in ["show_part001", "show_part002"] {
        fs::write(records.join(format!("{id}.flv")), SAMPLE).unwrap();
        b.inner
            .flows
            .receive(EventSource::Blrec, &delivery(id, "FileClosed"), &s)
            .unwrap();
    }
    fs::write(records.join("show.cover.jpg"), b"not an image").unwrap();
    wait_for(|| lock(&b.inner.flows.book).runs.iter().all(|r| r.checked));
    assert!(
        b.flows()
            .recent
            .iter()
            .all(|r| !r.done && r.tasks.is_empty())
    );
    image::RgbImage::new(32, 20)
        .save(records.join("show.cover.jpg"))
        .unwrap();
    b.inner.flows.signal();
    wait_for(|| b.flows().recent.iter().all(|r| r.done));
    let runs = b.flows().recent;
    assert_eq!(runs.len(), 4);
    assert!(runs.iter().all(|r| !r.can_retry), "{runs:?}");
    assert_eq!(
        runs.iter().map(|r| r.tasks.len()).sum::<usize>(),
        1,
        "{runs:?}"
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 1);
    assert_eq!(
        fs::read(target.join("show.cover.jpg")).unwrap(),
        fs::read(records.join("show.cover.jpg")).unwrap()
    );
    b.shutdown();
}

#[test]
fn internal_cover_must_be_registered_for_its_session_even_across_a_retry() {
    use crate::recording::*;
    let (b, s, root) = test_app();
    let records = Path::new(&s.records_dir);
    let original = records.join("initial.cover.jpg");
    image::RgbImage::new(17, 20).save(&original).unwrap();
    image::RgbImage::new(20, 23)
        .save(records.join("retry.cover.jpg"))
        .unwrap();
    fs::write(records.join("retry.flv"), SAMPLE).unwrap();
    let now = now();
    let attempt_id = "show:attempt:1";
    {
        let mut guard = lock(&b.inner.recording_store);
        let store = guard.as_mut().unwrap();
        let mut live = LiveSession::start("show", 5440, now);
        live.attempts.push(attempt_id.into());
        let mut attempt = RecordingAttempt::new(
            attempt_id,
            "show",
            5440,
            1,
            AttemptTrigger::Auto,
            EngineKind::Ffmpeg,
            now,
        );
        attempt.state = AttemptState::Running;
        attempt.started_at = Some(now);
        store.sessions.push(live);
        store.attempts.push(attempt);
    }
    let mut flow = fixture("本应用封面", false);
    flow.targets[0].source = "ffmpeg_internal".into();
    flow.steps.clear();
    flow.add(Some(crate::TaskKind::Sync));
    let target = root.join("封面同步");
    bind_sync(&b, &mut flow.steps[0], "保存本场封面", &target);
    flow.steps[0].inputs = vec![Input::Cover];
    flow.steps[0].cover_required = true;
    b.save_flow(flow, true).unwrap();
    b.inner
        .flows
        .receive(
            EventSource::FfmpegInternal,
            &delivery("retry", "FileClosed"),
            &s,
        )
        .unwrap();
    wait_for(|| lock(&b.inner.flows.book).runs[0].checked);
    assert!(!target.exists());
    let hash = crate::flows::assets::cover_digest(&fs::read(&original).unwrap());
    super::super::recording_cover::register(&b.inner, "show", attempt_id, records, &original, hash)
        .unwrap();
    b.inner.flows.signal();
    wait_for(|| b.flows().recent[0].done);
    assert!(!b.flows().recent[0].can_retry);
    assert!(target.join("initial.cover.jpg").is_file());
    assert!(!target.join("retry.cover.jpg").exists());
    b.shutdown();
}

#[test]
fn missing_cover_can_be_optional_or_fail_one_branch_only() {
    let (b, s, root) = test_app();
    let mut f = fixture("可选和必需", false);
    f.steps.clear();
    for (name, required) in [("必需", true), ("可选", false)] {
        f.add(Some(crate::TaskKind::Sync));
        let step = f.steps.last_mut().unwrap();
        step.inputs = vec![Input::Video, Input::Cover];
        step.cover_required = required;
        bind_sync(&b, step, name, &root.join(name));
    }
    b.save_flow(f, true).unwrap();
    fs::write(Path::new(&s.records_dir).join("missing.flv"), SAMPLE).unwrap();
    b.inner
        .flows
        .receive(EventSource::Blrec, &delivery("missing", "FileClosed"), &s)
        .unwrap();
    b.inner
        .flows
        .update(|book| {
            book.runs[0].touched -= 25;
            Ok(())
        })
        .unwrap();
    b.inner.flows.signal();
    wait_for(|| b.flows().recent[0].done);
    let recent = &b.flows().recent[0];
    assert!(recent.can_retry && recent.tasks.len() == 1, "{recent:?}");
    assert!(!root.join("必需").exists());
    assert_eq!(fs::read(root.join("可选/missing.flv")).unwrap(), SAMPLE);
    b.shutdown();
}

#[test]
fn actual_local_sync_only_retries_failed_branch_and_pins_receipt() {
    let (b, s, root) = test_app();
    let mut flow = fixture("归档", false);
    flow.steps.clear();
    let mut targets = Vec::new();
    for folder in ["one", "two"] {
        flow.add(Some(crate::TaskKind::Sync));
        let step = flow.steps.last_mut().unwrap();
        step.inputs = vec![Input::Video];
        let target = root.join(folder);
        bind_sync(&b, step, folder, &target);
        targets.push(target);
    }
    b.save_flow(flow, true).unwrap();
    fs::create_dir_all(&targets[1]).unwrap();
    let blocked = targets[1].join("part01.flv");
    fs::write(&blocked, b"preexisting").unwrap();
    fs::write(Path::new(&s.records_dir).join("part01.flv"), SAMPLE).unwrap();
    b.inner
        .flows
        .receive(EventSource::Blrec, &delivery("part01", "FileClosed"), &s)
        .unwrap();
    wait_for(|| b.flows().recent[0].done);
    let view = b.flows();
    let run = &view.recent[0];
    assert!(run.can_retry, "{:?}", run.details);
    assert_eq!(fs::read(targets[0].join("part01.flv")).unwrap(), SAMPLE);
    assert_eq!(fs::read(&blocked).unwrap(), b"preexisting");
    assert_eq!(run.tasks.len(), 2);
    assert!(b.retry_task(&run.tasks[0]).is_err());
    fs::rename(&blocked, targets[1].join("old.flv")).unwrap();
    b.change_run(&run.id, true).unwrap();
    wait_for(|| b.flows().recent[0].done);
    let result = &b.flows().recent[0];
    assert!(!result.can_retry, "{:?}", result.details);
    assert_eq!(result.tasks.len(), 3);
    assert_eq!(fs::read(&blocked).unwrap(), SAMPLE);
    b.shutdown();
}

#[test]
fn ingress_disk_failure_is_retryable_and_drafts_never_take_effect() {
    let (b, s, root) = test_app();
    let mut flow = fixture("自动化", false);
    b.save_flow(flow.clone(), false).unwrap();
    b.inner
        .flows
        .receive(EventSource::Blrec, &delivery("not-live", "FileClosed"), &s)
        .unwrap();
    assert!(b.flows().recent.is_empty());
    b.save_flow(flow.clone(), true).unwrap();
    flow.name = "草稿".into();
    b.save_flow(flow.clone(), false).unwrap();
    let file = root.join("flows.json");
    fs::rename(&file, root.join("backup")).unwrap();
    fs::create_dir(&file).unwrap();
    let attempt = || {
        b.inner.ingest_normalized_webhook(
            EventSource::Blrec,
            delivery("retry", "FileClosed"),
            &s,
            Path::new(&s.records_dir),
        )
    };
    assert!(attempt().is_err());
    assert!(b.flows().recent.is_empty());
    fs::remove_dir(&file).unwrap();
    attempt().unwrap();
    assert_eq!(b.flows().recent[0].name, "自动化");
    let mut external = fixture("外发", false);
    external.add(Some(crate::TaskKind::Upload));
    assert!(b.save_flow(external.clone(), true).is_err());
    assert!(b.save_flow(external, false).is_ok());
    b.shutdown();
}

#[test]
#[ignore = "Requires local FFmpeg and FFprobe, selected by BLT_FLOW_TEST_TOOLS"]
fn media_worker_runs_two_flows_from_one_local_clip_without_external_services() {
    use std::process::Command;
    let tools = PathBuf::from(std::env::var_os("BLT_FLOW_TEST_TOOLS").unwrap());
    let (b, mut settings, root) = test_app();
    let executable = |name: &str| tools.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    settings.ffmpeg_path = executable("ffmpeg").display().to_string();
    settings.ffprobe_path = executable("ffprobe").display().to_string();
    b.save_settings(settings.clone()).unwrap();
    let src = Path::new(&settings.records_dir).join("local.flv");
    let made = Command::new(&settings.ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=160x90:r=25",
            "-f",
            "lavfi",
            "-i",
            "anullsrc=sample_rate=44100:channel_layout=stereo",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
        ])
        .arg(&src)
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
    let original = fs::read(&src).unwrap();
    let mut expected = Vec::new();
    for (name, kind) in [
        ("音频", crate::TaskKind::AudioExtract),
        ("剪辑", crate::TaskKind::Clip),
    ] {
        let mut f = Flow::new(name);
        f.targets.push(Target {
            room_id: 5440,
            source: "ffmpeg_internal".into(),
        });
        f.add(Some(kind));
        if let Action::Task(task) = &mut f.steps[0].action
            && let TaskSpec::Clip(clip) = &mut **task
        {
            clip.duration_seconds = Some(1.);
        }
        f.add(Some(crate::TaskKind::Sync));
        let destination = root.join(name);
        bind_sync(&b, &mut f.steps[1], name, &destination);
        expected.push(destination);
        b.save_flow(f, true).unwrap();
    }
    let event = delivery("local", "FileClosed");
    for _ in 0..2 {
        b.inner
            .ingest_normalized_webhook(
                EventSource::FfmpegInternal,
                event.clone(),
                &settings,
                Path::new(&settings.records_dir),
            )
            .unwrap();
    }
    wait_for(|| b.flows().recent.iter().all(|r| r.done));
    let recent = b.flows().recent;
    assert_eq!(recent.len(), 2);
    for r in recent {
        assert!(!r.can_retry, "{r:?}");
        assert_eq!(r.tasks.len(), 2);
    }
    for dest in expected {
        let files: Vec<_> = fs::read_dir(&dest)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1);
        let probe = Command::new(&settings.ffprobe_path)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(&files[0])
            .output()
            .unwrap();
        assert!(probe.status.success());
        assert!(
            String::from_utf8_lossy(&probe.stdout)
                .trim()
                .parse::<f64>()
                .unwrap()
                > 0.
        );
    }
    assert_eq!(original, fs::read(src).unwrap());
    b.shutdown();
}
