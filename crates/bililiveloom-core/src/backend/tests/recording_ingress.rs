use super::*;

fn test_directory() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("loom-ingress-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let mut settings = Settings::for_dir(&dir);
    settings.auto_start_webhook = false;
    settings.recorder_danmaku_chat = false;
    write_json(&settings_path(&dir), &settings).unwrap();
    dir
}

#[test]
fn startup_leaves_old_rosters_and_history_untouched_and_keeps_current_rows() {
    let dir = test_directory();
    let originals = [
        ("ffmpeg-rooms.json", r#"[{"room_id":21,"auto_record":true}]"#),
        ("v2-rooms.json", r#"[{"room_id":22,"auto_record":true}]"#),
        ("live.json", r#"{"sessions":[],"events":[]}"#),
    ];
    for (name, raw) in originals {
        fs::write(dir.join(name), raw).unwrap();
    }
    let mut store = recording::RecordingStore::default();
    store.rooms.push(recording::Room::new(7777, false, now()));
    let mut session = recording::LiveSession::start("existing", 7777, now());
    session.end(recording::LiveEndReason::LegacyImport, now()).unwrap();
    store.sessions.push(session);
    store.save(&dir).unwrap();

    for _ in 0..2 {
        let b = Backend::open(&dir).unwrap();
        let snap = b.snapshot();
        assert_eq!(snap.recording.rooms, store.rooms);
        assert_eq!(snap.recording.sessions, store.sessions);
        let rooms = lock(&b.inner.ffmpeg_rooms).clone();
        assert_eq!(rooms.len(), 1);
        assert_eq!(rooms[0].room_id, 7777);
        assert!(!rooms[0].auto_record);
        b.shutdown();
    }
    for (name, raw) in originals {
        assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), raw);
    }
    assert!(!dir.join("v2-rooms.migrated").exists());
    let _ = fs::remove_dir_all(dir);
}

#[cfg(windows)]
#[test]
fn internal_file_closed_matches_completed_session_and_output() {
    use crate::events::EventSource;
    use crate::flows::assets::{Segment, session_key};

    // Drive the actual recorder, normalizer and event hub. Only the child
    // binary, play URL lookup and sample file bytes are supplied by the test.
    for mode in [RecorderSegmentMode::Off, RecorderSegmentMode::Time] {
        let dir = test_directory();
        let b = Backend::open(&dir).unwrap();
        let emitted = capture_events(&b);
        let mut settings = b.snapshot().settings;
        settings.ffmpeg_path = fake_recorder_binary().to_string_lossy().into_owned();
        settings.recorder_output_format = RecorderOutputFormat::Flv;
        settings.recorder_segment_mode = mode;
        settings.recorder_segment_minutes = 30;
        b.save_settings(settings.clone()).unwrap();
        let id = 7777;
        add_live_room(&b, id, Some(RecorderEngine::Ffmpeg), false);
        install_play_info_seam(&b);
        b.ffmpeg_start_recording(id, recording::AttemptTrigger::Manual).unwrap();
        let (output, root, session_id) = {
            let active = lock(&b.inner.ffmpeg_active);
            let proc = &active[&id];
            assert_eq!(proc.segment_mode, mode);
            let path = if mode == RecorderSegmentMode::Time {
                ffmpeg_recorder::segment_output_path(&proc.output, proc.output_container, 0)
            } else {
                proc.output.clone()
            };
            (path, proc.records_root.clone(), proc.session_id.clone())
        };
        assert!(!session_id.is_empty());
        wait_until_child_exited(&b, id);
        fs::write(&output, b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00").unwrap();
        b.stop_room_recording(id).unwrap();

        let events = lock(&emitted).clone();
        let mut closed = events.iter().filter(|r| r.event.event_type == "FileClosed");
        let record = closed.next().expect("recorder emitted FileClosed");
        assert!(closed.next().is_none());
        assert_eq!(record.source, EventSource::FfmpegInternal);
        let event = &record.event;
        assert_eq!(event.room_id, Some(id));
        assert_eq!(session_key(event), session_id);
        assert_eq!(event.records_root.as_deref().map(Path::new), Some(root.as_path()));
        assert_eq!(event.relative_path.as_deref().map(Path::new), Some(output.strip_prefix(&root).unwrap()));
        let segment = Segment::from_event(record.source, event, &settings).unwrap();
        assert_eq!(Path::new(&segment.video), output);
        segment.check_video().unwrap();

        let store = lock(&b.inner.recording_store).clone().unwrap();
        let session = store.sessions.iter().find(|s| s.id == session_key(event)).unwrap();
        assert_eq!(session.room_id, id);
        assert!(session.state.is_terminal(), "{mode:?}: {:?}", session.state);
        assert!(store.media_files.iter().any(|media| {
            media.session_id == session.id
                && media.state == recording::MediaFileState::Closed
                && Path::new(&media.path) == output
        }));
        b.shutdown();
        drop(b);
        let _ = fs::remove_dir_all(dir);
    }
}
