use bililiveloom_core::models::{RecorderEngine, RecorderStreamCodec, Settings};
use bililiveloom_core::recorder::RecorderClient;
use bililiveloom_core::Backend;
use std::net::TcpListener;
use std::time::{Duration, Instant};

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

/// Real BililiveRecorder v2 CLI probe (local HTTP/GraphQL):
/// launch → apply unified settings → append WebHook → add/toggle rooms →
/// restart engine and verify the app-side mirror restores rooms.
/// Actual v2 network recording needs .NET TLS; in this DSH sandbox .NET fails
/// Schannel credentials, so this probe verifies the editable engine API rather
/// than pretending to record. FFmpeg real recording is covered separately.
#[test]
fn probe_bililive_v2_engine_api_and_room_mirror() {
    if std::env::var("BLT_E2E_NETWORK").ok().as_deref() != Some("1") {
        println!("skipped: set BLT_E2E_NETWORK=1 to run the live 录播姬 v2 CLI probe");
        return;
    }
    let dir = std::env::temp_dir().join(format!("blt-v2-engine-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let port = free_port();
    let hook_port = free_port();
    let mut settings = Settings::for_dir(&dir);
    settings.recorder_engine = RecorderEngine::Bililive;
    settings.recorder_api_port = port;
    settings.webhook_port = hook_port;
    settings.auto_start_webhook = false;
    settings.monitor_interval_secs = 5;
    settings.recorder_quality = 25000;
    settings.recorder_stream_codec = RecorderStreamCodec::Avc;
    settings.recorder_name_rule = "{owner}/{year}-{month}-{date} {hour}-{min}-{sec}-{title}".into();
    settings.recorder_segment_minutes = 30;
    settings.recorder_segment_on_title_change = true;
    settings.recorder_save_cover = true;
    settings.recorder_danmaku = true;
    settings.recorder_danmaku_gift = true;
    settings.recorder_title_keywords = "回放,录播".into();
    if let Ok(path) = std::env::var("BLT_BILIREC_V2") { settings.recorder_path = path; }
    std::fs::write(dir.join("settings.json"), serde_json::to_vec_pretty(&settings).unwrap()).unwrap();
    let backend = Backend::open(&dir).unwrap();
    let cached = backend.start_recorder().expect("start BililiveRecorder v2 CLI");
    println!("V2 ENGINE running={} version={} error={:?} rooms={}", cached.running, cached.version, cached.error, cached.rooms.len());
    assert!(cached.running && cached.version.contains("v2"), "v2 engine must be running: {cached:?}");
    assert!(cached.version.contains("2.20"), "expected the bundled v2 CLI, got {}", cached.version);

    let client = RecorderClient::new(port);
    let global = client.global_config().expect("read v2 global config");
    let value = |field: &str| global.get(field).and_then(|f| f.get("value")).cloned().unwrap_or(serde_json::Value::Null);
    println!("V2 QUALITY {:?}", value("optionalRecordingQuality"));
    println!("V2 TEMPLATE {:?}", value("optionalFileNameRecordTemplate"));
    println!("V2 DANMAKU {:?} CUTTING {:?} MODE {:?}", value("optionalRecordDanmaku"), value("optionalCuttingMode"), value("optionalRecordMode"));
    println!("V2 WEBHOOKS {:?}", value("optionalWebHookUrls"));
    assert!(value("optionalRecordingQuality").as_str().unwrap_or("").starts_with("avc25000"));
    let template = value("optionalFileNameRecordTemplate").as_str().unwrap_or("").to_string();
    assert!(template.contains("{{ name | unescape }}"), "owner token not translated: {template}");
    assert!(template.contains("format_date"), "date token not translated: {template}");
    assert!(template.ends_with(".flv"), "v2 template should end with .flv: {template}");
    assert_eq!(value("optionalRecordDanmaku"), true);
    assert_eq!(value("optionalRecordDanmakuGift"), true);
    assert_eq!(value("optionalSaveStreamCover"), true);
    assert_eq!(value("optionalCuttingByTitle"), true);
    assert_eq!(value("optionalRecordMode").as_u64(), Some(0), "STANDARD enum numeric value");
    assert_eq!(value("optionalCuttingMode").as_u64(), Some(1), "BY_TIME enum numeric value");
    assert!(value("optionalTitleFilterPatterns").as_str().unwrap_or("").contains("回放"));
    let webhooks = value("optionalWebHookUrls").as_str().unwrap_or("").to_string();
    assert!(webhooks.contains(&format!("http://127.0.0.1:{hook_port}/webhook/bililiverecorder")), "webhook not appended: {webhooks:?}");
    assert!(value("optionalTimingCheckInterval").as_u64() == Some(5), "check interval not applied");

    // Add a room through the app backend. v2 accepts it via GraphQL even if
    // its own Bilibili network refresh cannot complete in this sandbox.
    let added = backend.add_room("7777", true).expect("add room through v2 GraphQL");
    println!("V2 ADDED room={} auto={} streaming={} recording={}", added.room_id, added.auto_record, added.is_streaming, added.is_recording);
    assert_eq!(added.room_id, 7777);
    backend.refresh_recorder().unwrap();
    let listed = backend.recorder_cached().rooms.iter().find(|r| r.room_id == 7777).cloned().expect("room listed by v2 API");
    assert!(listed.auto_record);
    backend.set_room_auto_record(7777, false).expect("toggle auto record");
    let mirror: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("v2-rooms.json")).unwrap()).unwrap();
    println!("V2 MIRROR AFTER TOGGLE {mirror}");
    assert_eq!(mirror[0]["auto_record"], false);

    // Restart the engine. Even if v2 could not persist its own config.json,
    // the app mirror is replayed into the new process.
    let _ = backend.stop_recorder();
    let started = Instant::now();
    let mut second = None;
    while started.elapsed() < Duration::from_secs(20) {
        match backend.start_recorder() {
            Ok(c) if c.running => { second = Some(c); break; }
            Ok(_) => {}
            Err(err) => println!("V2 restart retry: {err}"),
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    let second = second.expect("v2 engine restart failed");
    println!("V2 RESTART version={} error={:?}", second.version, second.error);
    backend.refresh_recorder().unwrap();
    let listed = backend.recorder_cached().rooms.iter().find(|r| r.room_id == 7777).cloned().expect("mirrored room restored after restart");
    println!("V2 RESTORED room={} auto={} name={}", listed.room_id, listed.auto_record, listed.name);
    assert!(!listed.auto_record, "mirror must restore the persisted auto-record flag");

    backend.remove_room(7777).expect("remove room via v2 GraphQL");
    backend.refresh_recorder().unwrap();
    assert!(!backend.recorder_cached().rooms.iter().any(|r| r.room_id == 7777));
    let mirror: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("v2-rooms.json")).unwrap()).unwrap();
    assert!(mirror.as_array().unwrap().is_empty(), "removed room must not remain in mirror");
    println!("V2 REMOVED and mirror empty");

    if let Ok(text) = std::fs::read_to_string(dir.join("logs/recorder-engine.log")) {
        let tail: String = text.chars().rev().take(800).collect::<String>().chars().rev().collect();
        println!("V2 ENGINE LOG (tail): {}", tail.replace('\n', " | "));
    }
    backend.shutdown();
}
