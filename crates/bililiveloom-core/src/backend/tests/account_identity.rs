use super::*;

#[test]
fn recording_account_play_info_is_pinned_before_selection_even_without_danmaku() {
    use recording::{
        AttemptConfigSnapshot, AttemptTrigger, EffectiveConfig, RecordingAccountSelection,
        RoomOverrides,
    };
    let _lock = BILIUP_CONFIG_DIR_ENV_LOCK
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (b, dir) = backend();
    let config = dir.join("account-fixtures");
    let _env = BiliupConfigDirGuard::set(&config);
    for (key, uid) in [("main", 101), ("other", 202), ("next", 303)] {
        add_recording_account(&b, key, key, uid, key);
        write_recording_account_file(&config, key, uid, "FIXTURE_RECORDING_SECRET");
    }
    install_play_info_seam(&b);
    let mut settings = b.snapshot().settings;
    settings.recording_account_id = "main".into();
    settings.biliup_account = "upload-only".into();
    settings.recorder_danmaku_chat = false;
    settings.recorder_custom_host = "media.example.test".into();
    let prepare = |s: &Settings, selection: Option<RecordingAccountSelection>| {
        let room = RoomOverrides {
            recording_account: selection,
            ..Default::default()
        };
        AttemptConfigSnapshot::from_effective(&EffectiveConfig::resolve(s, &room).unwrap())
    };
    let mut first = prepare(
        &settings,
        Some(RecordingAccountSelection::Account("other".into())),
    );
    let mut second = prepare(&settings, Some(RecordingAccountSelection::Anonymous));
    let mut third = prepare(&settings, None);
    thread::scope(|scope| {
        for (id, snapshot) in [(1, &mut first), (2, &mut second), (3, &mut third)] {
            let b = &b;
            scope.spawn(move || {
                b.pin_recording_identity(id, AttemptTrigger::Auto, snapshot);
                let choice = b.fetch_choice_for_start(id, snapshot).unwrap();
                assert_eq!(snapshot.actual_quality, Some(10000));
                assert!(!choice.url.contains("FIXTURE"));
                assert!(!serde_json::to_string(snapshot).unwrap().contains("FIXTURE"));
            });
        }
    });
    let mut requests = lock(&b.inner.test_play_requests).clone();
    requests.sort_unstable();
    assert_eq!(requests, [(1, Some(202)), (2, None), (3, Some(101))]);
    assert_eq!(first.actual_recording_uid, Some(202));
    assert_eq!(second.actual_recording_uid, None);
    assert_eq!(third.actual_recording_uid, Some(101));
    lock(&b.inner.retry_identity).insert(3, third.clone());
    settings.recording_account_id = "next".into();
    let mut retry = prepare(&settings, None);
    b.pin_recording_identity(3, AttemptTrigger::Retry, &mut retry);
    b.fetch_choice_for_start(3, &mut retry).unwrap();
    assert_eq!(retry.actual_recording_uid, Some(101));
    let mut fresh = prepare(&settings, None);
    b.pin_recording_identity(3, AttemptTrigger::Manual, &mut fresh);
    b.fetch_choice_for_start(3, &mut fresh).unwrap();
    assert_eq!(fresh.actual_recording_uid, Some(303));
    write_recording_account_file(&config, "main", 303, "FIXTURE_CHANGED_UID");
    b.fetch_choice_for_start(3, &mut retry).unwrap();
    assert_eq!(retry.actual_recording_uid, None);
    assert!(retry.recording_degradation.unwrap().contains("UID"));
    lock(&b.inner.test_play_info).as_mut().unwrap()["test_expired"] = json!(true);
    lock(&b.inner.test_play_requests).clear();
    b.fetch_choice_for_start(3, &mut fresh).unwrap();
    assert_eq!(fresh.actual_recording_uid, None);
    assert!(fresh.summary().contains("登录失效"));
    assert_eq!(
        *lock(&b.inner.test_play_requests),
        [(3, Some(303)), (3, None)]
    );
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn account_login_console_verifies_arguments_terminal_and_named_account_outcomes() {
    let (b, dir) = backend();
    let folder = dir.join("模拟 工具 (便携)");
    fs::create_dir_all(&folder).unwrap();
    let binary = folder.join("biliup.exe");
    let source = folder.join("fake_login.rs");
    fs::write(&source, r##"
        use std::{env,io::IsTerminal,process::exit,fs};
        fn main() {
            let args: Vec<_> = env::args().skip(1).collect();
            let scenario = env::current_exe().unwrap().with_extension("txt");
            if args.len() == 6 && args[0] == "auth" && args[1] == "login" {
                if args != ["auth", "login", "--name", &args[3], "--method", "qrcode"] { exit(61); }
                if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && std::io::stderr().is_terminal()) { exit(62); }
                match args[3].as_str() {
                    "fail" => exit(9),
                    "closed" => exit(-1073741510),
                    "delay" => std::thread::sleep(std::time::Duration::from_secs(60)),
                    "shutdown" => {
                        use std::os::windows::fs::OpenOptionsExt;
                        let _marker = fs::OpenOptions::new().write(true).create_new(true).share_mode(0)
                            .open(scenario.with_extension("running")).unwrap();
                        std::thread::sleep(std::time::Duration::from_secs(60));
                    }
                    _ => {}
                }
                fs::write(scenario, &args[3]).unwrap();
            } else if args == ["--json", "auth", "list"] {
                let name = fs::read_to_string(scenario).unwrap();
                if name == "missing" { println!(r#"{{"success":true,"data":{{"items":[]}}}}"#); }
                else if name == "broken" { println!("FIXTURE_PRIVATE_OUTPUT"); }
                else { println!(r#"{{"success":true,"data":{{"items":[{{"name":"{name}","uid":42,"status":"valid"}}]}}}}"#); }
            } else if args.len() == 6 && args == ["auth","status","--offline","--json","--account",&args[5]] {
                let valid = args[5] != "expired";
                let uid = if scenario.with_extension("swapped").exists() { 99 } else { 42 };
                println!(r#"{{"success":true,"data":{{"logged_in":{valid},"uid":{uid},"status":"valid"}}}}"#);
            } else if args.iter().any(|a| a == "upload-file") {
                let i = args.iter().position(|a| a == "--output").unwrap();
                fs::write(&args[i + 1], r#"[{"filename":"fake-part"}]"#).unwrap();
                fs::write(scenario.with_extension("swapped"), "").unwrap();
                println!(r#"{{"success":true,"data":{{}}}}"#);
            } else {
                fs::write(scenario.with_extension("unexpected"), "").unwrap();
                exit(63);
            }
        }
    "##).unwrap();
    let mut command = Command::new("rustc");
    crate::process::hide_console(&mut command);
    let compiled = command
        .arg(&source)
        .arg("-o")
        .arg(&binary)
        .output()
        .unwrap();
    assert!(
        compiled.status.success(),
        "{}",
        String::from_utf8_lossy(&compiled.stderr)
    );
    lock(&b.inner.settings).biliup_path = binary.to_string_lossy().into_owned();
    let wait = |id: &str| {
        let limit = Instant::now() + Duration::from_secs(15);
        loop {
            let op = b
                .account_logins()
                .into_iter()
                .find(|op| op.request_id == id)
                .unwrap();
            if !op.phase.pending() {
                break op;
            }
            assert!(Instant::now() < limit);
            thread::sleep(Duration::from_millis(40));
        }
    };
    for (name, phase) in [
        ("main", LoginPhase::SignedIn),
        ("fail", LoginPhase::Exited),
        ("closed", LoginPhase::Cancelled),
        ("missing", LoginPhase::MissingAccount),
        ("broken", LoginPhase::RefreshFailed),
    ] {
        let id = b.launch_account_login(name).unwrap();
        let result = wait(&id);
        assert_eq!(result.phase, phase, "{name} {:?}", result.exit_code);
        assert_eq!(b.snapshot().accounts.accounts[0].uid, Some(42));
    }
    let old_id = b.snapshot().accounts.accounts[0].id.clone();
    assert_eq!(
        wait(&b.launch_account_login("main").unwrap()).phase,
        LoginPhase::SignedIn
    );
    assert_eq!(b.snapshot().accounts.accounts[0].id, old_id);
    let TaskSpec::Upload(mut upload) = upload_for(&old_id, "main") else {
        unreachable!()
    };
    let sample = dir.join("sample.mp4");
    fs::write(&sample, b"fixture").unwrap();
    upload.files = vec![sample.to_string_lossy().into_owned()];
    upload.part_titles = vec!["第一部分".into()];
    // A provider outside the application swaps credentials after upload-file
    // but before the final publish. Its registry still reports the old UID.
    let result = crate::tasks::run_task(
        &b.inner,
        "fake-upload",
        &TaskSpec::Upload(upload.clone()),
        &CancelToken::new(),
    );
    assert_eq!(result.status, TaskStatus::Failed);
    assert!(
        result
            .error
            .as_deref()
            .is_some_and(|err| err.contains("UID")),
        "{:?}",
        result.error
    );
    assert!(binary.with_extension("swapped").exists());
    assert!(
        !binary.with_extension("unexpected").exists(),
        "publish must never run"
    );
    fs::remove_file(binary.with_extension("swapped")).unwrap();
    lock(&b.inner.accounts).accounts[0].uid = Some(99);
    assert!(b.delete_account(&old_id).unwrap_err().contains("UID"));
    assert!(b.preflight_upload(&upload).err().unwrap().contains("UID"));
    assert!(
        !binary.with_extension("unexpected").exists(),
        "logout and preflight must never run"
    );
    assert_eq!(
        wait(&b.recheck_account("main").unwrap()).phase,
        LoginPhase::ChangedUid
    );
    assert_ne!(b.snapshot().accounts.accounts[0].id, old_id);
    let id = b.launch_account_login("delay").unwrap();
    assert!(b.launch_account_login("DELAY").is_err());
    b.cancel_account_login(&id);
    assert_eq!(wait(&id).phase, LoginPhase::Cancelled);
    let timeout = b
        .timed_account_operation("delay", false, Duration::from_millis(350))
        .unwrap();
    assert_eq!(wait(&timeout).phase, LoginPhase::TimedOut);
    assert_eq!(
        wait(&b.launch_account_login("expired").unwrap()).phase,
        LoginPhase::Invalid
    );
    let request = b.launch_account_login("shutdown").unwrap();
    let marker = binary.with_extension("running");
    let limit = Instant::now() + Duration::from_secs(5);
    while !marker.exists() {
        assert!(Instant::now() < limit);
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        fs::File::open(&marker).is_err(),
        "fixture must own its marker"
    );
    let start = Instant::now();
    b.shutdown();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(
        fs::File::open(&marker).is_ok(),
        "QR child survived shutdown"
    );
    assert_eq!(wait(&request).phase, LoginPhase::Cancelled);
    assert!(b.launch_account_login("closed").is_err());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn account_upload_leases_allow_concurrent_uploads_and_exclude_mutations_by_alias() {
    let (b, dir) = backend();
    let first = b.inner.reserve_account_use("main", false).unwrap();
    let second = b.inner.reserve_account_use("MAIN", false).unwrap();
    assert!(b.reserve_account_login("main", false).is_err());
    assert!(b.inner.reserve_account_use("Main", true).is_err());
    assert!(b.reserve_account_login("other", false).is_ok());
    assert!(b.inner.reserve_account_use("other", false).is_err());
    drop(first);
    assert!(b.reserve_account_login("main", false).is_err());
    drop(second);
    let deletion = b.inner.reserve_account_use("main", true).unwrap();
    assert!(b.reserve_account_login("main", false).is_err());
    assert!(b.inner.reserve_account_use("main", false).is_err());
    drop(deletion);
    assert!(b.reserve_account_login("main", false).is_ok());
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn account_manual_zero_byte_exit_preserves_identity_for_automatic_retry() {
    use recording::{AttemptConfigSnapshot, AttemptTrigger};
    let (b, dir) = backend();
    let mut settings = b.snapshot().settings;
    settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
    settings.recording_account_id = "original".into();
    b.save_settings(settings).unwrap();
    add_live_room(&b, 7689, Some(RecorderEngine::Ffmpeg), true);
    install_play_info_seam(&b);
    b.ffmpeg_start_recording(7689, AttemptTrigger::Manual)
        .unwrap();
    wait_until_child_exited(&b, 7689);
    b.ffmpeg_reap_finished();
    assert!(b.room_retry_attempts(7689) > 0);
    let mut retry = AttemptConfigSnapshot {
        recording_account: "changed".into(),
        ..Default::default()
    };
    b.pin_recording_identity(7689, AttemptTrigger::Retry, &mut retry);
    assert_eq!(retry.recording_account, "original");
    b.shutdown();
    let _ = fs::remove_dir_all(dir);
}
