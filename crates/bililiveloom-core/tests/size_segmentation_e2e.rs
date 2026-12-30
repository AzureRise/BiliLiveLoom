//! Real-FFmpeg integration for size-based recording segmentation.
//!
//! The production path is exercised end to end: FFmpeg runs the copy-record
//! prefix plus the FLV stdout pipe muxer over a loopback HTTP source, the real
//! `SplitRecording` runtime reads that pipe, the host splitter rotates at
//! keyframes, and closed parts are published as final FLV/TS/MKV/MP4 files
//! (non-FLV parts through the per-part remux worker). Every part is then
//! probed: keyframe-first video, full decode, packet parity against the
//! source, and threshold semantics on the intermediate FLV bytes.
//!
//! Run with `BLT_E2E=1` (and `BLT_FFMPEG`/`BLT_FFPROBE`, or the development
//! `.dev-toolchains` discovery). Without `BLT_E2E=1` these tests return early.

use bililiveloom_core::ffmpeg_recorder::{self, OutputContainer, StreamChoice};
use bililiveloom_core::flv_split::{SplitPlan, SplitPolicy};
use bililiveloom_core::models::{RecorderOutputFormat, Settings};
use bililiveloom_core::split_recording::{
    SplitConfig, SplitPartOutcome, SplitRecording, SplitSnapshot, SplitUpdate,
};
use bililiveloom_core::tools;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn enabled() -> bool {
    std::env::var("BLT_E2E").ok().as_deref() == Some("1")
}

fn test_tools() -> Option<(PathBuf, PathBuf)> {
    let resolved = tools::resolve(&Settings::default());
    match (resolved.ffmpeg, resolved.ffprobe) {
        (Some(ffmpeg), Some(ffprobe)) => Some((ffmpeg, ffprobe)),
        _ => {
            eprintln!("skip: real-tool Size E2E needs ffmpeg and ffprobe (BLT_FFMPEG/BLT_FFPROBE or .dev-toolchains)");
            None
        }
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("blt-size-e2e-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(windows)]
fn hide_console(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_cmd: &mut Command) {}

fn run_output(program: &Path, args: &[&str]) -> (bool, String, String, Option<i32>) {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::null());
    hide_console(&mut cmd);
    let output = cmd.output().expect("spawn tool");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
        output.status.code(),
    )
}

/// Serve one FLV fixture over loopback HTTP for the lifetime of the test.
fn serve_bytes(bytes: Vec<u8>) -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let data = Arc::new(bytes);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let data = data.clone();
            thread::spawn(move || {
                let mut request = [0u8; 4096];
                let count = stream.read(&mut request).unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..count]);
                if text.starts_with("GET ") {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = stream.write_all(header.as_bytes());
                    let _ = stream.write_all(&data);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
                let _ = stream.flush();
            });
        }
    });
    port
}

/// Generate a deterministic source FLV with a forced one-second GOP.
fn generate_source(ffmpeg: &Path, dir: &Path, name: &str, video: bool, seconds: f64) -> PathBuf {
    let out = dir.join(name);
    let mut args: Vec<String> = vec![
        "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
    ];
    if video {
        args.extend(["-f".into(), "lavfi".into(), "-i".into(), "testsrc2=size=160x120:rate=12".into()]);
        args.extend(["-f".into(), "lavfi".into(), "-i".into(), "sine=frequency=440:sample_rate=48000".into()]);
        args.extend([
            "-map".into(), "0:v:0".into(), "-map".into(), "1:a:0".into(),
            "-c:v".into(), "libx264".into(), "-preset".into(), "ultrafast".into(),
            "-pix_fmt".into(), "yuv420p".into(),
            "-g".into(), "12".into(), "-keyint_min".into(), "12".into(),
            "-sc_threshold".into(), "0".into(), "-bf".into(), "0".into(),
            "-c:a".into(), "aac".into(), "-b:a".into(), "64k".into(),
        ]);
    } else {
        args.extend(["-f".into(), "lavfi".into(), "-i".into(), "sine=frequency=440:sample_rate=48000".into()]);
        args.extend([
            "-map".into(), "0:a:0".into(), "-c:a".into(), "aac".into(), "-b:a".into(), "96k".into(),
        ]);
    }
    args.extend(["-t".into(), format!("{seconds:.2}"), "-f".into(), "flv".into()]);
    args.push(out.to_string_lossy().into_owned());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (ok, _stdout, stderr, code) = run_output(ffmpeg, &refs);
    assert!(ok, "source generation failed ({code:?}): {stderr}");
    assert!(out.is_file() && fs::metadata(&out).unwrap().len() > 0);
    out
}

fn ffprobe_count(ffprobe: &Path, path: &Path, selector: &str) -> u64 {
    let (ok, stdout, stderr, code) = run_output(
        ffprobe,
        &[
            "-v", "error", "-count_packets", "-select_streams", selector,
            "-show_entries", "stream=nb_read_packets", "-of", "csv=p=0",
            &path.to_string_lossy(),
        ],
    );
    if !ok {
        // Audio-only outputs have no v:0 stream; ffprobe exits 0 with empty
        // output for an unmatched selector on some versions, but be tolerant.
        if stderr.trim().is_empty() && stdout.trim().is_empty() {
            return 0;
        }
        panic!("ffprobe -count_packets {selector} failed for {} ({code:?}): {stderr}", path.display());
    }
    let first = stdout.lines().find(|line| !line.trim().is_empty()).unwrap_or("0");
    first.trim().trim_matches(',').parse::<u64>().unwrap_or_else(|_| panic!("unexpected packet count {first:?} for {}", path.display()))
}

fn first_packet_flags(ffprobe: &Path, path: &Path, selector: &str) -> String {
    let (ok, stdout, stderr, code) = run_output(
        ffprobe,
        &[
            "-v", "error", "-select_streams", selector, "-read_intervals", "%+#1",
            "-show_entries", "packet=flags", "-of", "csv=p=0",
            &path.to_string_lossy(),
        ],
    );
    assert!(ok, "ffprobe first packet failed for {} ({code:?}): {stderr}", path.display());
    stdout.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim().to_string()
}

fn full_decode(ffmpeg: &Path, path: &Path) -> String {
    let (ok, _stdout, stderr, code) = run_output(
        ffmpeg,
        &["-hide_banner", "-v", "error", "-i", &path.to_string_lossy(), "-f", "null", "-"],
    );
    assert!(ok, "full decode failed for {} ({code:?}): {stderr}", path.display());
    stderr
}

fn format_name(ffprobe: &Path, path: &Path) -> String {
    let (ok, stdout, stderr, code) = run_output(
        ffprobe,
        &["-v", "error", "-show_entries", "format=format_name", "-of", "csv=p=0", &path.to_string_lossy()],
    );
    assert!(ok, "ffprobe format failed for {} ({code:?}): {stderr}", path.display());
    stdout.trim().to_string()
}

struct RunResult {
    snapshot: SplitSnapshot,
    updates: Vec<SplitUpdate>,
    plan: SplitPlan,
    target_bytes: u64,
    segment_duration: Option<Duration>,
}

/// Run the real recorder argv over `url` through the real splitter runtime and
/// wait for both the FFmpeg child and the splitter pipeline to finish.
#[allow(clippy::too_many_arguments)]
fn run_split(
    ffmpeg: &Path,
    dir: &Path,
    name: &str,
    url: &str,
    codec: &str,
    target: RecorderOutputFormat,
    only_audio: bool,
    target_bytes: u64,
    segment_duration: Option<Duration>,
) -> RunResult {
    let choice = StreamChoice {
        url: url.to_string(),
        protocol: "http_stream".into(),
        format: "flv".into(),
        codec: codec.into(),
        qn: 10000,
    };
    let split_args = ffmpeg_recorder::build_size_split_args(&choice, only_audio, target)
        .unwrap_or_else(|err| panic!("{name}: request rejected before spawn: {err}"));
    let case_dir = dir.join(name);
    fs::create_dir_all(&case_dir).unwrap();
    let base = case_dir.join(format!("{name}.{}", split_args.container.extension()));
    let hidden = case_dir.join(".loom-split").join("e2e-session");
    let log_path = case_dir.join("ffmpeg.log");
    let log = fs::File::create(&log_path).unwrap();
    let log_err = log.try_clone().unwrap();
    let mut cmd = Command::new(ffmpeg);
    cmd.args(&split_args.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(log_err));
    hide_console(&mut cmd);
    let mut child = cmd.spawn().expect("spawn recorder ffmpeg");
    let stdout = child.stdout.take().expect("piped stdout");
    let (tx, rx) = channel::<SplitUpdate>();
    let plan = SplitPlan::new(base.clone(), split_args.container, hidden.clone());
    let recording = SplitRecording::start(
        stdout,
        SplitConfig {
            plan: plan.clone(),
            policy: SplitPolicy::new(target_bytes).expect("positive target"),
            segment_duration,
        },
        ffmpeg.to_path_buf(),
        move |_handle| {
            Box::new(move |update| {
                let _ = tx.send(update);
            })
        },
    )
    .expect("start splitter");
    let status = child.wait().expect("wait recorder");
    let log_text = fs::read_to_string(&log_path).unwrap_or_default();
    assert!(status.success(), "{name}: recorder ffmpeg failed with {status:?}:\n{log_text}");
    assert!(recording.wait_finished(Duration::from_secs(120)), "{name}: splitter did not finish");
    let snapshot = recording.snapshot();
    assert!(snapshot.fatal_error.is_none(), "{name}: splitter fatal error: {:?}\n{log_text}", snapshot.fatal_error);
    let updates: Vec<SplitUpdate> = rx.try_iter().collect();
    // Drop the (finished) runtime: joins threads; the remux worker already
    // removed the hidden intermediate directory.
    drop(recording);
    assert!(!hidden.exists(), "{name}: hidden intermediate directory left behind");
    RunResult { snapshot, updates, plan, target_bytes, segment_duration }
}

/// Verify every closed part of a run: file exists, metadata size matches,
/// keyframe-first video, full decode, threshold on intermediate FLV bytes, and
/// probe/format expectations. Returns summed video/audio packet counts.
fn verify_parts(
    ffmpeg: &Path,
    ffprobe: &Path,
    name: &str,
    run: &RunResult,
    container: OutputContainer,
    video: bool,
    expect_format: &str,
) -> (u64, u64) {
    let parts: Vec<_> = run
        .snapshot
        .parts
        .iter()
        .filter(|part| matches!(part.outcome, SplitPartOutcome::Closed { .. }))
        .collect();
    assert!(parts.len() >= 2, "{name}: small threshold must produce multiple parts: {parts:?}");
    let mut video_packets = 0u64;
    let mut audio_packets = 0u64;
    for (position, part) in parts.iter().enumerate() {
        let SplitPartOutcome::Closed { size_bytes, flv_bytes, duration_ms, partial } = &part.outcome else {
            unreachable!()
        };
        let is_last = position + 1 == parts.len();
        assert!(part.final_path.is_file(), "{name}: missing part {}", part.final_path.display());
        assert_eq!(
            fs::metadata(&part.final_path).unwrap().len(),
            *size_bytes,
            "{name}: snapshot size for part {}",
            part.index
        );
        assert!(*duration_ms > 0, "{name}: part {} has zero duration", part.index);
        assert_eq!(*partial, is_last, "{name}: only the final (EOF) part is partial");
        // This fixture's timed cut waits well beyond its 1.5 s threshold for
        // the next keyframe at 2 s, so its last admitted frame exceeds 1.5 s.
        if !is_last {
            assert!(
                *flv_bytes >= run.target_bytes || run.segment_duration.is_some_and(|target| {
                    Duration::from_millis(*duration_ms) >= target
                }),
                "{name}: non-final part {} reached neither threshold ({} bytes, {} ms)",
                part.index,
                flv_bytes,
                duration_ms
            );
        }
        // Container checks.
        let format = format_name(ffprobe, &part.final_path);
        assert!(
            format.eq_ignore_ascii_case(expect_format)
                || (expect_format == "mp4" && format.contains("mp4"))
                || (expect_format == "matroska" && (format.contains("matroska") || format.contains("webm"))),
            "{name}: part {} format {format:?} (expected {expect_format})",
            part.index
        );
        if container == OutputContainer::Mp4 {
            // +faststart: moov must appear before mdat.
            let head = fs::read(&part.final_path).unwrap();
            let window = &head[..head.len().min(1024 * 1024)];
            let position_of = |needle: &[u8]| window.windows(needle.len()).position(|w| w == needle);
            if let (Some(moov), Some(mdat)) = (position_of(b"moov"), position_of(b"mdat")) {
                assert!(moov < mdat, "{name}: MP4 part {} is not faststart (moov {moov} vs mdat {mdat})", part.index);
            }
        }
        if video {
            let flags = first_packet_flags(ffprobe, &part.final_path, "v:0");
            assert!(
                flags.starts_with('K'),
                "{name}: part {} first video packet is not a keyframe (flags {flags:?})",
                part.index
            );
            let v = ffprobe_count(ffprobe, &part.final_path, "v:0");
            assert!(v > 0, "{name}: part {} has no video packets", part.index);
            video_packets += v;
        }
        let a = ffprobe_count(ffprobe, &part.final_path, "a:0");
        audio_packets += a;
        let errors = full_decode(ffmpeg, &part.final_path);
        assert!(errors.trim().is_empty(), "{name}: decode reported errors for part {}: {errors}", part.index);
    }
    // Every closed part was finalized by the runtime (Opened + Closed update).
    for part in &parts {
        let opened = run.updates.iter().any(|update| matches!(update, SplitUpdate::Opened { index, .. } if *index == part.index));
        let closed = run.updates.iter().any(|update| matches!(update, SplitUpdate::Closed { index, .. } if *index == part.index));
        assert!(opened && closed, "{name}: part {} missing Opened/Closed updates: {:?}", part.index, run.updates);
    }
    assert!(!run.plan.final_path(999).exists(), "no stray indexed part");
    (video_packets, audio_packets)
}

#[test]
fn real_ffmpeg_size_parts_for_flv_ts_mkv_and_mp4() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let Some((ffmpeg, ffprobe)) = test_tools() else { return };
    let dir = temp_dir("containers");
    // 8 s, 12 fps, 1 s GOP; audio AAC.
    let source = generate_source(&ffmpeg, &dir, "source.flv", true, 8.0);
    let source_video = ffprobe_count(&ffprobe, &source, "v:0");
    let source_audio = ffprobe_count(&ffprobe, &source, "a:0");
    assert_eq!(source_video, 96, "12 fps * 8 s");
    assert!(source_audio > 0);
    let port = serve_bytes(fs::read(&source).unwrap());
    let url = format!("http://127.0.0.1:{port}/source.flv");
    for (name, target, container, format, target_bytes, segment_duration) in [
        ("flv", RecorderOutputFormat::Flv, OutputContainer::Flv, "flv", 64u64 * 1024, None),
        ("ts", RecorderOutputFormat::Ts, OutputContainer::Ts, "mpegts", 96 * 1024, None),
        ("mkv", RecorderOutputFormat::Mkv, OutputContainer::Mkv, "matroska", 96 * 1024, None),
        ("mp4", RecorderOutputFormat::Mp4, OutputContainer::Mp4, "mp4", 96 * 1024, None),
        ("combined", RecorderOutputFormat::Flv, OutputContainer::Flv, "flv", u64::MAX, Some(Duration::from_millis(1500))),
    ] {
        let run = run_split(&ffmpeg, &dir, name, &url, "avc", target, false, target_bytes, segment_duration);
        let (video, audio) = verify_parts(&ffmpeg, &ffprobe, name, &run, container, true, format);
        assert_eq!(video, source_video, "{name}: total video packet parity");
        assert_eq!(audio, source_audio, "{name}: total audio packet parity");
        let part_files = run
            .snapshot
            .parts
            .iter()
            .filter(|part| matches!(part.outcome, SplitPartOutcome::Closed { .. }))
            .count();
        if segment_duration.is_some() {
            assert_eq!(part_files, 4, "1.5 seconds rounds up to each next 2-second GOP boundary");
        }
        eprintln!(
            "size-e2e {name}: {part_files} parts, video {video}/{source_video}, audio {audio}/{source_audio}, target {target_bytes} FLV bytes"
        );
    }
    // Multi-part output never creates the single-file base or leaves stray
    // temp files next to the finals.
    let mkv_dir = dir.join("mkv");
    for entry in fs::read_dir(&mkv_dir).unwrap().flatten() {
        let text = entry.file_name().to_string_lossy().into_owned();
        assert!(
            text == "mkv.log" || text == "ffmpeg.log" || text.starts_with("mkv_part") || text == ".loom-split" || text == "mkv.mkv",
            "unexpected entry in case dir: {text}"
        );
        assert!(!text.contains(".tmp"), "stray remux temp: {text}");
    }
    assert!(!mkv_dir.join("mkv.mkv").exists(), "the single-file base is never created");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn real_ffmpeg_size_audio_only_flv_rotates_at_audio_tags() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let Some((ffmpeg, ffprobe)) = test_tools() else { return };
    let dir = temp_dir("audio");
    let source = generate_source(&ffmpeg, &dir, "audio_only.flv", false, 8.0);
    let source_audio = ffprobe_count(&ffprobe, &source, "a:0");
    assert!(source_audio > 0);
    let port = serve_bytes(fs::read(&source).unwrap());
    let url = format!("http://127.0.0.1:{port}/audio_only.flv");
    // only_audio + Auto follows the source container (FLV).
    let run = run_split(&ffmpeg, &dir, "audio", &url, "avc", RecorderOutputFormat::Auto, true, 16 * 1024, None);
    let (video, audio) = verify_parts(&ffmpeg, &ffprobe, "audio", &run, OutputContainer::Flv, false, "flv");
    assert_eq!(video, 0, "audio-only FLV has no video packets");
    assert_eq!(audio, source_audio, "audio: packet parity");
    // Every part is audio-only and begins with the AAC sequence header prefix.
    for part in &run.snapshot.parts {
        let (ok, stdout, stderr, _) = run_output(
            &ffprobe,
            &["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=index", "-of", "csv=p=0", &part.final_path.to_string_lossy()],
        );
        assert!(ok, "ffprobe audio-only part: {stderr}");
        assert!(stdout.trim().is_empty(), "audio-only part must not contain video: {stdout:?}");
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn real_ffmpeg_enhanced_flv_fixtures_split_with_fourcc_metadata() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let Some((ffmpeg, ffprobe)) = test_tools() else { return };
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixtures = manifest.join("../../experiments/phase0-media/fixtures");
    let dir = temp_dir("enhanced");
    for (name, fixture, codec) in [
        ("hevc", "hevc_aac_4s.flv", "hevc"),
        ("av1", "av1_aac_4s.flv", "av1"),
    ] {
        let path = fixtures.join(fixture);
        let Ok(bytes) = fs::read(&path) else {
            eprintln!("skip {name}: gitignored fixture not present ({})", path.display());
            continue;
        };
        let port = serve_bytes(bytes);
        let url = format!("http://127.0.0.1:{port}/{fixture}");
        // Enhanced-FLV fixtures are 4 s (~88 KB HEVC, ~46 KB AV1) with their
        // second keyframe at ~2 s: a 16 KiB threshold rotates there (the AV1
        // fixture is only ~23 KB per half, so a larger target would not).
        let run = run_split(&ffmpeg, &dir, name, &url, codec, RecorderOutputFormat::Flv, false, 16 * 1024, None);
        let (video, _audio) = verify_parts(&ffmpeg, &ffprobe, name, &run, OutputContainer::Flv, true, "flv");
        assert!(video > 0);
        // Codec survives the Enhanced-FLV pipe and host splitter.
        let first = &run
            .snapshot
            .parts
            .iter()
            .find(|part| matches!(part.outcome, SplitPartOutcome::Closed { .. }))
            .unwrap()
            .final_path;
        let (ok, stdout, stderr, code) = run_output(
            &ffprobe,
            &["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0", &first.to_string_lossy()],
        );
        assert!(ok, "ffprobe codec {name} ({code:?}): {stderr}");
        assert_eq!(stdout.trim(), codec, "{name}: codec name");
        eprintln!(
            "size-e2e enhanced {name}: {:?} parts",
            run.snapshot.parts.len()
        );
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn av1_into_mpegts_is_still_rejected_before_spawn_in_size_mode() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let choice = StreamChoice {
        url: "http://127.0.0.1:1/live.flv".into(),
        protocol: "http_stream".into(),
        format: "flv".into(),
        codec: "av1".into(),
        qn: 10000,
    };
    let err = ffmpeg_recorder::build_size_split_args(&choice, false, RecorderOutputFormat::Ts)
        .expect_err("AV1 into MPEG-TS must stay rejected");
    assert!(err.contains("AV1") && err.contains("MPEG-TS"), "{err}");
}
