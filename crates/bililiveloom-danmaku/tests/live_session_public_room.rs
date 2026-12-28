//! Opt-in smoke test for the full-content live transport together with the
//! ordered segment actor, against a REAL public Bilibili live room.
//!
//! Run with network access and a room that is currently live:
//!
//! ```powershell
//! $env:BILILIVELOOM_DANMAKU_LIVE_ROOM = "<real room id>"
//! cargo test -p bililiveloom-danmaku --test live_session_public_room -- --ignored --nocapture
//! ```
//!
//! The test is ignored by default (like `live_public_room.rs`): it needs
//! network access, the room must be live, and chat rate/content is outside our
//! control. It proves the transport → actor → XML path on real traffic: a
//! successful anonymous connection, accepted events, rows assigned to one
//! segment, and a sealed same-base XML file. It does not test the backend
//! binding, authentication, or the recording supervisor.

use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuLiveSession, DanmakuSegmentActor, LiveSessionConfig,
    LiveSessionState, SegmentMediaProbe, SegmentOpen, SegmentXmlState, SessionCaptureOptions,
    host_tick_ms,
};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[test]
#[ignore = "needs network access to a live public Bilibili room; set BILILIVELOOM_DANMAKU_LIVE_ROOM"]
fn live_session_delivers_real_events_to_the_actor_and_seals_one_xml() {
    let Ok(room_text) = std::env::var("BILILIVELOOM_DANMAKU_LIVE_ROOM") else {
        eprintln!(
            "skipping live smoke test: BILILIVELOOM_DANMAKU_LIVE_ROOM is not set (use the real room id, not the short id)"
        );
        return;
    };
    let room_id: u64 = room_text
        .trim()
        .parse()
        .expect("BILILIVELOOM_DANMAKU_LIVE_ROOM must be a numeric real room id");
    assert!(room_id > 0, "room id must be non-zero");

    let scratch = std::env::temp_dir().join(format!(
        "bililiveloom-danmaku-live-session-{}-{}",
        std::process::id(),
        host_tick_ms()
    ));
    std::fs::create_dir_all(&scratch).expect("create smoke scratch dir");

    let options = SessionCaptureOptions::new(
        room_id,
        "live-smoke-session",
        DanmakuCaptureOptions::default(),
    );
    let actor = Arc::new(
        DanmakuSegmentActor::spawn(options.clone()).expect("spawn danmaku segment actor"),
    );
    let sink_actor = Arc::clone(&actor);
    let session = DanmakuLiveSession::start(LiveSessionConfig::new(options), move |event| {
        // The actor queue is unbounded in this crate today; the smoke test only
        // needs ordering, not the backend's bounded dispatcher.
        let _ = sink_actor.enqueue_event(event);
    })
    .expect("start full-content live session");

    // Open the single segment immediately; rows that arrive before the open is
    // applied go through the bounded pre-open FIFO and are routed on open.
    let video_path = scratch.join("live.flv");
    std::fs::write(&video_path, b"smoke-test-video-placeholder").expect("write placeholder video");
    let opened = actor
        .open_segment(SegmentOpen::new(
            "binding-smoke-1",
            1,
            0,
            &video_path,
            host_tick_ms(),
            unix_ms(),
        ))
        .expect("open segment");
    assert!(opened.temp_created, "segment temp writer should be created");

    // Wait for a successful authenticated connection, then let real chat
    // accumulate in the open segment.
    let connect_deadline = Instant::now() + Duration::from_secs(40);
    let mut connected = false;
    while Instant::now() < connect_deadline {
        let status = session.status();
        if status.stats.successful_connections >= 1 {
            connected = true;
            break;
        }
        if status.state == LiveSessionState::Stopped {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let status = session.status();
    assert!(
        connected,
        "live session did not connect to room {room_id}: state={:?} last_error={:?} stats={:?}",
        status.state, status.last_error, status.stats
    );
    eprintln!(
        "connected to room {room_id}: endpoint={:?} auth={:?}",
        status.endpoint, status.auth_mode
    );

    let collect_deadline = Instant::now() + Duration::from_secs(30);
    let mut accepted = 0;
    while Instant::now() < collect_deadline {
        let stats = actor.stats().expect("actor stats");
        accepted = stats.accepted;
        if accepted >= 10 {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    // Give the last rows time to be processed and flushed before closing.
    std::thread::sleep(Duration::from_millis(1200));
    let tick = host_tick_ms();
    actor.tick(tick).expect("actor tick");
    actor
        .accept_segment(1, tick, SegmentMediaProbe::MediaPresent)
        .expect("accept segment with explicit media probe");
    assert!(
        accepted > 0,
        "connected to room {room_id} but the actor accepted no recordable events (chat may be empty or the room just ended)"
    );

    session.stop();
    let outcome = session.join();
    assert!(
        outcome.stats.successful_connections >= 1,
        "session outcome lost its successful connection: {:?}",
        outcome
    );
    actor.barrier().expect("drain transport events into the actor");
    let summary = actor.session_end(host_tick_ms()).expect("end danmaku session");
    let records = actor.drain_records().expect("drain terminal XML records");
    let record = records
        .iter()
        .find(|record| record.binding_id == "binding-smoke-1")
        .expect("one terminal record for the opened segment");
    assert_eq!(
        record.state,
        SegmentXmlState::Sealed,
        "segment XML must seal: failure={:?} summary={:?}",
        record.failure,
        summary
    );
    assert!(record.rows > 0, "sealed XML should contain at least one row");
    assert_eq!(record.video_path, video_path);
    assert!(record.xml_path.exists(), "final XML should exist: {}", record.xml_path.display());
    let xml = std::fs::read_to_string(&record.xml_path).expect("read sealed XML");
    assert!(xml.contains("<d "), "sealed XML should contain at least one chat row: {xml}");
    assert!(
        xml.contains(&format!("room_id=\"{room_id}\"")),
        "XML root should carry the room id: {xml}"
    );
    eprintln!(
        "sealed {} with {} rows ({} bytes) after {} accepted events, {} delivered notifications",
        record.xml_path.display(),
        record.rows,
        record.bytes,
        accepted,
        outcome.stats.notifications
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock before Unix epoch")
        .as_millis() as i64
}
