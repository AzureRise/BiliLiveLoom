use bililiveloom_core::models::{RecorderEngine, Settings};
use bililiveloom_core::Backend;
use std::path::Path;
use std::time::{Duration, Instant};

#[test]
fn probe_ffmpeg_engine_real_recording() {
    if std::env::var("BLT_E2E_NETWORK").ok().as_deref() != Some("1") {
        println!("skipped: set BLT_E2E_NETWORK=1 to run the live FFmpeg-engine probe");
        return;
    }
    let dir = std::env::temp_dir().join(format!("blt-ffmpeg-engine-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut settings = Settings::for_dir(&dir);
    settings.auto_start_webhook = false;
    settings.recorder_engine = RecorderEngine::Ffmpeg;
    settings.ffmpeg_path = std::env::var("BLT_FFMPEG").unwrap_or_default();
    settings.ffprobe_path = std::env::var("BLT_FFPROBE").unwrap_or_default();
    settings.monitor_interval_secs = 5;
    settings.recorder_save_cover = true;
    std::fs::write(dir.join("settings.json"), serde_json::to_vec_pretty(&settings).unwrap()).unwrap();
    let backend = Backend::open(&dir).unwrap();
    let cached = backend.start_recorder().expect("start ffmpeg engine");
    println!("engine cached running={} version={} rooms={}", cached.running, cached.version, cached.rooms.len());
    let mut room = None;
    let mut candidates = bililiveloom_core::bili_api::fetch_live_recommendations().unwrap_or_default();
    candidates.extend([7777u32, 545068, 21452505, 6, 1, 22637261]);
    for candidate in candidates {
        match bililiveloom_core::bili_api::fetch_room_info(candidate) {
            Ok(info) if info.live_status == 1 => { println!("live room {}: {} {}", candidate, info.uname, info.title); room = Some(candidate); break; }
            Ok(info) => println!("room {} offline/replay: {} live={}", candidate, info.uname, info.live_status),
            Err(err) => println!("room {} info error: {err}", candidate),
        }
    }
    let Some(room) = room else { println!("NO LIVE ROOM - probe skipped"); backend.shutdown(); return; };
    let added = backend.add_room(&room.to_string(), true).expect("add room");
    println!("added room {} name={} auto={}", added.room_id, added.name, added.auto_record);
    let start = Instant::now();
    let mut recording = false;
    while start.elapsed() < Duration::from_secs(25) {
        recording = backend.recorder_cached().rooms.iter().any(|r| r.room_id == room && r.is_recording);
        if recording { break; }
        std::thread::sleep(Duration::from_millis(400));
    }
    println!("recording={recording} after {:?} error={:?}", start.elapsed(), backend.recorder_cached().error);
    if recording {
        std::thread::sleep(Duration::from_secs(7));
        println!("stop result={:?}", backend.stop_room_recording(room));
    }
    let cached = backend.recorder_cached();
    println!("after stop running={} error={:?} rooms={:?}", cached.running, cached.error, cached.rooms.iter().map(|r| (r.room_id, r.is_recording)).collect::<Vec<_>>());
    let mut files = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() { walk(&p, out); } else { out.push(p); }
            }
        }
    }
    walk(&dir.join("recordings"), &mut files);
    if recording {
        let deadline = Instant::now();
        while deadline.elapsed() < Duration::from_secs(20) {
            files.clear();
            walk(&dir.join("recordings"), &mut files);
            if files.iter().any(|f| f.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("mp4"))) { break; }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    for f in &files { println!("FILE {} size={:?}", f.display(), std::fs::metadata(f).map(|m| m.len())); }
    let snap = backend.snapshot();
    println!(
        "recording sessions={} attempts={} media={:?}",
        snap.recording.sessions.len(),
        snap.recording.attempts.len(),
        snap.recording
            .media_files
            .iter()
            .map(|media| (media.id.clone(), media.state, media.size_bytes, media.relative_path.clone()))
            .collect::<Vec<_>>()
    );
    if let Some(ffprobe) = std::env::var("BLT_FFPROBE").ok().filter(|s| !s.is_empty()) {
        for f in &files { println!("PROBE {:?}", bililiveloom_core::media::probe_media(Path::new(&ffprobe), f).map(|i| (i.duration_seconds, i.width, i.height, i.video_codec, i.audio_codec))); }
    }
    if let Ok(rd) = std::fs::read_dir(dir.join("logs")) {
        for e in rd.flatten() {
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            println!("LOG {}: {}", e.file_name().to_string_lossy(), text.lines().rev().take(10).collect::<Vec<_>>().join(" | "));
        }
    }
    backend.shutdown();
    assert!(recording, "FFmpeg engine did not enter recording state");
    assert!(!files.is_empty(), "no recording file produced");
    assert!(files.iter().any(|f| f.extension().and_then(|s| s.to_str()).is_some_and(|s| s.eq_ignore_ascii_case("mp4"))), "convert-to-MP4 did not produce an mp4 file: {files:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
