fn wait_for_check(condition: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(15);
    while !condition() {
        assert!(Instant::now() < until, "timed out waiting for the test check");
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(windows)]
#[test]
fn live_checks_c1_limiting_checks_does_not_limit_twenty_recorders() {
    let (b, dir) = backend();
    let mut settings = b.snapshot().settings;
    settings.max_concurrent = 1;
    settings.recorder_max_concurrent = 3;
    settings.bili_recorder_max_concurrent = 8;
    settings.recorder_wait_ms = 0;
    settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
    b.save_settings(settings).unwrap();
    b.set_queue_paused(true);
    let ids = 8100..8120;
    for id in ids.clone() {
        add_live_room(&b, id, Some(RecorderEngine::Ffmpeg), true);
    }
    install_play_info_seam(&b);
    install_poll_seam(&b, ids.clone().map(|id| live_poll_info(id, Some(now()))).collect());
    let gates: Vec<_> = (0..4).map(|_| StartProbe::new()).collect();
    *lock(&b.inner.test_poll_gates) = ids.clone().zip(gates.iter().cloned()).collect();
    lock(&b.inner.recorder).cached.running = true;
    let worker = b.clone();
    let checks = thread::spawn(move || worker.sync_live());
    wait_for_check(|| b.inner.live_checks.counts(8100) == (3, 17, 1));
    wait_for_check(|| lock(&b.inner.polled_rooms).len() == 3);
    lock(&b.inner.settings).recorder_max_concurrent = 1;
    gates[0].release();
    gates[1].release();
    wait_for_check(|| b.inner.live_checks.counts(8102) == (1, 17, 1));
    assert_eq!(lock(&b.inner.polled_rooms).len(), 3);
    gates[2].release();
    wait_for_check(|| b.inner.live_checks.counts(8103) == (1, 16, 1));
    gates[3].release();
    checks.join().unwrap().unwrap();
    assert_eq!(lock(&b.inner.polled_rooms).len(), 20);
    assert_eq!(lock(&b.inner.ffmpeg_active).len(), 20);
    assert!(lock(&b.inner.running).is_empty());
    assert!(b.queue_paused());
    b.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn live_checks_c2_coalesce_refresh_ignore_deleted_and_disabled_rooms() {
    let (b, dir) = backend();
    let mut settings = b.snapshot().settings;
    settings.recorder_max_concurrent = 4;
    settings.recorder_wait_ms = 0;
    settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
    b.save_settings(settings).unwrap();
    for id in 8200..8205 {
        add_live_room(&b, id, Some(RecorderEngine::Ffmpeg), true);
    }
    install_play_info_seam(&b);
    // No fixture for 8203: a failed query must release its permit for 8204.
    install_poll_seam(&b, [8200, 8201, 8202, 8204].into_iter()
        .map(|id| live_poll_info(id, Some(now()))).collect());
    let gate = StartProbe::new();
    *lock(&b.inner.test_poll_gates) = (8200..8203).map(|id| (id, gate.clone())).collect();
    lock(&b.inner.recorder).cached.running = true;
    let worker = b.clone();
    let checks = thread::spawn(move || worker.ffmpeg_tick());
    wait_for_check(|| lock(&b.inner.ffmpeg_active).contains_key(&8204));
    let worker = b.clone();
    let manual = thread::spawn(move || worker.refresh_room(8200));
    wait_for_check(|| b.inner.live_checks.counts(8200).2 == 2);
    b.remove_room(8201).unwrap();
    b.set_room_auto_record(8202, false).unwrap();
    b.start_room_recording(8200).unwrap();
    gate.release();
    manual.join().unwrap().unwrap();
    checks.join().unwrap().unwrap();
    assert_eq!(lock(&b.inner.polled_rooms).len(), 5);
    assert_eq!(lock(&b.inner.ffmpeg_active).len(), 2);
    assert!(!lock(&b.inner.room_cache).contains_key(&8201));
    assert!(!lock(&b.inner.ffmpeg_active).contains_key(&8202));
    assert_eq!(b.snapshot().recording.attempts.iter().filter(|a| a.room_id == 8200).count(), 1);
    b.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn live_checks_cancel_queued_and_in_flight_refreshes_on_shutdown() {
    let (b, dir) = backend();
    lock(&b.inner.settings).recorder_max_concurrent = 1;
    for id in 8300..8302 {
        add_live_room(&b, id, None, false);
    }
    install_poll_seam(&b, (8300..8302).map(|id| live_poll_info(id, Some(now()))).collect());
    let gate = StartProbe::new();
    lock(&b.inner.test_poll_gates).insert(8300, gate.clone());
    lock(&b.inner.recorder).cached.running = true;
    let worker = b.clone();
    let checks = thread::spawn(move || worker.sync_live());
    wait_for_check(|| b.inner.live_checks.counts(8300) == (1, 1, 1)
        && lock(&b.inner.polled_rooms).len() == 1);
    b.shutdown();
    assert!(checks.join().unwrap().is_err());
    gate.release();
    wait_for_check(|| b.inner.live_checks.counts(8300) == (0, 0, 0));
    assert_eq!(*lock(&b.inner.polled_rooms), vec![8300]);
    assert!(!lock(&b.inner.room_last_poll).contains_key(&8300));
    let _ = std::fs::remove_dir_all(&dir);
}
