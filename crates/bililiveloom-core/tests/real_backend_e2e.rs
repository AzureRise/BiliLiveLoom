//! Opt-in real-network end-to-end test of the recording backend.
//!
//! One live public Bilibili room is recorded with the session-bound anonymous
//! danmaku capture enabled, driven only through the public `Backend` API (the
//! same calls the desktop worker makes). The recording engine is selected with
//! `BLT_REAL_BACKEND_ENGINE=ffmpeg|mesio|embedded` (default `ffmpeg`):
//! FFmpeg, the mesio CLI (FLV live streams), or the embedded BililiveRecorder
//! FLV engine loaded in-process.
//!
//! * `start_recorder` + `add_room(<live>, auto)` starts the supervisor chain;
//! * the room is recorded for a few tens of seconds, then stopped manually;
//! * the unified recording store must hold one ended session, one completed
//!   attempt of the requested engine (`engine`/`requested_engine` equal to it,
//!   no `fallback_reason`, and no FFmpeg fallback attempt for the non-FFmpeg
//!   engines), Closed video row(s), a Stopped danmaku session with accepted
//!   rows, and a Sealed binding whose XML sidecar is next to the video;
//! * the produced XML must be well-formed at the root (`<i ...>` ... `</i>`),
//!   carry `room_id`/`session_id`, and the sealed binding's row count must match
//!   the `<d p="...">` rows in the file;
//! * the recorded video is probed with FFprobe (duration and a video codec);
//! * when DanmakuFactory is available it converts the XML to ASS
//!   (`--ignore-warnings --force`) and the ASS must contain dialogue events.
//!
//! Run with:
//! `$env:BLT_E2E_NETWORK='1'`
//! `$env:BLT_REAL_BACKEND_ENGINE='ffmpeg' | 'mesio' | 'embedded'` (default ffmpeg),
//! optional: `BILILIVELOOM_REAL_BACKEND_ROOM` (a live room id; a short id is
//! resolved to its canonical room id through `fetch_room_info`),
//! `BLT_REAL_BACKEND_STREAM_FORMAT` (`auto` (default) | `flv` | `hls` | `fmp4`
//! | `flv_only` | `hls_only` | `fmp4_only`; only FFmpeg supports the HLS
//! preferences and forced formats, mesio/embedded record FLV only),
//! `BLT_REAL_BACKEND_RECORD_SECS` (default 35), `BLT_FFMPEG`, `BLT_FFPROBE`,
//! `BLT_DANMAKU_FACTORY`, `BLT_KEEP_REAL_BACKEND_E2E=1` (keep the temp dir).
//! `mesio` requires `BLT_MESIO` to point at an existing mesio CLI; `embedded`
//! uses `BILILIVELOOM_NATIVE_ENGINE_DIR` when set (otherwise the embedded
//! engine's normal asset resolution applies; there is no engine-dir setting).
//! Both non-FFmpeg engines record FLV (`recorder_output_format = Auto`), so a
//! non-auto stream format with them skips with a clear message. For FFmpeg the
//! output container stays `Auto` (follows the source: HLS-TS -> TS, HLS-fMP4 ->
//! fragmented MP4). When an HLS preference/forced format was requested, the
//! FFmpeg log files under `<data_dir>/logs` must reference `.m3u8` playlists
//! and/or open HLS segments and must not show an FLV input. A missing mesio CLI
//! or embedded engine asset skips with a clear message; a backend fallback to
//! FFmpeg fails the test with the attempt evidence.
//! `cargo test -p bililiveloom-core --test real_backend_e2e -- --nocapture --test-threads=1`
//!
//! Without `BLT_E2E_NETWORK=1` the test returns early, so the regular workspace
//! run stays offline. No logged-in account is exercised here: the danmaku
//! session uses the default anonymous mode.

use bililiveloom_core::bili_api;
use bililiveloom_core::models::{
    RecorderEngine, RecorderOutputFormat, RecorderSegmentMode, RecorderStreamFormat, Settings,
};
use bililiveloom_core::recording::{
    AttemptState, DanmakuAuthMode, DanmakuBindingState, DanmakuSessionState, EngineKind,
    MediaFileKind, MediaFileState,
};
use bililiveloom_core::{embedded_engine, media, tools, Backend};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn enabled() -> bool {
    std::env::var("BLT_E2E_NETWORK").ok().as_deref() == Some("1")
}

/// Stream protocol/format preference, selected with `BLT_REAL_BACKEND_STREAM_FORMAT`.
fn stream_format_from_env() -> Result<RecorderStreamFormat, String> {
    let raw = std::env::var("BLT_REAL_BACKEND_STREAM_FORMAT").unwrap_or_default();
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(RecorderStreamFormat::Auto),
        "flv" => Ok(RecorderStreamFormat::Flv),
        "hls" => Ok(RecorderStreamFormat::Hls),
        "fmp4" => Ok(RecorderStreamFormat::Fmp4),
        "flv_only" | "flv-only" => Ok(RecorderStreamFormat::FlvOnly),
        "hls_only" | "hls-only" => Ok(RecorderStreamFormat::HlsOnly),
        "fmp4_only" | "fmp4-only" => Ok(RecorderStreamFormat::Fmp4Only),
        other => Err(format!(
            "BLT_REAL_BACKEND_STREAM_FORMAT must be auto, flv, hls, fmp4, flv_only, hls_only or fmp4_only, got {other:?}"
        )),
    }
}

fn requests_hls(format: RecorderStreamFormat) -> bool {
    matches!(
        format,
        RecorderStreamFormat::Hls
            | RecorderStreamFormat::HlsOnly
            | RecorderStreamFormat::Fmp4
            | RecorderStreamFormat::Fmp4Only
    )
}

/// What the FFmpeg logs under `<data_dir>/logs` say about the actual input.
struct HlsLogEvidence {
    log_files: usize,
    playlist_refs: usize,
    segment_openings: usize,
    hls_input: usize,
    flv_input: usize,
}

fn hls_log_evidence(dir: &Path) -> HlsLogEvidence {
    let mut evidence = HlsLogEvidence {
        log_files: 0,
        playlist_refs: 0,
        segment_openings: 0,
        hls_input: 0,
        flv_input: 0,
    };
    let Ok(entries) = std::fs::read_dir(dir.join("logs")) else {
        return evidence;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("log") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        evidence.log_files += 1;
        for line in text.lines() {
            if line.contains("Input #0, hls") {
                evidence.hls_input += 1;
            }
            if line.contains("Input #0, flv") {
                evidence.flv_input += 1;
            }
            if line.contains(".m3u8") {
                evidence.playlist_refs += 1;
            }
            // Every playlist refresh and every segment fetch is logged as
            // `Opening '<url>' for reading`; a non-playlist URL is a segment
            // (or fMP4 init) fetch.
            if let Some(start) = line.find("Opening '") {
                let rest = &line[start + "Opening '".len()..];
                if let Some(end) = rest.find('\'') {
                    if !rest[..end].contains(".m3u8") {
                        evidence.segment_openings += 1;
                    }
                }
            }
        }
    }
    evidence
}

fn assert_hls_was_used(dir: &Path, format: RecorderStreamFormat) {
    if !requests_hls(format) {
        return;
    }
    let evidence = hls_log_evidence(dir);
    println!(
        "HLS log evidence (stream_format={:?}): log_files={} playlist_refs(.m3u8)={} segment_openings={} input_hls={} input_flv={}",
        format,
        evidence.log_files,
        evidence.playlist_refs,
        evidence.segment_openings,
        evidence.hls_input,
        evidence.flv_input
    );
    assert!(
        evidence.flv_input == 0,
        "HLS was requested (stream_format={:?}) but the FFmpeg log shows an FLV input {} time(s); HLS was not actually used",
        format,
        evidence.flv_input
    );
    assert!(
        evidence.playlist_refs >= 1 || evidence.segment_openings >= 1,
        "HLS was requested (stream_format={:?}) but the FFmpeg logs show no .m3u8 playlist reference and no HLS segment opening (log_files={})",
        format,
        evidence.log_files
    );
}

/// Recording engine under test, selected with `BLT_REAL_BACKEND_ENGINE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestEngine {
    Ffmpeg,
    Mesio,
    Embedded,
}

impl TestEngine {
    fn from_env() -> Result<Self, String> {
        let raw = std::env::var("BLT_REAL_BACKEND_ENGINE").unwrap_or_default();
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "ffmpeg" => Ok(Self::Ffmpeg),
            "mesio" => Ok(Self::Mesio),
            "embedded" | "bililive_flv" | "bililiveflv" => Ok(Self::Embedded),
            other => Err(format!(
                "BLT_REAL_BACKEND_ENGINE must be ffmpeg, mesio or embedded, got {other:?}"
            )),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Mesio => "mesio",
            Self::Embedded => "embedded",
        }
    }

    fn requested(self) -> RecorderEngine {
        match self {
            Self::Ffmpeg => RecorderEngine::Ffmpeg,
            Self::Mesio => RecorderEngine::Mesio,
            Self::Embedded => RecorderEngine::BililiveFlv,
        }
    }

    fn kind(self) -> EngineKind {
        EngineKind::from(self.requested())
    }
}

fn wait_until(timeout: Duration, mut check: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if check() {
            return true;
        }
        if start.elapsed() >= timeout {
            return check();
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
}

fn xml_with_rows(records: &Path) -> Option<PathBuf> {
    let mut files = Vec::new();
    walk(records, &mut files);
    files.sort();
    files.into_iter().find(|path| {
        path.extension().and_then(|ext| ext.to_str()) == Some("xml")
            && std::fs::read_to_string(path).is_ok_and(|text| {
                text.contains("<d p=\"") && text.trim_end().ends_with("</i>")
            })
    })
}

/// Returns `(entered_reference, canonical_room_id)`. The entered reference is
/// what the user typed (possibly a short id); the canonical id comes from
/// `fetch_room_info(...).room_id`.
fn pick_live_room() -> Option<(u32, u32)> {
    let mut candidates: Vec<u32> = Vec::new();
    if let Ok(text) = std::env::var("BILILIVELOOM_REAL_BACKEND_ROOM") {
        match text.trim().parse::<u32>() {
            Ok(id) => candidates.push(id),
            Err(_) => println!(
                "BILILIVELOOM_REAL_BACKEND_ROOM must be a numeric real room id, got {text:?}; ignoring it"
            ),
        }
    }
    candidates.extend(bili_api::fetch_live_recommendations().unwrap_or_default());
    candidates.extend([47867u32, 545068, 21452505, 92613, 6]);
    let mut seen = std::collections::HashSet::new();
    for room in candidates {
        if !seen.insert(room) {
            continue;
        }
        match bili_api::fetch_room_info(room) {
            Ok(info) if info.live_status == 1 => {
                println!("live room {room}: {} / {}", info.uname, info.title);
                return Some((room, info.room_id));
            }
            Ok(info) => println!("room {room}: not live (status {})", info.live_status),
            Err(err) => println!("room {room}: {err}"),
        }
    }
    None
}

fn dump_logs(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir.join("logs")) {
        for entry in entries.flatten() {
            let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let tail: Vec<&str> = text.lines().rev().take(8).collect();
            println!("LOG {}: {}", entry.file_name().to_string_lossy(), tail.join(" | "));
        }
    }
}

#[test]
fn real_backend_records_live_room_with_anonymous_danmaku_and_danmaku_factory_converts_it() {
    if !enabled() {
        println!(
            "skip: set BLT_E2E_NETWORK=1 to run the real-network backend E2E (needs a live Bilibili room)"
        );
        return;
    }
    let engine = TestEngine::from_env().unwrap_or_else(|err| panic!("{err}"));
    let stream_format = stream_format_from_env().unwrap_or_else(|err| panic!("{err}"));
    println!(
        "real backend E2E engine={} stream_format={:?} (BLT_REAL_BACKEND_ENGINE, BLT_REAL_BACKEND_STREAM_FORMAT; defaults ffmpeg/auto)",
        engine.label(),
        stream_format
    );
    if engine != TestEngine::Ffmpeg && stream_format != RecorderStreamFormat::Auto {
        println!(
            "skip: BLT_REAL_BACKEND_STREAM_FORMAT={stream_format:?} needs the ffmpeg engine; {} is FLV-only",
            engine.label()
        );
        return;
    }
    let dir = std::env::temp_dir().join(format!("blt-real-backend-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut settings = Settings::for_dir(&dir);
    settings.auto_start_webhook = false;
    settings.recorder_engine = engine.requested();
    settings.recorder_stream_format = stream_format;
    settings.recorder_output_format = RecorderOutputFormat::Auto;
    settings.recorder_segment_mode = RecorderSegmentMode::Off;
    // Session-bound anonymous danmaku capture: enabled, no account lease.
    settings.recorder_danmaku = true;
    settings.recorder_danmaku_account_id.clear();
    settings.recorder_save_cover = false;
    settings.monitor_interval_secs = 5;
    for (env_key, target) in [
        ("BLT_FFMPEG", &mut settings.ffmpeg_path),
        ("BLT_FFPROBE", &mut settings.ffprobe_path),
        ("BLT_DANMAKU_FACTORY", &mut settings.danmaku_factory_path),
    ] {
        if let Ok(value) = std::env::var(env_key) {
            if !value.trim().is_empty() {
                *target = value;
            }
        }
    }
    let mut embedded_assets = None;
    match engine {
        TestEngine::Ffmpeg => {}
        TestEngine::Mesio => {
            // mesio is not bundled: require an explicit, existing CLI.
            let mesio = std::env::var("BLT_MESIO").unwrap_or_default();
            let mesio_path = PathBuf::from(mesio.trim());
            if mesio.trim().is_empty() || !mesio_path.is_file() {
                println!(
                    "skip: BLT_REAL_BACKEND_ENGINE=mesio requires BLT_MESIO to point at an existing mesio CLI (got {mesio:?})"
                );
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            println!("mesio CLI: {}", mesio_path.display());
            settings.mesio_path = mesio.trim().to_string();
        }
        TestEngine::Embedded => {
            // The embedded resolver reads BILILIVELOOM_NATIVE_ENGINE_DIR
            // itself; a bad env dir is reported, not silently replaced. With
            // no env var the normal asset resolution applies.
            match embedded_engine::resolve() {
                Ok(assets) => {
                    println!(
                        "embedded engine dir: {} (layout={}, source={})",
                        assets.engine_dir.display(),
                        assets.layout.label(),
                        assets.source.label()
                    );
                    embedded_assets = Some(assets);
                }
                Err(err) => {
                    println!("skip: embedded engine assets unavailable: {err}");
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
            }
        }
    }
    let resolved = tools::resolve(&settings);
    if engine == TestEngine::Ffmpeg && resolved.ffmpeg.is_none() {
        println!("skip: no FFmpeg found (set BLT_FFMPEG or configure the toolchain)");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    println!(
        "settings: recorder_engine={:?} stream_format={:?} output_format={:?} segment_mode={:?} mesio_path={:?} embedded_assets={:?} ffmpeg={:?} ffprobe={:?} danmaku_factory={:?}",
        settings.recorder_engine,
        settings.recorder_stream_format,
        settings.recorder_output_format,
        settings.recorder_segment_mode,
        settings.mesio_path,
        embedded_assets.as_ref().map(|assets| assets.engine_dir.display().to_string()),
        resolved.ffmpeg.as_ref().map(|path| path.display().to_string()),
        resolved.ffprobe.as_ref().map(|path| path.display().to_string()),
        resolved.danmaku_factory.as_ref().map(|path| path.display().to_string()),
    );
    std::fs::write(
        dir.join("settings.json"),
        serde_json::to_vec_pretty(&settings).unwrap(),
    )
    .unwrap();

    let Some((room, canonical_room)) = pick_live_room() else {
        println!("skip: no live Bilibili room found right now");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    };
    let record_secs: u64 = std::env::var("BLT_REAL_BACKEND_RECORD_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(35);
    let backend = Backend::open(&dir).expect("open backend");
    let cached = backend.start_recorder().expect("start recorder supervisor");
    println!(
        "engine running={} version={}",
        cached.running, cached.version
    );
    let added = backend
        .add_room(&room.to_string(), true)
        .expect("add live room");
    assert_eq!(
        added.room_id, canonical_room,
        "adding room reference {room} must resolve to the canonical room id"
    );
    println!(
        "added room {} name={} auto={}",
        added.room_id, added.name, added.auto_record
    );

    let started = wait_until(Duration::from_secs(45), || {
        backend
            .recorder_cached()
            .rooms
            .iter()
            .any(|r| r.room_id == canonical_room && r.is_recording)
    });
    let cached = backend.recorder_cached();
    println!(
        "recording={} error={:?} rooms={:?}",
        started,
        cached.error,
        cached
            .rooms
            .iter()
            .map(|r| (r.room_id, r.is_recording))
            .collect::<Vec<_>>()
    );
    if !started {
        dump_logs(&dir);
        backend.shutdown();
        panic!("supervisor did not start recording room {canonical_room}");
    }

    // Let the session collect real danmaku rows before closing the single
    // Off-mode segment.
    std::thread::sleep(Duration::from_secs(record_secs));
    let still_recording = backend
        .recorder_cached()
        .rooms
        .iter()
        .any(|r| r.room_id == canonical_room && r.is_recording);
    println!("after {record_secs}s still_recording={still_recording}");
    let stop = backend.stop_room_recording(canonical_room);
    println!("stop_room_recording={stop:?}");

    let records = dir.join("recordings");
    let mut xml_path = None;
    let mut sealed = false;
    let finalized = wait_until(Duration::from_secs(90), || {
        xml_path = xml_with_rows(&records);
        if xml_path.is_none() {
            return false;
        }
        let snap = backend.snapshot();
        sealed = snap
            .recording
            .danmaku_bindings
            .iter()
            .any(|binding| binding.state == DanmakuBindingState::Sealed);
        let session_ended = snap
            .recording
            .sessions
            .iter()
            .any(|session| session.room_id == canonical_room && session.state.is_terminal());
        sealed && session_ended
    });
    if !finalized {
        println!("xml_path={:?} sealed_binding={sealed}", xml_path);
        let mut files = Vec::new();
        walk(&dir, &mut files);
        for file in &files {
            println!("FILE {} size={:?}", file.display(), std::fs::metadata(file).map(|m| m.len()));
        }
        let snap = backend.snapshot();
        for session in snap.recording.sessions.iter().filter(|s| s.room_id == canonical_room) {
            println!(
                "session {} state={:?} attempts={:?} media={:?} danmaku={:?}",
                session.id, session.state, session.attempts, session.media_files, session.danmaku_session
            );
        }
        for danmaku in &snap.recording.danmaku_sessions {
            println!(
                "danmaku {} session={} state={:?} auth={:?} stop={:?} error={:?} stats={:?}",
                danmaku.id,
                danmaku.session_id,
                danmaku.state,
                danmaku.auth,
                danmaku.stop_reason,
                danmaku.last_error,
                danmaku.stats
            );
        }
        dump_logs(&dir);
        backend.shutdown();
        panic!("session did not finalize with a sealed danmaku XML sidecar");
    }
    let xml_path = xml_path.expect("finalized XML path");
    let xml_text = std::fs::read_to_string(&xml_path).expect("read produced XML");
    let xml_rows = xml_text.matches("<d p=\"").count() as u64;

    let snap = backend.snapshot();
    let store = &snap.recording;
    // Stored room + session rows use the canonical room id, never the short id
    // the user typed.
    assert!(
        store.rooms.iter().any(|row| row.room_id == canonical_room),
        "recording store room row must use the canonical room id {canonical_room}"
    );
    assert!(
        store.sessions.iter().all(|session| session.room_id == canonical_room),
        "every session of this run must use the canonical room id: {:?}",
        store.sessions.iter().map(|s| (s.id.clone(), s.room_id)).collect::<Vec<_>>()
    );
    assert!(
        store.attempts.iter().all(|attempt| attempt.room_id == canonical_room),
        "every attempt of this run must use the canonical room id"
    );
    let session = store
        .sessions
        .iter()
        .filter(|session| session.room_id == canonical_room)
        .max_by_key(|session| session.created_at)
        .expect("recorded session row");
    assert!(
        session.state.is_terminal(),
        "session must be terminal after stop, got {:?}",
        session.state
    );
    let engine_attempts: Vec<_> = session
        .attempts
        .iter()
        .filter_map(|id| store.attempts.iter().find(|attempt| &attempt.id == id))
        .collect();
    println!(
        "attempts: {:?}",
        engine_attempts
            .iter()
            .map(|a| (
                a.id.clone(),
                a.engine,
                a.requested_engine,
                a.fallback_reason.clone(),
                a.state,
                a.error.clone()
            ))
            .collect::<Vec<_>>()
    );
    let attempt = engine_attempts
        .iter()
        .find(|attempt| attempt.engine == engine.kind() && attempt.state == AttemptState::Completed)
        .unwrap_or_else(|| {
            panic!(
                "no completed {} ({:?}) attempt in session {}; attempts={:?}",
                engine.label(),
                engine.kind(),
                session.id,
                engine_attempts
                    .iter()
                    .map(|a| (a.id.clone(), a.engine, a.requested_engine, a.fallback_reason.clone(), a.state, a.error.clone()))
                    .collect::<Vec<_>>()
            )
        });
    // The requested engine did the recording itself: no silent FFmpeg fallback.
    assert_eq!(attempt.engine, engine.kind());
    assert_eq!(
        attempt.requested_engine,
        Some(engine.kind()),
        "completed attempt must have been requested as {}",
        engine.label()
    );
    assert_eq!(
        attempt.fallback_reason, None,
        "completed {} attempt carries an FFmpeg fallback reason",
        engine.label()
    );
    if engine != TestEngine::Ffmpeg {
        let fallbacks: Vec<_> = engine_attempts
            .iter()
            .filter(|a| a.engine != engine.kind() || a.fallback_reason.is_some())
            .map(|a| (a.id.clone(), a.engine, a.requested_engine, a.fallback_reason.clone(), a.state))
            .collect();
        assert!(
            fallbacks.is_empty(),
            "session {} fell back to FFmpeg instead of recording with {}: {:?}",
            session.id,
            engine.label(),
            fallbacks
        );
    }

    // The requested stream format must be what the FFmpeg process actually
    // consumed: for HLS preferences/forced modes the engine logs must show HLS
    // playlist refreshes/segment fetches, never an FLV input.
    assert_hls_was_used(&dir, stream_format);

    // 1) Closed video rows, each with a sealed same-base XML sidecar.
    let videos: Vec<_> = store
        .media_files
        .iter()
        .filter(|media| {
            attempt.media_files.contains(&media.id)
                && media.kind == MediaFileKind::Video
                && media.state == MediaFileState::Closed
        })
        .collect();
    assert!(
        !videos.is_empty(),
        "attempt {} has no Closed video row; media={:?}",
        attempt.id,
        attempt
            .media_files
            .iter()
            .filter_map(|id| store.media_files.iter().find(|m| &m.id == id))
            .map(|m| (m.id.clone(), m.kind, m.state, m.size_bytes))
            .collect::<Vec<_>>()
    );
    for video in &videos {
        let video_path = Path::new(&video.path);
        assert!(video_path.is_file(), "video row path missing: {}", video.path);
        assert!(video.size_bytes > 0, "Closed video row has zero size: {}", video.path);
        let expected_xml = video_path.with_extension("xml");
        assert_eq!(
            expected_xml, xml_path,
            "the produced sidecar must be next to the video (same base)"
        );
        let binding = store
            .danmaku_bindings
            .iter()
            .find(|binding| binding.video_media_id == video.id)
            .unwrap_or_else(|| panic!("no danmaku binding for video media {}", video.id));
        assert_eq!(
            binding.state,
            DanmakuBindingState::Sealed,
            "binding for {} is not sealed",
            video.id
        );
        assert_eq!(binding.session_id, session.id);
        assert_eq!(binding.attempt_id, attempt.id);
        assert_eq!(binding.engine, engine.kind());
        assert_eq!(
            binding.rows, xml_rows,
            "sealed binding row count must match rows in the XML"
        );
        assert!(binding.rows >= 1, "the sealed XML has no danmaku rows");
        let xml_row = store
            .media_files
            .iter()
            .find(|media| media.id == binding.xml_media_id)
            .expect("XML media row referenced by the binding");
        assert_eq!(xml_row.kind, MediaFileKind::Danmaku);
        assert_eq!(xml_row.state, MediaFileState::Closed);
        assert_eq!(Path::new(&xml_row.path), expected_xml);
        assert_eq!(xml_row.size_bytes, xml_text.len() as u64);
        assert!(attempt.media_files.contains(&xml_row.id));
        assert!(session.media_files.contains(&video.id));
    }

    // 2) The one session-bound danmaku capture: anonymous, stopped, accepted
    //    rows, and at least one sealed segment.
    let danmaku_id = session
        .danmaku_session
        .as_deref()
        .expect("session must own a danmaku session row");
    let danmaku = store
        .danmaku_sessions
        .iter()
        .find(|row| row.id == danmaku_id)
        .expect("danmaku session row");
    assert_eq!(danmaku.session_id, session.id);
    assert_eq!(danmaku.room_id, canonical_room);
    assert_eq!(danmaku.auth, DanmakuAuthMode::Anonymous);
    assert!(danmaku.auth_account_id.is_none());
    assert_eq!(danmaku.state, DanmakuSessionState::Stopped);
    assert!(danmaku.ended_at.is_some(), "stopped danmaku session has no ended_at");
    assert!(
        danmaku.stats.events_received >= 1,
        "danmaku transport received no events: {:?}",
        danmaku.stats
    );
    assert!(
        danmaku.stats.accepted >= 1,
        "danmaku session accepted no rows: {:?}",
        danmaku.stats
    );
    assert!(
        danmaku.stats.sealed_segments >= 1,
        "danmaku session sealed no segment: {:?}",
        danmaku.stats
    );
    assert!(
        danmaku.bindings.contains(&{
            let binding = store
                .danmaku_bindings
                .iter()
                .find(|binding| binding.danmaku_session_id == danmaku.id)
                .expect("binding for the danmaku session");
            binding.id.clone()
        }),
        "danmaku session does not reference its binding"
    );

    // 3) Root shape of the XML.
    assert!(xml_text.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"), "{xml_text:.200}");
    assert!(xml_text.trim_end().ends_with("</i>"), "XML root is not closed");
    assert!(
        xml_text.contains(&format!("room_id=\"{canonical_room}\"")),
        "XML root lacks the canonical room_id"
    );
    assert!(
        xml_text.contains(&format!("session_id=\"{}\"", session.id)),
        "XML root lacks the live session id"
    );
    println!(
        "matched session={} attempt={} video={:?} xml={:?} rows={xml_rows} danmaku_stats={:?}",
        session.id,
        attempt.id,
        videos.iter().map(|m| (m.path.clone(), m.size_bytes)).collect::<Vec<_>>(),
        xml_path,
        danmaku.stats
    );

    // 4) Probe the recorded video (duration + codec).
    if let Some(ffprobe) = resolved.ffprobe.clone() {
        for video in &videos {
            let info = media::probe_media(&ffprobe, Path::new(&video.path))
                .unwrap_or_else(|err| panic!("ffprobe failed for {}: {err}", video.path));
            println!(
                "probe {}: duration={:?}s codec={} audio={} {:?}x{:?}",
                video.path, info.duration_seconds, info.video_codec, info.audio_codec, info.width, info.height
            );
            assert!(
                info.duration_seconds.unwrap_or(0.0) > 5.0,
                "recorded video is suspiciously short: {:?}s",
                info.duration_seconds
            );
            assert!(!info.video_codec.is_empty(), "recorded video has no video codec");
        }
    } else {
        println!("note: ffprobe not available, skipping the recorded-video probe");
    }

    // 5) DanmakuFactory conversion of the produced XML.
    if let Some(factory) = resolved.danmaku_factory.clone() {
        let ass_path = dir.join("converted.ass");
        let output = Command::new(&factory)
            .args(["-i"])
            .arg(&xml_path)
            .args(["-o"])
            .arg(&ass_path)
            .args(["--ignore-warnings", "--force"])
            .output()
            .unwrap_or_else(|err| panic!("spawn DanmakuFactory {}: {err}", factory.display()));
        println!(
            "DanmakuFactory status={:?} stdout={} stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success(),
            "DanmakuFactory rejected the produced XML (status {:?})",
            output.status.code()
        );
        let ass = std::fs::read_to_string(&ass_path).expect("DanmakuFactory must write the ASS");
        assert!(ass.contains("[Events]"), "ASS has no [Events] section");
        let dialogues = ass.lines().filter(|line| line.starts_with("Dialogue:")).count();
        println!("DanmakuFactory wrote {} bytes, {dialogues} dialogue lines", ass.len());
        assert!(dialogues >= 1, "ASS conversion produced no dialogue events");
    } else {
        println!("note: DanmakuFactory not resolved, skipping the XML -> ASS conversion");
    }

    // 6) No unknown cookie/secret is persisted by an anonymous session.
    let store_text =
        std::fs::read_to_string(bililiveloom_core::recording::store::store_path(&dir)).unwrap_or_default();
    assert!(
        !store_text.contains("SESSDATA"),
        "anonymous session store must not contain credential material"
    );

    backend.shutdown();
    if std::env::var("BLT_KEEP_REAL_BACKEND_E2E").ok().as_deref() == Some("1") {
        println!("kept test directory: {}", dir.display());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}
