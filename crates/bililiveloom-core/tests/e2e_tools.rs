//! End-to-end checks against the real bundled engines.
//!
//! Run with `BLT_E2E=1` and the `BLT_*` tool variables from the development
//! environment. Without `BLT_E2E=1` these tests intentionally return early so a
//! clean CI checkout without 400 MB of engine binaries can still run unit tests;
//! the delivery verification script always sets BLT_E2E=1.

use bililiveloom_core::models::*;
use bililiveloom_core::{Backend, MediaInfo, fsutil, tasks, webhook};
use serde_json::json;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

fn enabled() -> bool {
    std::env::var("BLT_E2E").ok().as_deref() == Some("1")
}

fn free_port() -> u16 {
    TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
}

fn temp_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("blt-e2e-{name}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_backend(name: &str) -> (Backend, PathBuf) {
    let root = temp_root(name);
    let mut settings = Settings::for_dir(&root);
    settings.auto_start_webhook = false;
    settings.max_concurrent = 1;
    settings.webhook_port = free_port();
    fsutil::write_json(&root.join("settings.json"), &settings).unwrap();
    let backend = Backend::open(&root).unwrap();
    (backend, root)
}

fn ffmpeg(backend: &Backend) -> PathBuf {
    backend.resolved_tools().ffmpeg.expect("BLT_FFMPEG/ffmpeg discovery required for E2E")
}

fn run_ok(program: &Path, args: &[&str]) {
    let output = Command::new(program).args(args).output().expect("spawn generator");
    assert!(
        output.status.success(),
        "{} {:?} failed:\nstdout: {}\nstderr: {}",
        program.display(),
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn make_sample(backend: &Backend, dir: &Path, name: &str, seconds: f64, format: &str) -> PathBuf {
    let out = dir.join(name);
    let duration = format!("{seconds:.2}");
    let mut args: Vec<String> = vec![
        "-hide_banner".into(), "-loglevel".into(), "error".into(), "-y".into(),
        "-f".into(), "lavfi".into(), "-i".into(), "testsrc2=size=640x360:rate=24".into(),
        "-f".into(), "lavfi".into(), "-i".into(), "sine=frequency=440:sample_rate=48000".into(),
        "-t".into(), duration,
        "-c:v".into(), "libx264".into(), "-preset".into(), "ultrafast".into(), "-pix_fmt".into(), "yuv420p".into(),
        "-g".into(), "24".into(), "-keyint_min".into(), "24".into(), "-sc_threshold".into(), "0".into(),
        "-c:a".into(), "aac".into(), "-b:a".into(), "96k".into(),
    ];
    if format == "mp4" {
        args.extend(["-movflags", "+faststart"].iter().map(|s| s.to_string()));
    }
    args.push(out.to_string_lossy().into_owned());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_ok(&ffmpeg(backend), &refs);
    assert!(out.is_file() && fs::metadata(&out).unwrap().len() > 0);
    out
}

fn wait_task(backend: &Backend, id: &str, timeout: Duration) -> TaskSnapshot {
    let started = Instant::now();
    loop {
        let snapshot = backend.snapshot();
        if let Some(task) = snapshot.tasks.iter().find(|t| t.id == id) {
            if task.status.is_terminal() {
                return task.clone();
            }
        }
        if started.elapsed() > timeout {
            let task = snapshot.tasks.iter().find(|t| t.id == id).cloned();
            panic!("task {id} did not finish in {timeout:?}: {task:?}");
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn submit_and_wait(backend: &Backend, spec: TaskSpec, timeout: Duration) -> TaskSnapshot {
    let task = backend.add_task(spec).expect("enqueue task");
    let done = wait_task(backend, &task.id, timeout);
    assert_eq!(
        done.status,
        TaskStatus::Succeeded,
        "task failed: {:?}\nlogs:\n{}",
        done.error,
        done.logs.join("\n")
    );
    done
}

fn probe(backend: &Backend, path: &Path) -> MediaInfo {
    let ffprobe = backend.resolved_tools().ffprobe.expect("ffprobe required for E2E");
    bililiveloom_core::media::probe_media(&ffprobe, path).expect("probe generated output")
}

fn encode(encoder: Encoder, crf: i32) -> EncodeOptions {
    EncodeOptions {
        encoder,
        quality: QualityMode::Crf { value: crf },
        audio: AudioCodec::Aac,
        preset: encoder.default_preset().into(),
        resolution: None,
        hardware_decode: false,
        fps: 0,
        audio_bitrate_kbps: 0,
    }
}

fn sample_xml(dir: &Path) -> PathBuf {
    let xml = dir.join("测试弹幕.xml");
    fs::write(
        &xml,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<i>
  <chatserver>chat.bilibili.com</chatserver>
  <chatid>5440</chatid>
  <mission>0</mission>
  <maxlimit>1000</maxlimit>
  <state>0</state>
  <real_name>0</real_name>
  <source>k-v</source>
  <d p="0.40,1,25,16777215,1700000000,0,abc,100">第一条弹幕</d>
  <d p="1.20,4,25,16711680,1700000001,0,abc,101">红色底部弹幕</d>
  <d p="2.10,5,25,16776960,1700000002,0,abc,102">顶部弹幕</d>
  <d p="2.50,1,25,16777215,1700000003,0,abc,103">最后一条弹幕</d>
</i>
"#,
    )
    .unwrap();
    xml
}

#[test]
fn real_ffmpeg_danmaku_and_queue_pipeline() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let (backend, root) = test_backend("pipeline");
    let assets = root.join("素材");
    fs::create_dir_all(&assets).unwrap();
    let video = make_sample(&backend, &assets, "示例 视频.mp4", 3.0, "mp4");
    let flv = make_sample(&backend, &assets, "示例 录像.flv", 2.0, "flv");
    let clip_a = make_sample(&backend, &assets, "part-a.mp4", 1.0, "mp4");
    let clip_b = make_sample(&backend, &assets, "part-b.mp4", 1.0, "mp4");
    let xml = sample_xml(&assets);

    // 1. XML -> ASS through DanmakuFactory.
    let ass = assets.join("测试弹幕.ass");
    let converted = submit_and_wait(&backend, TaskSpec::DanmakuConvert(DanmakuConvertSpec {
        input: xml.to_string_lossy().into(), output: ass.to_string_lossy().into(),
        options: DanmakuOptions::default(), overwrite: false,
    }), Duration::from_secs(30));
    assert!(converted.outputs[0].ends_with("测试弹幕.ass"));
    let ass_text = fs::read_to_string(&ass).unwrap();
    assert!(ass_text.contains("[Script Info]"), "ASS header missing: {}", &ass_text[..ass_text.len().min(300)]);
    assert!(ass_text.contains("Dialogue:"), "no dialogue events generated");
    assert!(ass_text.contains("第一条弹幕"));

    // 2. Native hot-progress PNG.
    let hot = assets.join("高能进度.png");
    let hot_task = submit_and_wait(&backend, TaskSpec::HotProgress(HotProgressSpec {
        input: xml.to_string_lossy().into(), output: hot.to_string_lossy().into(),
        width: 480, height: 60, interval_seconds: 1.0, duration_seconds: 3.0,
        color: "#f9f5f3".into(), fill_color: "#333333".into(), overwrite: false,
    }), Duration::from_secs(15));
    assert!(hot_task.outputs[0].ends_with("高能进度.png"));
    assert_eq!(&fs::read(&hot).unwrap()[..8], b"\x89PNG\r\n\x1a\n");

    // 3. Transcode FLV -> MP4 (H.264/AAC, real libx264 encode).
    let transcoded = assets.join("转码结果.mp4");
    let mut transcode_encode = encode(Encoder::H264, 30);
    transcode_encode.preset = "veryfast".into();
    transcode_encode.fps = 30;
    transcode_encode.audio_bitrate_kbps = 96;
    let t = submit_and_wait(&backend, TaskSpec::Transcode(TranscodeSpec {
        input: flv.to_string_lossy().into(), output: transcoded.to_string_lossy().into(),
        encode: transcode_encode, trim_start: 0.0, trim_duration: None, overwrite: false,
    }), Duration::from_secs(90));
    assert!(t.outputs[0].ends_with("转码结果.mp4"));
    let info = probe(&backend, &transcoded);
    assert_eq!(info.video_codec, "h264");
    assert_eq!(info.audio_codec, "aac");
    assert!(info.duration_seconds.unwrap_or(0.0) > 1.0);
    assert!((29.0..=31.0).contains(&info.fps.unwrap_or(0.0)), "custom output fps=30 was not applied: {:?}", info.fps);
    let ffprobe = backend.resolved_tools().ffprobe.expect("ffprobe for audio bitrate check");
    let audio_rate_output = Command::new(&ffprobe)
        .args(["-v", "error", "-select_streams", "a:0", "-show_entries", "stream=bit_rate", "-of", "default=nw=1:nk=1", transcoded.to_str().unwrap()])
        .output()
        .expect("run ffprobe audio bitrate");
    let audio_rate = String::from_utf8_lossy(&audio_rate_output.stdout).trim().parse::<u64>().unwrap_or(0);
    assert!((70_000..=120_000).contains(&audio_rate), "custom audio bitrate 96k was not applied: {audio_rate} (stderr: {})", String::from_utf8_lossy(&audio_rate_output.stderr));

    // 3b. Real backend 10-bit CPU transcodes: libx265 and SVT-AV1 must emit yuv420p10le.
    let pix_fmt_of = |path: &Path| -> String {
        let out = Command::new(&ffprobe)
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=pix_fmt", "-of", "default=nw=1:nk=1"])
            .arg(path).output().expect("ffprobe pix_fmt");
        assert!(out.status.success(), "ffprobe pix_fmt failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    for (encoder, file_name, codec, preset) in [(Encoder::Hevc10, "转码 HEVC10.mp4", "hevc", "veryfast"), (Encoder::Av1TenBit, "转码 AV110.mp4", "av1", "10")] {
        let out_path = assets.join(file_name);
        let mut options = encode(encoder, 30);
        options.preset = preset.into();
        let t = submit_and_wait(&backend, TaskSpec::Transcode(TranscodeSpec {
            input: flv.to_string_lossy().into(), output: out_path.to_string_lossy().into(),
            encode: options, trim_start: 0.0, trim_duration: None, overwrite: false,
        }), Duration::from_secs(120));
        assert!(t.outputs[0].ends_with(file_name), "10-bit transcode failed: {:?}", t.error);
        let info = probe(&backend, &out_path);
        assert_eq!(info.video_codec, codec, "{file_name} codec");
        assert!(info.duration_seconds.unwrap_or(0.0) > 1.0, "{file_name} duration");
        assert_eq!(pix_fmt_of(&out_path), "yuv420p10le", "{file_name} pix_fmt");
    }


    // 4. Audio extraction.
    let audio = assets.join("提取音频.mp3");
    submit_and_wait(&backend, TaskSpec::AudioExtract(AudioExtractSpec {
        input: video.to_string_lossy().into(), output: audio.to_string_lossy().into(),
        format: AudioFormat::Mp3, bitrate_kbps: Some(128), overwrite: false,
    }), Duration::from_secs(60));
    assert!(!probe(&backend, &audio).audio_codec.is_empty());
    assert!(fs::metadata(&audio).unwrap().len() > 1000);

    // 5. Fast clip (stream copy) + precise re-encoded clip.
    let clipped = assets.join("切片 复制.mp4");
    submit_and_wait(&backend, TaskSpec::Clip(ClipSpec {
        input: video.to_string_lossy().into(), output: clipped.to_string_lossy().into(),
        start_seconds: 0.5, duration_seconds: Some(1.5), encode: None, overwrite: false,
    }), Duration::from_secs(45));
    assert!(probe(&backend, &clipped).duration_seconds.unwrap_or(0.0) > 0.4);
    let precise = assets.join("切片 精确.mp4");
    let mut clip_encode = encode(Encoder::H264, 32);
    clip_encode.preset = "veryfast".into();
    submit_and_wait(&backend, TaskSpec::Clip(ClipSpec {
        input: video.to_string_lossy().into(), output: precise.to_string_lossy().into(),
        start_seconds: 0.75, duration_seconds: Some(1.0), encode: Some(clip_encode), overwrite: false,
    }), Duration::from_secs(60));
    let precise_duration = probe(&backend, &precise).duration_seconds.unwrap_or(0.0);
    assert!((0.8..=1.4).contains(&precise_duration), "precise clip duration was {precise_duration}");

    // 6. Merge two homogeneous clips.
    let merged = assets.join("合并结果.mp4");
    submit_and_wait(&backend, TaskSpec::Merge(MergeSpec {
        inputs: vec![clip_a.to_string_lossy().into(), clip_b.to_string_lossy().into()],
        output: merged.to_string_lossy().into(), encode: None, overwrite: false,
    }), Duration::from_secs(45));
    let merged_info = probe(&backend, &merged);
    assert!(merged_info.duration_seconds.unwrap_or(0.0) > 1.5);

    // 7. Burn XML danmaku through DanmakuFactory + libass + FFmpeg.
    let burned = assets.join("弹幕压制 成片.mp4");
    let mut burn_encode = encode(Encoder::H264, 30);
    burn_encode.preset = "veryfast".into();
    let t = submit_and_wait(&backend, TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: xml.to_string_lossy().into(),
        output: burned.to_string_lossy().into(), encode: burn_encode.clone(),
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        subtitle_offset_seconds: 0.0, trim_start: 0.0, trim_duration: None,
        fonts_dir: String::new(), overwrite: false,
    
        hot_progress_overlay: None,}), Duration::from_secs(120));
    assert!(t.outputs[0].ends_with("弹幕压制 成片.mp4"));
    let burn_info = probe(&backend, &burned);
    assert_eq!(burn_info.video_codec, "h264");
    assert!(burn_info.duration_seconds.unwrap_or(0.0) > 2.0);
    assert!(fs::metadata(&burned).unwrap().len() > fs::metadata(&transcoded).unwrap().len() / 2);

    // 7a. Burn with an animated hot-progress overlay (PNG generated from the
    // same XML activity, wiped left-to-right at the bottom by filter_complex).
    let burned_progress = assets.join("弹幕压制 高能.mp4");
    let t = submit_and_wait(&backend, TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: xml.to_string_lossy().into(),
        output: burned_progress.to_string_lossy().into(), encode: burn_encode.clone(),
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        subtitle_offset_seconds: 0.0, trim_start: 0.0, trim_duration: None,
        fonts_dir: String::new(), overwrite: false,
        hot_progress_overlay: Some(bililiveloom_core::models::HotProgressOverlayOptions { interval_seconds: 0.5, height: 48, ..Default::default() }),
    }), Duration::from_secs(120));
    assert!(t.outputs[0].ends_with("弹幕压制 高能.mp4"));
    let progress_info = probe(&backend, &burned_progress);
    assert_eq!(progress_info.video_codec, "h264");
    assert!(progress_info.duration_seconds.unwrap_or(0.0) > 2.0);
    let bottom_hash = |path: &Path| -> String {
        let output = Command::new(ffmpeg(&backend))
            .args(["-hide_banner", "-loglevel", "error", "-ss", "1.2", "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-an", "-vf", "crop=iw:ih:0:ih-48", "-f", "framemd5", "-"])
            .output().expect("ffmpeg bottom crop framemd5");
        assert!(output.status.success(), "bottom framemd5 failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join("\n")
    };
    assert_ne!(bottom_hash(&burned), bottom_hash(&burned_progress), "hot-progress overlay must change the bottom strip; stderr tail: {}", t.error.clone().unwrap_or_default());
    // 7a-SRT. Plain SRT subtitles + overlay must also work (activity from cue starts).
    let srt = assets.join("弹幕压制 SRT 字幕.srt");
    fs::write(&srt, "1\n00:00:00,500 --> 00:00:02,500\n测试字幕: 高能与 SRT\n\n").unwrap();
    let burned_srt = assets.join("弹幕压制 SRT高能.mp4");
    let t = submit_and_wait(&backend, TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: srt.to_string_lossy().into(),
        output: burned_srt.to_string_lossy().into(), encode: burn_encode.clone(),
        danmaku: DanmakuOptions::default(),
        subtitle_offset_seconds: 0.0, trim_start: 0.0, trim_duration: None,
        fonts_dir: String::new(), overwrite: false,
        hot_progress_overlay: Some(bililiveloom_core::models::HotProgressOverlayOptions::default()),
    }), Duration::from_secs(120));
    assert!(t.outputs[0].ends_with("弹幕压制 SRT高能.mp4"));
    assert!(probe(&backend, &burned_srt).duration_seconds.unwrap_or(0.0) > 2.0);
    // 7a-trim. A trimmed clip with overlay starts its wipe at output time zero
    // (progress buckets shifted to the trimmed window, PTS delayed by trim start).
    let burned_trim_overlay = assets.join("弹幕压制 裁剪高能.mp4");
    let t = submit_and_wait(&backend, TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: xml.to_string_lossy().into(),
        output: burned_trim_overlay.to_string_lossy().into(), encode: burn_encode.clone(),
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        subtitle_offset_seconds: 0.0, trim_start: 1.0, trim_duration: Some(1.2),
        fonts_dir: String::new(), overwrite: false,
        hot_progress_overlay: Some(bililiveloom_core::models::HotProgressOverlayOptions { interval_seconds: 0.5, height: 40, ..Default::default() }),
    }), Duration::from_secs(120));
    assert!(t.outputs[0].ends_with("弹幕压制 裁剪高能.mp4"));
    let trim_info = probe(&backend, &burned_trim_overlay);
    let trim_duration = trim_info.duration_seconds.unwrap_or(0.0);
    assert!(trim_duration > 0.8 && trim_duration < 1.8, "trimmed overlay output duration unexpected: {trim_duration}");
    assert_ne!(bottom_hash(&burned), bottom_hash(&burned_trim_overlay), "trimmed overlay must still draw the bottom bar");

    // 7a-trim-over. Requested trim_duration longer than the remaining source
    // is clamped to what the source can emit (no slow/mismatched wipe).
    let burned_trim_over = assets.join("弹幕压制 裁剪超长高能.mp4");
    let t = submit_and_wait(&backend, TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: xml.to_string_lossy().into(),
        output: burned_trim_over.to_string_lossy().into(), encode: burn_encode.clone(),
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        subtitle_offset_seconds: 0.0, trim_start: 1.5, trim_duration: Some(5.0),
        fonts_dir: String::new(), overwrite: false,
        hot_progress_overlay: Some(bililiveloom_core::models::HotProgressOverlayOptions { interval_seconds: 0.5, height: 40, ..Default::default() }),
    }), Duration::from_secs(120));
    assert!(t.outputs[0].ends_with("弹幕压制 裁剪超长高能.mp4"));
    let over_duration = probe(&backend, &burned_trim_over).duration_seconds.unwrap_or(0.0);
    assert!(over_duration > 0.8 && over_duration < 1.9, "trim_duration overrun should follow remaining source (~1.5s), got {over_duration}");
    // 7a-trim-oob. A trim_start past source EOF fails before FFmpeg starts.
    let burned_oob = assets.join("弹幕压制 起点越界.mp4");
    let task = backend.add_task(TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: xml.to_string_lossy().into(),
        output: burned_oob.to_string_lossy().into(), encode: burn_encode.clone(),
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        subtitle_offset_seconds: 0.0, trim_start: 10.0, trim_duration: None,
        fonts_dir: String::new(), overwrite: false,
        hot_progress_overlay: Some(bililiveloom_core::models::HotProgressOverlayOptions::default()),
    })).expect("enqueue out-of-range overlay task");
    let done = wait_task(&backend, &task.id, Duration::from_secs(30));
    assert_eq!(done.status, TaskStatus::Failed, "out-of-range trim must fail the task");
    assert!(done.error.as_deref().unwrap_or("").contains("超出源视频时长"), "unexpected error: {:?}", done.error);
    assert!(!burned_oob.exists(), "out-of-range trim must not publish an output");

    // 7b. A positive subtitle offset must move XML-derived danmaku too. At 0.8s
    // the reference burn has on-screen subtitles; shifting all events by +30s
    // leaves that frame clean, so the decoded frame hashes must differ.
    let burned_late = assets.join("弹幕压制 延后.mp4");
    submit_and_wait(&backend, TaskSpec::Burn(BurnSpec {
        input: video.to_string_lossy().into(), subtitle: xml.to_string_lossy().into(),
        output: burned_late.to_string_lossy().into(), encode: burn_encode,
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        subtitle_offset_seconds: 30.0, trim_start: 0.0, trim_duration: None,
        fonts_dir: String::new(), overwrite: false,
    
        hot_progress_overlay: None,}), Duration::from_secs(120));
    let frame_hash = |path: &Path| -> String {
        let output = Command::new(ffmpeg(&backend))
            .args(["-hide_banner", "-loglevel", "error", "-ss", "0.8", "-i"])
            .arg(path)
            .args(["-frames:v", "1", "-an", "-f", "framemd5", "-"])
            .output()
            .expect("ffmpeg framemd5");
        assert!(output.status.success(), "framemd5 failed: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join("\n")
    };
    assert_ne!(frame_hash(&burned), frame_hash(&burned_late), "subtitle_offset_seconds had no effect on XML-derived danmaku");

    // 7c. Single-frame preview uses DanmakuFactory + libass + FFmpeg into a
    // PNG under the app data directory and does not touch final outputs.
    let preview_spec = |time_seconds: f64, offset: f64| PreviewSpec {
        video: video.to_string_lossy().into(),
        subtitle: xml.to_string_lossy().into(),
        time_seconds,
        subtitle_offset_seconds: offset,
        danmaku: DanmakuOptions { resolution: [640, 360], font_size: 24, ..DanmakuOptions::default() },
        fonts_dir: String::new(),
    };
    let preview_early = backend.render_preview(&preview_spec(1.8, 0.0)).expect("preview at 1.8s");
    let preview_late = backend.render_preview(&preview_spec(1.8, 30.0)).expect("preview with +30s offset");
    let early_bytes = fs::read(&preview_early).expect("preview png exists");
    let late_bytes = fs::read(&preview_late).expect("late preview png exists");
    assert_eq!(&early_bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert!(early_bytes.len() > 2_000);
    assert_ne!(early_bytes, late_bytes, "preview at a subtitle time should differ from a frame whose subtitles were shifted away");
    assert!(!Path::new(&preview_early).starts_with(&assets), "preview files live in the app data dir, not beside final outputs");
    // A remuxed source with a non-zero container start_time must preview at
    // the same clock position: -copyts keeps animation timing, while
    // -start_at_zero prevents the container offset from shifting subtitles.
    let shifted_container = assets.join("非零起点.mp4");
    let remux = Command::new(ffmpeg(&backend))
        .args(["-hide_banner", "-loglevel", "error", "-y", "-i"])
        .arg(&video)
        .args(["-c", "copy", "-output_ts_offset", "10"])
        .arg(&shifted_container)
        .output()
        .expect("ffmpeg remux with start offset");
    assert!(remux.status.success(), "offset remux failed: {}", String::from_utf8_lossy(&remux.stderr));
    // Compare three otherwise-identical frames of the shifted source: early
    // subtitle (0.3–2.8s), late subtitle (10.3–12.8s) and no subtitle. With the
    // correct clock, at 1.8s only the early subtitle is visible; without
    // -start_at_zero the container offset would make the late one appear.
    fn probe_ass(path: &Path, body: &str) {
        fs::write(path, format!(
            "[Script Info]\nScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n{body}\n"
        )).unwrap();
    }
    let early_ass = assets.join("预览时钟_early.ass");
    let late_ass = assets.join("预览时钟_late.ass");
    let blank_ass = assets.join("预览时钟_blank.ass");
    probe_ass(&early_ass, "Dialogue: 0,0:00:00.30,0:00:02.80,Default,,0,0,0,,EARLY");
    probe_ass(&late_ass, "Dialogue: 0,0:00:10.30,0:00:12.80,Default,,0,0,0,,LATE");
    probe_ass(&blank_ass, "");
    let shifted_preview = |subtitle: &Path| -> Vec<u8> {
        let spec = PreviewSpec {
            video: shifted_container.to_string_lossy().into(),
            subtitle: subtitle.to_string_lossy().into(),
            time_seconds: 1.8,
            subtitle_offset_seconds: 0.0,
            danmaku: DanmakuOptions::default(),
            fonts_dir: String::new(),
        };
        let path = backend.render_preview(&spec).expect("preview of non-zero start_time source");
        fs::read(path).unwrap()
    };
    let shifted_early = shifted_preview(&early_ass);
    let shifted_late = shifted_preview(&late_ass);
    let shifted_blank = shifted_preview(&blank_ass);
    assert_ne!(shifted_early, shifted_blank, "1.8s should show the 0.3–2.8s subtitle on a non-zero start_time source");
    assert_eq!(shifted_late, shifted_blank, "10s container offset must not make the 10.3s subtitle appear at 1.8s");

    // 8. FLV repair through BiliLive-Tools-aligned engines: embedded
    // BililiveRecorder and mesio. Engine artifacts/tools are optional in this
    // E2E environment, so exercise each only when it is actually available.
    if bililiveloom_core::embedded_engine::resolve().is_ok() {
        let repaired = assets.join("修复 录播姬.flv");
        submit_and_wait(&backend, TaskSpec::Repair(RepairSpec {
            input: flv.to_string_lossy().into(), output: repaired.to_string_lossy().into(),
            overwrite: false, engine: RepairEngine::Bililive,
        }), Duration::from_secs(45));
        assert!(probe(&backend, &repaired).duration_seconds.unwrap_or(0.0) > 1.0);
    } else {
        eprintln!("skipping embedded FLV repair E2E: native engine artifacts unavailable");
    }
    if backend.resolved_tools().mesio.is_some() {
        let repaired = assets.join("修复 mesio.flv");
        submit_and_wait(&backend, TaskSpec::Repair(RepairSpec {
            input: flv.to_string_lossy().into(), output: repaired.to_string_lossy().into(),
            overwrite: false, engine: RepairEngine::Mesio,
        }), Duration::from_secs(45));
        assert!(probe(&backend, &repaired).duration_seconds.unwrap_or(0.0) > 1.0);
    } else {
        eprintln!("skipping mesio FLV repair E2E: mesio CLI unavailable");
    }

    // 9. Queue-based sync copies a real directory.
    let sync_dst = root.join("同步 目标");
    submit_and_wait(&backend, TaskSpec::Sync(SyncSpec {
        source: assets.to_string_lossy().into(), destination: sync_dst.to_string_lossy().into(),
        recursive: true, conflict: SyncConflict::Skip,
    }), Duration::from_secs(30));
    assert!(sync_dst.join("示例 视频.mp4").is_file());
    assert!(sync_dst.join("测试弹幕.xml").is_file());

    // 10. Refuse to overwrite an existing output, leaving old bytes intact.
    let failed = backend.add_task(TaskSpec::AudioExtract(AudioExtractSpec {
        input: video.to_string_lossy().into(), output: audio.to_string_lossy().into(),
        format: AudioFormat::Mp3, bitrate_kbps: Some(128), overwrite: false,
    })).unwrap();
    let done = wait_task(&backend, &failed.id, Duration::from_secs(10));
    assert_eq!(done.status, TaskStatus::Failed);
    assert!(done.error.unwrap_or_default().contains("已存在"));

    // 11. Search/probe API on the produced files.
    let (files, note) = backend.scan_library(&assets.to_string_lossy(), true).unwrap();
    assert!(files.iter().any(|f| f.name == "转码结果.mp4" && f.video_codec == "h264"), "note={note}");
    backend.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_managed_recorder_webhook_and_automation_loop() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let (backend, root) = test_backend("recorder");
    let settings = backend.snapshot().settings;
    let records_dir = PathBuf::from(&settings.records_dir);
    fs::create_dir_all(&records_dir).unwrap();

    // A real MP4 in the recorder workspace that our synthetic FileClosed event points at.
    let video = make_sample(&backend, &records_dir, "recording.mp4", 1.0, "mp4");
    let rule = backend.save_rule(AutomationRule {
        id: String::new(),
        name: "完成后转码".into(),
        enabled: true,
        event_type: "FileClosed".into(),
        room_id: Some(5440),
        title_contains: "自动".into(),
        action: RuleAction::Transcode { encode: encode(Encoder::H264, 32) },
        created_at: chrono::Utc::now(),
    }).unwrap();

    // Start the receiver and the in-process managed supervisor (FFmpeg engine).
    let hook = backend.start_webhook().unwrap();
    assert!(hook.running, "webhook did not start: {hook:?}");
    let rec = backend.start_recorder().expect("recorder should start");
    assert!(rec.running);
    assert_eq!(rec.engine, RecorderEngine::Ffmpeg);
    assert!(rec.version.contains("FFmpeg"), "version was {}", rec.version);

    // Room CRUD and actions on the shared managed room pool.
    let added = backend.add_room("5440", true).expect("add room");
    assert_eq!(added.room_id, 5440);
    assert!(backend.recorder_cached().rooms.iter().any(|r| r.room_id == 5440 && r.auto_record));
    backend.set_room_auto_record(5440, false).unwrap();
    assert!(backend.recorder_cached().rooms.iter().find(|r| r.room_id == 5440).is_some_and(|r| !r.auto_record));
    backend.set_room_auto_record(5440, true).unwrap();
    // Keep local WebHook coverage independent of the public metadata endpoint.
    if std::env::var("BLT_E2E_NETWORK").ok().as_deref() == Some("1") {
        backend.refresh_room(5440).ok();
        let info = bililiveloom_core::bili_api::fetch_room_info(5440).expect("Bilibili public room API");
        assert_eq!(info.room_id, 5440);
        assert!(!info.title.is_empty());
        assert!(!info.uname.is_empty());
        println!("room 5440 metadata: {} / {} / {}", info.uname, info.title, info.live_label());
        let _ = backend.sync_live();
    }

    // Inject a v3 recording.output.closed event at our actual receiver.
    let port: u16 = hook.address.rsplit(':').next().unwrap().split('/').next().unwrap().parse().unwrap();
    let payload = json!({
        "version": 3,
        "id": "e2e-file-closed-1",
        "type": "recording.output.closed",
        "occurredAt": chrono::Utc::now().to_rfc3339(),
        "room": {"number": 5440, "name": "测试主播", "title": "自动处理测试"},
        "data": {
            "SessionId": "e2e-session-1",
            "RelativePath": "recording.mp4",
            "FileSize": fs::metadata(&video).unwrap().len(),
            "MediaDurationSeconds": 1.0
        }
    });
    let (status, body) = webhook::post_local(format!("127.0.0.1:{port}").parse().unwrap(), bililiveloom_core::webhook::WEBHOOK_PATH, &payload).unwrap();
    assert_eq!(status, 200, "webhook reply: {body}");
    assert_eq!(body["ok"], true);

    // Wait for the automation run and its transcode task.
    let started = Instant::now();
    let mut runs = Vec::new();
    while started.elapsed() < Duration::from_secs(15) {
        runs = backend.snapshot().automation.runs;
        if runs.iter().any(|r| r.rule_id == rule.id && r.status == "success") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    let run = runs.iter().find(|r| r.rule_id == rule.id).unwrap_or_else(|| panic!("no rule run: {runs:?}"));
    assert_eq!(run.status, "success", "run failed: {run:?}");
    let task_id = run.task_id.clone().expect("rule run has task id");
    let task = wait_task(&backend, &task_id, Duration::from_secs(60));
    assert_eq!(task.status, TaskStatus::Succeeded, "automation task failed: {:?}\n{}", task.error, task.logs.join("\n"));
    assert!(task.automated);
    let out_path = task.outputs.first().expect("transcode output");
    assert!(Path::new(out_path).is_file(), "output not found: {out_path}");
    assert!(probe(&backend, Path::new(out_path)).duration_seconds.unwrap_or(0.0) > 0.5);

    // Replay the same event id: receiver returns 200 idempotently and no extra task/run appears.
    let task_count_before = backend.snapshot().tasks.len();
    let (status2, body2) = webhook::post_local(format!("127.0.0.1:{port}").parse().unwrap(), bililiveloom_core::webhook::WEBHOOK_PATH, &payload).unwrap();
    assert_eq!(status2, 200);
    assert_eq!(body2["ok"], true);
    thread::sleep(Duration::from_millis(200));
    let snap = backend.snapshot();
    assert_eq!(snap.tasks.len(), task_count_before, "duplicate webhook created a new task");
    assert_eq!(snap.automation.runs.iter().filter(|r| r.rule_id == rule.id).count(), 1);
    // The BililiveRecorder event lands in the unified recording store (the
    // legacy live store is gone): exactly one video media row for the closed
    // file, not duplicated by the replay.
    assert_eq!(
        snap.recording
            .media_files
            .iter()
            .filter(|media| {
                media.relative_path == "recording.mp4"
                    && media.kind == bililiveloom_core::recording::MediaFileKind::Video
            })
            .count(),
        1,
        "the event and its replay must produce exactly one video media row"
    );
    assert!(snap
        .recording
        .sessions
        .iter()
        .any(|session| session.room_id == 5440 && session.media_files.len() == 1));
    // Idempotency is durable as a bounded, metadata-only ledger file; the
    // removed live.json store must not be written any more.
    assert!(root.join("webhook-ledger.json").is_file(), "idempotency ledger must be persisted");
    assert!(!root.join("live.json").exists(), "legacy live.json must no longer be written");

    // Stop/restart lifecycle and removal. Rooms live in the shared managed pool.
    let stopped = backend.stop_recorder();
    assert!(!stopped.running);
    let restarted = backend.start_recorder().expect("restart recorder");
    assert!(restarted.running);
    assert!(backend.recorder_cached().rooms.iter().any(|r| r.room_id == 5440), "managed rooms should survive an engine restart");
    backend.remove_room(5440).unwrap();
    assert!(backend.recorder_cached().rooms.iter().all(|r| r.room_id != 5440));
    backend.shutdown();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn biliup_offline_auth_and_upload_validation_are_real() {
    if !enabled() {
        eprintln!("skip: set BLT_E2E=1 to run real-tool tests");
        return;
    }
    let (backend, root) = test_backend("biliup");
    let resolved = backend.resolved_tools();
    let Some(binary) = resolved.biliup else {
        eprintln!("skip: no biliup binary discovered");
        return;
    };
    let auth = bililiveloom_core::biliup::check_auth(&binary, "").expect("offline auth status");
    assert!(!auth.logged_in, "test assumes no ambient Bilibili login; remove ambient cookies.json if this is now logged in");
    assert!(auth.status == "missing" || auth.status == "expired" || !auth.status.is_empty());

    // Uploading a missing file is rejected before biliup is launched.
    let spec = UploadSpec {
        part_titles: Vec::new(),
        append_expected_parts: None,
        files: vec![root.join("missing.mp4").to_string_lossy().into()],
        title: "测试".into(), desc: String::new(), tags: "测试".into(), tid: 171, copyright: 1,
        source: String::new(), cover: String::new(), account_id: String::new(), account: String::new(), submit: "app".into(),
        dynamic: String::new(), no_reprint: false, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, dtime: 0, append_to: String::new(), append_only: false, line: String::new(), limit: 3,
            no_watermark: false,
            post: Default::default(),
        };
    assert!(tasks::preflight_upload(&binary, &spec).unwrap_err().contains("不存在"));

    // A real file without login fails closed with a useful message (not a fake success).
    let video = make_sample(&backend, &root, "未登录上传.mp4", 0.6, "mp4");
    let spec = UploadSpec { files: vec![video.to_string_lossy().into()], ..spec };
    let err = tasks::preflight_upload(&binary, &spec).unwrap_err();
    println!("unauthenticated preflight error: {err}");
    assert!(err.contains("登录"), "preflight must fail closed without login, got: {err}");
    // The new upload metadata switches + scheduled dtime are real biliup 1.5.1 options: a local
    // dry-run (no login, no upload) must accept them and report dry_run=true.
    let dry_spec = UploadSpec {
        part_titles: Vec::new(),
        append_expected_parts: None,
        files: vec![video.to_string_lossy().into()],
        title: "干跑测试".into(), desc: "本地干跑".into(), tags: "录播".into(), tid: 171, copyright: 1,
        source: String::new(), cover: String::new(), account_id: String::new(), account: String::new(), submit: "app".into(),
        dynamic: "今晚八点直播".into(), no_reprint: true, only_self: true, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false,
        dtime: chrono::Utc::now().timestamp() + 24 * 3600,
        append_to: String::new(),
        append_only: false,
        line: "tx".into(),
        limit: 5,
            no_watermark: false,
            post: Default::default(),
        };
    let args = bililiveloom_core::biliup::upload_args(&dry_spec, true).expect("dry-run args");
    let output = Command::new(&binary).args(&args).output().expect("run biliup dry-run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "biliup dry-run failed: {stdout}\n{stderr}");
    let envelope = bililiveloom_core::biliup::parse_envelope(&stdout).expect("dry-run JSON envelope");
    assert_eq!(envelope.get("success").and_then(|v| v.as_bool()), Some(true), "{stdout}");
    assert!(stdout.contains("\"dry_run\":true"), "dry-run marker missing: {stdout}");
    println!("biliup dry-run accepted --dynamic/--no-reprint/--is-only-self/--dtime: {}", stdout.lines().last().unwrap_or(""));
    // Appending a new part to an existing video is a different real CLI branch:
    // metadata is intentionally ignored, and no network/login is needed for dry-run.
    let mut append_spec = dry_spec.clone();
    append_spec.append_to = "BV1GJ411x7h7".into();
    append_spec.append_only = true;
    append_spec.title = String::new();
    append_spec.dtime = -1;
    append_spec.dynamic = "ignored in append mode".into();
    bililiveloom_core::models::validate_spec(&bililiveloom_core::models::TaskSpec::Upload(append_spec.clone())).expect("append spec validation ignores new-post metadata");
    let append_args = bililiveloom_core::biliup::upload_args(&append_spec, true).expect("append dry-run args");
    let output = Command::new(&binary).args(&append_args).output().expect("run biliup append dry-run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "biliup append dry-run failed: {stdout}\n{stderr}");
    let envelope = bililiveloom_core::biliup::parse_envelope(&stdout).expect("append dry-run JSON envelope");
    assert_eq!(envelope.get("success").and_then(|v| v.as_bool()), Some(true), "{stdout}");
    assert!(stdout.contains("\"dry_run\":true") && stdout.contains("video.append"), "append dry-run envelope unexpected: {stdout}");
    assert!(!append_args.iter().any(|a| a == "--title" || a == "--dtime" || a == "--cover"), "append mode leaked new-submission flags: {append_args:?}");
    println!("biliup dry-run accepted video append target+file: {}", stdout.lines().last().unwrap_or(""));
    // Real local `video precheck` (no login/online): valid metadata passes and
    // a 13th tag is rejected via data.valid=false despite CLI exit code 0.
    let precheck_spec = UploadSpec {
        part_titles: Vec::new(),
        append_expected_parts: None,
        files: dry_spec.files.clone(), title: "干跑测试".into(), desc: "本地预检".into(),
        tags: "录播,测试".into(), tid: 171, copyright: 1, source: String::new(),
        cover: String::new(), account_id: String::new(), account: String::new(), submit: "app".into(),
        dynamic: String::new(), no_reprint: false, only_self: false, dolby: false, hires: false, up_selection_reply: false, up_close_reply: false, up_close_danmu: false, dtime: 0,
        append_to: String::new(), append_only: false, line: String::new(), limit: 3,
            no_watermark: false,
            post: Default::default(),
        };
    let precheck_cli = |spec: &UploadSpec| -> (String, String, Option<i32>) {
        let args = bililiveloom_core::biliup::precheck_args(spec, false).expect("precheck args");
        let out = Command::new(&binary).args(&args).output().expect("run biliup video precheck");
        (String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned(), out.status.code())
    };
    let (stdout, stderr, code) = precheck_cli(&precheck_spec);
    let message = bililiveloom_core::biliup::format_precheck(&stdout, &stderr, code).expect("local precheck should pass");
    assert!(message.contains("biliup 视频预检通过"), "{message}");
    println!("biliup local video precheck: {message}");
    let mut too_many_tags = precheck_spec.clone();
    too_many_tags.tags = (1..=13).map(|i| format!("标签{i}")).collect::<Vec<_>>().join(",");
    let (stdout, stderr, code) = precheck_cli(&too_many_tags);
    let err = bililiveloom_core::biliup::format_precheck(&stdout, &stderr, code).expect_err("13 tags must be rejected by precheck");
    assert!(err.contains("12 个上限"), "unexpected precheck error: {err}");
    println!("biliup local video precheck rejected 13 tags: {err}");
    backend.shutdown();
    let _ = fs::remove_dir_all(&root);
}

/// Opt-in network E2E: downloads a short, public Bilibili music video at low
/// quality through biliup and asserts the queue verified a real output file.
#[test]
fn biliup_real_bilibili_download_is_verified() {
    if !enabled() || std::env::var("BLT_E2E_NETWORK").ok().as_deref() != Some("1") {
        eprintln!("skip: set BLT_E2E=1 and BLT_E2E_NETWORK=1 to allow the public Bilibili download");
        return;
    }
    let (backend, root) = test_backend("download");
    let out_dir = root.join("下载 成片");
    fs::create_dir_all(&out_dir).unwrap();
    let task = backend.add_task(TaskSpec::Download(DownloadSpec {
        url: "https://www.bilibili.com/video/BV1GJ411x7h7".into(),
        output_dir: out_dir.to_string_lossy().into(),
        account_id: ANONYMOUS_ACCOUNT_ID.into(),
        account: String::new(),
        quality: "360p".into(),
        all_pages: false,
        audio_only: false,
        cover_only: false,
        subtitle_only: false,
        subtitle_lang: String::new(),
        pages: String::new(),
    })).unwrap();
    let done = wait_task(&backend, &task.id, Duration::from_secs(180));
    assert_eq!(done.status, TaskStatus::Succeeded, "download failed: {:?}\n{}", done.error, done.logs.join("\n"));
    assert!(!done.outputs.is_empty(), "download reported success but produced no verified file");
    let first = Path::new(&done.outputs[0]);
    assert!(first.is_file());
    assert!(fs::metadata(first).unwrap().len() > 1_000_000);
    let info = probe(&backend, first);
    assert_eq!(info.video_codec, "h264");
    assert!(info.duration_seconds.unwrap_or(0.0) > 150.0);
    println!("downloaded & verified: {} ({})", first.display(), human_size(fs::metadata(first).unwrap().len()));

    // Cover-only is a separate biliup mode added in 0.2. It must verify a real
    // non-empty image output rather than expecting a playable video.
    let cover_dir = root.join("封面 下载");
    fs::create_dir_all(&cover_dir).unwrap();
    let cover_task = backend.add_task(TaskSpec::Download(DownloadSpec {
        url: "https://www.bilibili.com/video/BV1GJ411x7h7".into(),
        output_dir: cover_dir.to_string_lossy().into(),
        account_id: ANONYMOUS_ACCOUNT_ID.into(),
        account: String::new(),
        quality: "best".into(),
        all_pages: false,
        audio_only: false,
        cover_only: true,
        subtitle_only: false,
        subtitle_lang: String::new(),
        pages: String::new(),
    })).unwrap();
    let cover_done = wait_task(&backend, &cover_task.id, Duration::from_secs(60));
    assert_eq!(cover_done.status, TaskStatus::Succeeded, "cover-only failed: {:?}\n{}", cover_done.error, cover_done.logs.join("\n"));
    let cover_path = Path::new(cover_done.outputs.first().expect("cover output"));
    let cover_bytes = fs::read(cover_path).unwrap();
    assert!(cover_bytes.len() > 10_000);
    assert_eq!(&cover_bytes[..2], &[0xff, 0xd8], "cover-only should output a JPEG");
    println!("cover-only verified: {} ({})", cover_path.display(), human_size(cover_bytes.len() as u64));
    backend.shutdown();
    let _ = fs::remove_dir_all(&root);
}

/// Opt-in network E2E for Bilibili series/season subscriptions. It verifies the
/// real public listing APIs, metadata validation, baseline scanning (records
/// existing BVIDs without downloading), and idempotent repeat scans.
#[test]
fn bilibili_subscription_metadata_and_baseline_are_real() {
    if !enabled() || std::env::var("BLT_E2E_NETWORK").ok().as_deref() != Some("1") {
        eprintln!("skip: set BLT_E2E=1 and BLT_E2E_NETWORK=1 to allow public Bilibili subscription requests");
        return;
    }
    let (backend, root) = test_backend("subscriptions");
    let samples = [
        ("https://space.bilibili.com/2132180406/lists/576913?type=season", "season", 2132180406_u64, 576913_u64),
        ("https://space.bilibili.com/1891335475/lists/5157111?type=series", "series", 1891335475_u64, 5157111_u64),
    ];
    for (url, kind, mid, sub_id) in samples {
        let sub = backend.add_subscription(url, "360p", "", ANONYMOUS_ACCOUNT_ID).expect("subscription metadata should resolve");
        assert_eq!(sub.kind, kind);
        assert_eq!(sub.mid, mid);
        assert_eq!(sub.sub_id, sub_id);
        assert!(!sub.name.trim().is_empty());
        assert!(!sub.baseline_done);
        assert!(backend.add_subscription(url, "360p", "", ANONYMOUS_ACCOUNT_ID).is_err(), "duplicate subscription must be rejected");
        let baseline = backend.check_subscription(&sub.id).expect("baseline scan");
        assert!(baseline.error.is_none(), "baseline error: {:?}", baseline.error);
        assert!(baseline.baseline, "first scan must only build a baseline");
        assert!(baseline.listed > 0, "sample listing should not be empty");
        assert!(baseline.new_ids.is_empty());
        assert!(baseline.queued_task_ids.is_empty(), "baseline must not download old videos");
        let stored = backend.snapshot().subscriptions.into_iter().find(|s| s.id == sub.id).unwrap();
        assert!(stored.baseline_done);
        assert!(!stored.seen.is_empty());
        assert!(stored.last_checked.is_some());
        assert!(stored.last_error.is_none());
        let again = backend.check_subscription(&sub.id).expect("repeat scan");
        assert!(!again.baseline);
        assert!(again.queued_task_ids.is_empty(), "repeat scan must not queue already-seen videos");
        assert!(again.new_ids.is_empty());
        assert!(again.error.is_none(), "repeat scan error: {:?}", again.error);
        println!("subscription {} verified: {} listed, {} BVIDs recorded", kind, baseline.listed, stored.seen.len());
    }
    assert!(backend.snapshot().tasks.iter().all(|t| t.status == TaskStatus::Queued || t.status.is_terminal()));
    assert!(backend.snapshot().tasks.is_empty(), "baseline scans must not create download tasks");
    backend.shutdown();
    let _ = fs::remove_dir_all(&root);
}
