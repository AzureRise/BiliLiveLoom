use bililiveloom_core::ffmpeg_recorder::{StreamChoice, build_record_args_for_output};
use bililiveloom_core::models::{RecorderOutputFormat, Settings};
use bililiveloom_core::recording::{FailureKind, classify_engine_exit};
use bililiveloom_core::{media, process, tools};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

struct FixtureDir(PathBuf);

impl Drop for FixtureDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn interrupted_hls_segment_is_retried_and_recording_reaches_the_tail() {
    if std::env::var("BLT_E2E").as_deref() != Ok("1") {
        return;
    }
    let tools = tools::resolve(&Settings::default());
    let (Some(ffmpeg), Some(ffprobe)) = (tools.ffmpeg, tools.ffprobe) else {
        eprintln!("HLS reconnect test requires FFmpeg and FFprobe");
        return;
    };
    let dir = FixtureDir(std::env::temp_dir().join(format!("blt-hls-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    let mut generator = Command::new(&ffmpeg);
    generator.current_dir(&dir.0).args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=duration=8:size=160x90:rate=10",
        "-c:v",
        "libx264",
        "-g",
        "10",
        "-sc_threshold",
        "0",
        "-f",
        "hls",
        "-hls_time",
        "1",
        "-hls_list_size",
        "0",
        "-hls_segment_filename",
        "part%d.ts",
        "input.m3u8",
    ]);
    let (result, _, stderr) = process::capture(generator).unwrap();
    assert!(result.success, "{stderr}");

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/input.m3u8", listener.local_addr().unwrap());
    let retried = Arc::new(AtomicUsize::new(0));
    let tail = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let server_retry = retried.clone();
    let server_tail = tail.clone();
    let server_stop = stop.clone();
    let publish_dir = dir.0.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && !server_stop.load(Ordering::Relaxed) {
            let Ok((mut socket, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(&socket);
            let _ = reader.read_line(&mut request);
            let mut header = String::new();
            for _ in 0..64 {
                header.clear();
                if !reader.read_line(&mut header).is_ok_and(|count| count > 0) || header == "\r\n" {
                    break;
                }
            }
            let name = request
                .split_whitespace()
                .nth(1)
                .unwrap_or("")
                .trim_start_matches('/');
            if name != "input.m3u8" && !(0..8).any(|index| name == format!("part{index}.ts")) {
                continue;
            }
            if name == "part3.ts" && server_retry.fetch_add(1, Ordering::Relaxed) == 0 {
                // Disconnect before sending the response, after earlier
                // segments have already been made available.
                continue;
            }
            if name == "part7.ts" {
                server_tail.fetch_add(1, Ordering::Relaxed);
            }
            let bytes = fs::read(publish_dir.join(name)).unwrap_or_default();
            if write!(
                socket,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                bytes.len()
            )
            .is_ok()
            {
                let _ = socket.write_all(&bytes);
            }
        }
    });

    let output = dir.0.join("output.mkv");
    let choice = StreamChoice {
        url,
        protocol: "http_hls".into(),
        format: "ts".into(),
        codec: "avc".into(),
        qn: 0,
    };
    let mut args =
        build_record_args_for_output(&choice, &output, false, RecorderOutputFormat::Mkv, None)
            .unwrap();
    // Force sequential downloads so speculative requests cannot skip the
    // failure or satisfy it before the recorder reads the preceding parts.
    let input = args.iter().position(|arg| arg == "-i").unwrap();
    args.splice(
        input..input,
        [
            "-http_multiple",
            "0",
            "-http_persistent",
            "0",
            "-live_start_index",
            "0",
        ]
        .map(str::to_string),
    );
    let mut recorder = Command::new(&ffmpeg);
    let log = dir.0.join("ffmpeg.log");
    recorder
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap());
    process::hide_console(&mut recorder);
    let mut child = recorder.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(22);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("FFmpeg did not finish after the HLS interruption");
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert!(status.success(), "{status}");
    let stderr = fs::read_to_string(log).unwrap_or_default();
    assert!(
        retried.load(Ordering::Relaxed) >= 2,
        "the interrupted segment was not requested again\n{stderr}"
    );
    assert!(
        tail.load(Ordering::Relaxed) > 0,
        "no request for the final segment\n{stderr}"
    );
    let info = media::probe_media(&ffprobe, &output).unwrap();
    assert!(
        info.duration_seconds.unwrap_or_default() > 7.5,
        "duration {:?}\n{stderr}",
        info.duration_seconds
    );
}

/// Run FFmpeg against a failing live URL and capture its stderr evidence.
fn run_ffmpeg_against(
    ffmpeg: &Path,
    dir: &Path,
    url: &str,
    seconds: u64,
) -> (bool, String) {
    let log = dir.join("ffmpeg-fail.log");
    let output = dir.join("fail-out.flv");
    let mut command = Command::new(ffmpeg);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-rw_timeout",
            "3000000",
            "-i",
            url,
            "-c",
            "copy",
            "-f",
            "flv",
            "-y",
        ])
        .arg(&output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap());
    process::hide_console(&mut command);
    let mut child = command.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let stderr = fs::read_to_string(&log).unwrap_or_default();
    (status.is_some_and(|status| status.success()), stderr)
}

fn ffmpeg_for_evidence_test() -> Option<PathBuf> {
    if std::env::var("BLT_E2E").as_deref() != Ok("1") {
        return None;
    }
    let tools = tools::resolve(&Settings::default());
    if tools.ffmpeg.is_none() {
        eprintln!("live URL failure classification tests require FFmpeg");
    }
    tools.ffmpeg
}

#[test]
fn forbidden_live_url_evidence_is_classified_as_stream_expired() {
    let Some(ffmpeg) = ffmpeg_for_evidence_test() else { return };
    let dir = FixtureDir(std::env::temp_dir().join(format!("blt-403-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    // Answer every request with HTTP 403, like an expired/anti-leech CDN URL.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let server_stop = stop.clone();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && !server_stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    socket.set_nonblocking(false).unwrap();
                    socket.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
                    socket.set_write_timeout(Some(Duration::from_secs(1))).unwrap();
                    let mut reader = BufReader::new(socket.try_clone().unwrap());
                    let mut line = String::new();
                    for _ in 0..64 {
                        line.clear();
                        if !reader.read_line(&mut line).is_ok_and(|n| n > 0) || line == "\r\n" {
                            break;
                        }
                    }
                    let _ = write!(
                        socket,
                        "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
                    );
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    let (success, stderr) = run_ffmpeg_against(
        &ffmpeg,
        &dir.0,
        &format!("http://{addr}/live.flv"),
        20,
    );
    stop.store(true, Ordering::Relaxed);
    server.join().unwrap();
    assert!(!success, "FFmpeg must fail on a 403 live URL\n{stderr}");
    let kind = classify_engine_exit(true, 0, false, "", &stderr);
    assert_eq!(
        kind,
        FailureKind::StreamExpired,
        "403 evidence should be classified as an expired address\n{stderr}"
    );
}

#[test]
fn connection_refused_evidence_is_classified_as_network_failure() {
    let Some(ffmpeg) = ffmpeg_for_evidence_test() else { return };
    let dir = FixtureDir(std::env::temp_dir().join(format!("blt-refused-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&dir.0).unwrap();
    // Bind and immediately drop a local port so the connection is refused.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let (success, stderr) = run_ffmpeg_against(
        &ffmpeg,
        &dir.0,
        &format!("http://{addr}/live.flv"),
        20,
    );
    assert!(!success, "FFmpeg must fail on a refused connection\n{stderr}");
    let kind = classify_engine_exit(true, 0, false, "", &stderr);
    assert_eq!(
        kind,
        FailureKind::Network,
        "connection refused evidence should be a network failure\n{stderr}"
    );
}
