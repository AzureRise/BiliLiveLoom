//! Live proof of the Rust-side in-process engine host.
//!
//! These tests use the built `native/BililiveFlvEngine` artifacts. They are
//! skipped when those artifacts are absent (for example a plain `cargo test`
//! without a .NET build); the native CI job builds the engine and sets
//! `BILILIVELOOM_NATIVE_ENGINE_DIR` / `BILILIVELOOM_NATIVE_RUNTIME_DIR` so the
//! same tests run there. They never launch a child CLI.
#![cfg(windows)]

use bililiveloom_core::native_engine::{self, NativeRecording, RecordingOptions};
use bililiveloom_core::embedded_engine::{
    self, AssetSource, EmbeddedEngine, EngineAssets, EngineLayout, RecordingRequest,
};
use bililiveloom_core::models::RecorderSegmentMode;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .canonicalize()
        .unwrap()
}

fn engine_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("BILILIVELOOM_NATIVE_ENGINE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            workspace_root()
                .join("native")
                .join("BililiveFlvEngine")
                .join("bin")
                .join("Release")
                .join("net10.0")
        });
    dir.join("BililiveFlvEngine.dll").is_file().then_some(dir)
}

fn runtime_root() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("BILILIVELOOM_NATIVE_RUNTIME_DIR") {
        return Some(PathBuf::from(dir));
    }
    let bundled = workspace_root()
        .join("native")
        .join("artifacts")
        .join("runtime-bundle");
    bundled.is_dir().then_some(bundled)
}

fn fixture(name: &str) -> PathBuf {
    workspace_root().join("native").join("fixtures").join(name)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "bililiveloom-native-test-{}-{name}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn embedded_engine_is_loaded_and_repairs_in_process() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let engine = native_engine::load(&dir, runtime_root().as_deref()).unwrap();
    assert_eq!(engine.version(), native_engine::ABI_VERSION);
    assert!(matches!(engine.hosting(), "nativeaot" | "hostfxr"));

    let dir = scratch("repair");
    let output_base = dir.join("fixed");
    let outcome = engine.repair(&fixture("tiny.flv"), &output_base).unwrap();
    assert!(outcome.output_parts >= 1, "repair produced no output");
    assert_eq!(outcome.result.output_paths.len(), outcome.output_parts);
    for path in &outcome.result.output_paths {
        let metadata = std::fs::metadata(path).unwrap();
        assert!(metadata.len() > 0, "repair output is empty: {path}");
    }
    assert!(outcome
        .events
        .iter()
        .any(|event| event.kind == native_engine::EVENT_REPAIR_FINISHED));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Serves the FLV bytes once over a real loopback HTTP connection, then closes
/// the response so the engine sees a normal end-of-stream.
fn serve_once(fixture: PathBuf) -> (u16, mpsc::Receiver<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        loop {
            let read = stream.read(&mut buffer).unwrap_or(0);
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        let data = std::fs::read(&fixture).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&data);
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Both);
        let _ = done.send(());
    });
    (port, finished)
}

#[test]
fn embedded_engine_records_http_flv_in_process_and_releases_safely() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let engine = native_engine::load(&dir, runtime_root().as_deref()).unwrap();
    let scratch = scratch("record");
    let (port, finished) = serve_once(fixture("sample20s.flv"));
    let output_base = scratch.join("capture");
    let options = RecordingOptions {
        url: format!("http://127.0.0.1:{port}/live.flv"),
        output_base_path: output_base.to_string_lossy().into_owned(),
        connect_timeout_ms: 5_000,
        timeout_watchdog_ms: 5_000,
        ..RecordingOptions::default()
    };
    let session = engine.start(&options).unwrap();
    assert_ne!(session.handle(), 0);

    // The engine's completion is the source of truth. Wait with a bounded
    // budget so a regression cannot hang the suite forever.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let status = session.wait(500);
        if status == native_engine::NativeStatus::Ok {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "embedded engine did not complete: {status}"
        );
    }
    // Allow the one-shot server to finish its bookkeeping.
    let _ = finished.recv_timeout(Duration::from_secs(2));

    let mut events = Vec::new();
    while let Some(event) = session.try_recv() {
        events.push(event);
    }
    let kinds: Vec<i32> = events.iter().map(|event| event.kind).collect();
    for expected in [
        native_engine::EVENT_PART_OPENED,
        native_engine::EVENT_PART_CLOSED,
        native_engine::EVENT_SESSION_ENDED,
    ] {
        assert!(
            kinds.contains(&expected),
            "missing event type {expected} (got {:?})",
            kinds
        );
    }
    let closed = events
        .iter()
        .find(|event| event.kind == native_engine::EVENT_PART_CLOSED)
        .unwrap();
    let path = closed.path().unwrap();
    let metadata = std::fs::metadata(path).unwrap();
    assert!(metadata.len() > 0, "recorded part is empty: {path}");
    assert_eq!(closed.has_media(), Some(true));
    // Stop/cut are no-ops after completion and must not emit new events.
    assert_eq!(session.stop(), native_engine::NativeStatus::Ok);
    assert_eq!(session.cut(), native_engine::NativeStatus::Ok);
    assert!(session.try_recv().is_none(), "event emitted after completion");

    session.shutdown(Duration::from_secs(5)).unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn embedded_engine_worker_pumps_events_and_stops_on_request() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let engine = native_engine::load(&dir, runtime_root().as_deref()).unwrap();
    let scratch = scratch("worker");
    // Hold the HTTP response open after sending the fixture so the engine is
    // still recording when the worker asks it to stop.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fixture_path = fixture("sample20s.flv");
    let (release_server, wait_release) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request);
        let data = std::fs::read(&fixture_path).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&data);
        let _ = stream.flush();
        // Keep the socket open until the test asks the worker to stop.
        let _ = wait_release.recv_timeout(Duration::from_secs(20));
        drop(stream);
    });
    let output_base = scratch.join("live.flv");
    let (event_tx, event_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let handle = NativeRecording::spawn(
        engine,
        RecordingOptions {
            url: format!("http://127.0.0.1:{port}/live.flv"),
            output_base_path: output_base.to_string_lossy().into_owned(),
            connect_timeout_ms: 5_000,
            timeout_watchdog_ms: 5_000,
            ..RecordingOptions::default()
        },
        move |event| {
            let _ = event_tx.send(event);
        },
        move || {
            let _ = finished_tx.send(());
        },
    )
    .unwrap();

    // Wait until at least one part has opened, then stop. This exercises the
    // real callback -> worker command -> engine cancellation path.
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    let mut saw_part = false;
    let mut events = Vec::new();
    while std::time::Instant::now() < deadline {
        while let Ok(event) = event_rx.try_recv() {
            if event.kind == native_engine::EVENT_PART_OPENED {
                saw_part = true;
            }
            events.push(event);
        }
        if saw_part {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(saw_part, "no part opened before stop");
    handle.stop();
    finished_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("worker did not finish after stop");
    // Drain any events that raced the finish notification.
    while let Ok(event) = event_rx.try_recv() {
        events.push(event);
    }
    let _error = handle.join();
    drop(release_server);
    server.join().unwrap();
    // A stop is not an error: the stopped state must be delivered and the
    // engine must not report a fatal engine-start error.
    assert!(
        events.iter().any(|event| {
            event.kind == native_engine::EVENT_STATE_CHANGED && event.state() == Some("stopped")
        }),
        "stopped state was not delivered"
    );
    assert!(
        !events.iter().any(|event| {
            event.kind == native_engine::EVENT_ERROR
                && event.state() == Some("engine-start-failed")
        }),
        "intentional stop was reported as a failed start"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn embedded_engine_manual_cut_closes_a_part_and_opens_the_next() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let engine = native_engine::load(&dir, runtime_root().as_deref()).unwrap();
    let scratch = scratch("cut");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fixture_path = fixture("sample20s.flv");
    let (release_server, wait_release) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request);
        let data = std::fs::read(&fixture_path).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(head.as_bytes());
        // Stream slowly enough that the session is still receiving media when
        // the test asks for a manual cut.
        for chunk in data.chunks(2048) {
            if stream.write_all(chunk).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let _ = stream.flush();
        let _ = wait_release.recv_timeout(Duration::from_secs(20));
        drop(stream);
    });
    let output_base = scratch.join("live.flv");
    let (event_tx, event_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let handle = NativeRecording::spawn(
        engine,
        RecordingOptions {
            url: format!("http://127.0.0.1:{port}/live.flv"),
            output_base_path: output_base.to_string_lossy().into_owned(),
            connect_timeout_ms: 5_000,
            timeout_watchdog_ms: 5_000,
            ..RecordingOptions::default()
        },
        move |event| {
            let _ = event_tx.send(event);
        },
        move || {
            let _ = finished_tx.send(());
        },
    )
    .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let mut events = Vec::new();
    let mut saw_part = false;
    while std::time::Instant::now() < deadline {
        if let Ok(event) = event_rx.recv_timeout(Duration::from_millis(50)) {
            if event.kind == native_engine::EVENT_PART_OPENED {
                saw_part = true;
                events.push(event);
                break;
            }
            events.push(event);
        }
        if handle.is_finished() {
            break;
        }
    }
    assert!(saw_part, "no part opened before manual cut");

    handle.cut();
    let mut saw_closed_after_cut = false;
    let mut saw_new_open_after_cut = false;
    while std::time::Instant::now() < deadline {
        if let Ok(event) = event_rx.recv_timeout(Duration::from_millis(50)) {
            if event.kind == native_engine::EVENT_PART_CLOSED {
                saw_closed_after_cut = true;
            }
            if saw_closed_after_cut && event.kind == native_engine::EVENT_PART_OPENED {
                saw_new_open_after_cut = true;
                events.push(event);
                break;
            }
            events.push(event);
        }
        if handle.is_finished() {
            break;
        }
    }
    assert!(saw_closed_after_cut, "manual cut did not close the current part");
    assert!(saw_new_open_after_cut, "manual cut did not open a new part");
    handle.stop();
    finished_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("worker did not finish after stop");
    while let Ok(event) = event_rx.try_recv() {
        events.push(event);
    }
    let _error = handle.join();
    drop(release_server);
    server.join().unwrap();

    let mut closed_media: Vec<String> = events
        .iter()
        .filter(|event| {
            event.kind == native_engine::EVENT_PART_CLOSED && event.has_media() == Some(true)
        })
        .filter_map(|event| event.path().map(str::to_string))
        .collect();
    closed_media.sort();
    closed_media.dedup();
    assert!(
        closed_media.len() >= 2,
        "cut plus final stop must yield at least two distinct media parts: {closed_media:?}"
    );
    assert!(
        closed_media
            .iter()
            .all(|path| path.contains("_PART") && path.ends_with(".flv")),
        "part paths must stay in engine final naming: {closed_media:?}"
    );
    assert!(!events.iter().any(|event| event.is_fatal_error()));
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn worker_callback_panic_is_contained_and_still_completes() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let engine = native_engine::load(&dir, runtime_root().as_deref()).unwrap();
    let scratch = scratch("panic");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let fixture_path = fixture("sample20s.flv");
    let (release_server, wait_release) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request);
        let data = std::fs::read(&fixture_path).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&data);
        let _ = stream.flush();
        let _ = wait_release.recv_timeout(Duration::from_secs(20));
    });
    let (finished_tx, finished_rx) = mpsc::channel();
    let handle = NativeRecording::spawn(
        engine,
        RecordingOptions {
            url: format!("http://127.0.0.1:{port}/live.flv"),
            output_base_path: scratch.join("panic").to_string_lossy().into_owned(),
            connect_timeout_ms: 5_000,
            timeout_watchdog_ms: 5_000,
            ..RecordingOptions::default()
        },
        move |event| {
            if event.kind == native_engine::EVENT_PART_OPENED {
                panic!("test callback panic");
            }
        },
        move || {
            let _ = finished_tx.send(());
        },
    )
    .unwrap();
    finished_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("callback panic stranded worker completion");
    let error = handle.join().expect("panic must be reported");
    assert!(error.contains("panic"), "unexpected worker error: {error}");
    drop(release_server);
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn product_embedded_adapter_records_and_finalizes_parts() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let hostfxr = dir.join("BililiveFlvEngine.runtimeconfig.json").is_file();
    let assets = EngineAssets {
        engine_dir: dir,
        runtime_root: if hostfxr { runtime_root() } else { None },
        layout: if hostfxr {
            EngineLayout::HostFxr
        } else {
            EngineLayout::NativeAot
        },
        source: AssetSource::Environment,
    };
    let engine = EmbeddedEngine::load(&assets).unwrap();
    let scratch = scratch("adapter");
    let (port, _finished) = serve_once(fixture("sample20s.flv"));
    let output = scratch.join("capture.flv");
    let request = RecordingRequest {
        url: format!("http://127.0.0.1:{port}/live.flv"),
        output_path: output.clone(),
        cookie: None,
        headers: Vec::new(),
        segment_mode: RecorderSegmentMode::Off,
        segment_minutes: None,
        segment_size_mb: None,
        only_audio: false,
        split_on_script_tag: false,
        disable_split_on_h264_annex_b: false,
        use_system_proxy: false,
        proxy: None,
        timeout_watchdog_ms: Some(5_000),
        connect_timeout_ms: Some(5_000),
    };
    let (recorder, report) = engine.start(&request).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !recorder.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "embedded product adapter did not complete"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let snapshot = report.snapshot();
    assert!(snapshot.started(), "native report never reported recording/started");
    assert_eq!(snapshot.state, "stopped");
    assert_eq!(snapshot.end_reason.as_deref(), Some("upstream-ended"));
    assert!(snapshot.fatal_error.is_none(), "{:?}", snapshot.fatal_error);
    assert!(
        snapshot
            .closed_parts
            .iter()
            .any(|part| part.has_media == Some(true)),
        "native report did not include a media part: {:?}",
        snapshot.closed_parts
    );
    let worker_error = recorder
        .join_within(Duration::from_secs(5))
        .expect("worker did not join");
    assert!(worker_error.is_none(), "{worker_error:?}");

    let collected = embedded_engine::collect_valid_parts(&output, &snapshot.closed_parts);
    assert!(!collected.valid.is_empty(), "no valid native part collected");
    assert!(collected.warnings.is_empty(), "{:?}", collected.warnings);
    let first = &collected.valid[0].path;
    assert!(first.exists());
    assert_ne!(first, &output, "part names are final and must not be renamed to the base");
    assert!(embedded_engine::part_index(&output, first).is_some());
    assert!(!output.exists(), "the base name is not a recording file");
    assert!(std::fs::metadata(first).unwrap().len() > 0);
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn stop_while_waiting_for_headers_is_not_a_fatal_error() {
    let Some(dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let engine = native_engine::load(&dir, runtime_root().as_deref()).unwrap();
    let scratch = scratch("connect-stop");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (release_server, wait_release) = mpsc::channel::<()>();
    let (request_seen, request_seen_rx) = mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 2048];
        let _ = stream.read(&mut request);
        let _ = request_seen.send(());
        // Deliberately send no response headers: the engine is blocked in the
        // connect/response-header phase when the test requests stop.
        let _ = wait_release.recv_timeout(Duration::from_secs(20));
        drop(stream);
    });
    let (events_tx, events_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let handle = NativeRecording::spawn(
        engine,
        RecordingOptions {
            url: format!("http://127.0.0.1:{port}/live.flv"),
            output_base_path: scratch.join("connect").to_string_lossy().into_owned(),
            connect_timeout_ms: 10_000,
            timeout_watchdog_ms: 10_000,
            ..RecordingOptions::default()
        },
        move |event| {
            let _ = events_tx.send(event);
        },
        move || {
            let _ = finished_tx.send(());
        },
    )
    .unwrap();
    request_seen_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("engine never started the HTTP request");
    handle.stop();
    finished_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("stop during connect did not cancel the recording promptly");
    let error = handle.join();
    assert!(error.is_none(), "intentional stop reported an error: {error:?}");
    drop(release_server);
    server.join().unwrap();

    let mut events = Vec::new();
    while let Ok(event) = events_rx.try_recv() {
        events.push(event);
    }
    assert!(
        !events.iter().any(|event| event.is_fatal_error()),
        "intentional stop emitted a fatal error"
    );
    assert!(
        events.iter().any(|event| {
            event.kind == native_engine::EVENT_STATE_CHANGED && event.state() == Some("stopped")
        }),
        "no final stopped event"
    );
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn product_repair_task_uses_embedded_engine_and_publishes_flv() {
    let Some(_dir) = engine_dir() else {
        eprintln!("skipped: native engine artifacts not built");
        return;
    };
    let data_dir = scratch("repair-task");
    let settings = bililiveloom_core::models::Settings::for_dir(&data_dir);
    if bililiveloom_core::embedded_engine::resolve(&settings).is_err() {
        eprintln!("skipped: development engine assets are not resolvable from this test process");
        let _ = std::fs::remove_dir_all(&data_dir);
        return;
    }
    let mut settings = settings;
    settings.auto_start_webhook = false;
    bililiveloom_core::fsutil::write_json(&data_dir.join("settings.json"), &settings).unwrap();
    let backend = bililiveloom_core::Backend::open(&data_dir).unwrap();
    let output = data_dir.join("repaired.flv");
    let task = backend
        .add_task(bililiveloom_core::models::TaskSpec::Repair(
            bililiveloom_core::models::RepairSpec {
                input: fixture("sample20s.flv").to_string_lossy().into_owned(),
                output: output.to_string_lossy().into_owned(),
                overwrite: false,
                engine: bililiveloom_core::models::RepairEngine::Bililive,
            },
        ))
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let finished = loop {
        let snapshot = backend.snapshot();
        if let Some(current) = snapshot.tasks.iter().find(|entry| entry.id == task.id) {
            if current.status.is_terminal() {
                break current.clone();
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "repair task did not finish"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(
        finished.status,
        bililiveloom_core::models::TaskStatus::Succeeded,
        "repair failed: {:?}\n{}",
        finished.error,
        finished.logs.join("\n")
    );
    assert!(output.is_file());
    let bytes = std::fs::read(&output).unwrap();
    assert!(bytes.len() > 3);
    assert_eq!(&bytes[..3], b"FLV");
    assert!(finished.outputs.iter().any(|path| path.ends_with("repaired.flv")));
    backend.shutdown();
    let _ = std::fs::remove_dir_all(&data_dir);
}
