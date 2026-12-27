// BiliLiveLoom danmaku engine — independent implementation.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Ignored, environment-gated smoke test against a real public Bilibili room.
//!
//! It is not part of the normal suite: it needs network access and a room that
//! is currently live. Run it explicitly:
//!
//! ```text
//! BILILIVELOOM_DANMAKU_LIVE_ROOM=<real room id> \
//!   cargo test -p bililiveloom-danmaku --test live_public_room -- --ignored --nocapture
//! ```
//!
//! Optional environment variables:
//!
//! * `BILILIVELOOM_DANMAKU_LIVE_SECONDS` — capture window, clamped to `3..=60`
//!   seconds (default `15`).
//! * `BILILIVELOOM_DANMAKU_LIVE_TOKEN` — diagnostic override: a pre-fetched
//!   anonymous token. When set, the automatic WBI-signed `getDanmuInfo` fetch
//!   is skipped and the supplied-token path is exercised.
//!
//! The test is anonymous: it never reads browser cookies or account
//! credentials. By default it uses the recorder's automatic anonymous-token
//! flow. It records for a short window, stops cleanly, and verifies that the
//! capture file exists, is finalized, carries the returned clock origin, and
//! contains exactly as many `<d>` rows as the outcome reports. A quiet room or
//! an anonymous session may produce zero rows; the test only requires a
//! successful connection and a clean stop.

use bililiveloom_danmaku::{
    DanmakuIdentity, Recorder, RecorderConfig, RecorderEvent, RetryPolicy, StopReason,
};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[test]
#[ignore = "needs network access to a live public Bilibili room; set BILILIVELOOM_DANMAKU_LIVE_ROOM"]
fn records_a_live_public_room_for_a_short_window() {
    let Ok(room_id) = std::env::var("BILILIVELOOM_DANMAKU_LIVE_ROOM") else {
        eprintln!(
            "skipping live smoke test: BILILIVELOOM_DANMAKU_LIVE_ROOM is not set (use the real room id, not the short id)"
        );
        return;
    };
    let room_id: u64 = room_id
        .trim()
        .parse()
        .expect("BILILIVELOOM_DANMAKU_LIVE_ROOM must be a numeric real room id");
    assert!(room_id > 0, "room id must be non-zero");
    let seconds = std::env::var("BILILIVELOOM_DANMAKU_LIVE_SECONDS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(15)
        .clamp(3, 60);
    let directory = tempfile::tempdir().expect("create temporary capture directory");

    let retry = RetryPolicy {
        initial_backoff: Duration::from_millis(500),
        max_backoff: Duration::from_secs(3),
        multiplier: 2.0,
        jitter: 0.2,
        max_retries: Some(3),
    };
    let mut config = RecorderConfig::new(room_id, "live-smoke", directory.path().to_path_buf())
        .with_retry(retry);
    // Optional diagnostic/extension-point override: a pre-obtained anonymous
    // token can be supplied instead of letting the recorder fetch one.
    if let Ok(token) = std::env::var("BILILIVELOOM_DANMAKU_LIVE_TOKEN") {
        if !token.is_empty() {
            config = config.with_identity(DanmakuIdentity::authenticated(0, token));
        }
    }
    let (sender, receiver) = mpsc::channel();
    let recorder = Recorder::start_with_callback(config, move |event| {
        let _ = sender.send(event);
    })
    .expect("start anonymous recorder");

    let mut connected = false;
    let mut last_disconnect: Option<String> = None;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < deadline {
        match receiver.recv_timeout(Duration::from_millis(200)) {
            Ok(RecorderEvent::Connecting { attempt, endpoint, .. }) => {
                eprintln!("room {room_id}: connecting (attempt {attempt}) to {endpoint}");
            }
            Ok(RecorderEvent::Connected { attempt, .. }) => {
                connected = true;
                eprintln!("room {room_id}: connected on attempt {attempt}");
            }
            Ok(RecorderEvent::Disconnected { reason, retry_in, .. }) => {
                eprintln!("room {room_id}: disconnected: {reason} (retry_in={retry_in:?})");
                last_disconnect = Some(reason.to_string());
            }
            Ok(RecorderEvent::Stopped { reason, .. }) => {
                eprintln!("room {room_id}: worker stopped by itself: {reason:?}");
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        // Stop as soon as a few real messages have arrived, so a chatty room
        // does not have to run the full window.
        if recorder.messages_recorded() >= 20 {
            break;
        }
    }

    recorder.stop();
    let outcome = recorder.join();
    let xml = std::fs::read_to_string(&outcome.file_path).expect("read finalized capture");
    eprintln!(
        "room {room_id}: connected={connected}, messages={}, attempts={}, stop={:?}, last_error={:?}, file={}",
        outcome.messages_recorded,
        outcome.attempts,
        outcome.stop_reason,
        outcome.last_error,
        outcome.file_path.display()
    );
    eprintln!("first rows:\n{}", xml.lines().take(6).collect::<Vec<_>>().join("\n"));

    assert!(
        connected,
        "never connected to room {room_id} (last_disconnect={last_disconnect:?}); \
         make sure the room is live and the network allows wss:// to broadcastlv.chat.bilibili.com"
    );
    assert_eq!(
        outcome.stop_reason,
        StopReason::Requested,
        "recorder stopped unexpectedly: last_error={:?}, last_disconnect={last_disconnect:?}",
        outcome.last_error
    );
    assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"));
    assert!(xml.contains(&format!(
        "<i recording_start_time_ms=\"{}\">",
        outcome.origin_unix_ms
    )));
    assert!(xml.ends_with("</i>\n"), "capture must be finalized");
    assert_eq!(
        xml.matches("<d p=\"").count() as u64,
        outcome.messages_recorded,
        "capture row count must match the reported message count"
    );
    assert_eq!(
        std::fs::read_dir(directory.path())
            .expect("list capture directory")
            .count(),
        1,
        "one session must produce exactly one capture file"
    );
}
