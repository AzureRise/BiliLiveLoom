use super::*;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(content: &str) -> (Fixture, PathBuf, Video) {
    let dir = std::env::temp_dir().join(format!("BLLL 切片 {}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("来源 视频.mp4");
    fs::write(&path, b"offline fixture").unwrap();
    let source = adjacent(&path);
    fs::write(&source, content).unwrap();
    let video = Video {
        file: FileIdentity::read(&path).unwrap(),
        duration_us: 40_000_000,
        video_tracks: 1,
        audio_tracks: 2,
        subtitle_tracks: 0,
    };
    (Fixture(dir), source, video)
}

#[test]
fn v1_extensions_follow_segment_ids_and_original_cannot_be_replaced() {
    let text = r#"{
        version:1, mediaFileName:'来源 视频.mp4', // 合作端字段
        extra:{note:'保留'}, subtitles:[{index:0,content:'弹幕'},{index:null,content:'全局'}],
        cutSegments:[{start:0,end:10.000001,name:'开场',tags:{类型:'中文'},zoom:3},{start:15,end:20},],
    }"#;
    let (dir, source, video) = fixture(text);
    let mut p = Project::load(&source).unwrap();
    assert_eq!(p.nearby_video().unwrap(), video.file.path);
    assert_eq!(p.segments[0].end_us, Some(10_000_001));
    p.segments.swap(0, 1);
    assert!(p.save_copy(&source, &video.file.path, false).is_err());
    assert_eq!(fs::read_to_string(&source).unwrap(), text);
    let out = dir.0.join("copy.llc");
    p.save_copy(&out, &video.file.path, false).unwrap();
    let copy = Project::load(&out).unwrap();
    assert_eq!(copy.version, 2);
    assert_eq!(copy.extra["subtitles"][0]["index"], 1);
    assert!(copy.extra["subtitles"][1]["index"].is_null());
    assert_eq!(copy.extra["extra"]["note"], "保留");
    assert_eq!(copy.segments[1].extra["zoom"], 3);
    assert!(copy.segments[1].tags.contains("中文"));
    p.segments.pop();
    assert!(p.save_copy(&dir.0.join("broken.llc"), &video.file.path, false).is_err());
    p.save_copy(&dir.0.join("public.llc"), &video.file.path, true).unwrap();
}

#[test]
fn v2_order_markers_overlap_copy_and_exact_boundaries() {
    let (dir, source, video) = fixture(
        r#"{
        version:2,mediaFileName:'来源 视频.mp4',cutSegments:[
        {start:0,end:10,name:'First'}, {start:20,end:30,name:'Second'},
        {start:12,name:'marker'}, {start:9.123456,end:12.000001,name:'../../bad'},],
    }"#,
    );
    let mut p = Project::load(&source).unwrap();
    let out = dir.0.join("结果.mp4");
    let quick = p.plan(&video, &out, None).unwrap();
    assert_eq!(quick.len(), 3);
    assert!(
        quick
            .iter()
            .all(|s| !s.overwrite && s.encode.is_none() && Path::new(&s.output).parent() == Some(dir.0.as_path()))
    );
    assert_eq!(quick[1].start_seconds, 20.0);
    let exact = p.plan(&video, &out, Some(Default::default())).unwrap();
    let args = crate::ffmpeg::build_clip_args(&exact[2], &out).unwrap().join(" ");
    assert!(args.contains("-ss 9.123456") && args.contains("-t 2.876545"), "{args}");
    assert!(args.contains("-map 0:v:0 -map 0:a:0?"));
    p.segments[0].end_us = Some(40_000_001);
    assert!(p.plan(&video, &out, None).is_err());
    p.segments[0].enabled = false;
    assert_eq!(p.plan(&video, &out, None).unwrap().len(), 2);
    fs::write(&video.file.path, b"replaced media").unwrap();
    assert!(p.plan(&video, &out, None).is_err());
}

#[test]
fn missing_media_same_name_external_change_and_bad_intervals() {
    let text = "{version:2,mediaFileName:'missing.mp4',cutSegments:[{start:1,end:5}]}";
    let (_dir, source, _video) = fixture(text);
    let p = Project::load(&source).unwrap();
    assert!(p.nearby_video().is_none());
    assert!(!p.changed());
    fs::write(&source, text.replace("end:5", "end:6")).unwrap();
    assert!(p.changed());
    for bad in [
        "{start:-1,end:4}",
        "{start:5,end:4}",
        "{start:2,end:2}",
        "{start:NaN}",
        "{end:Infinity}",
    ] {
        fs::write(&source, text.replace("{start:1,end:5}", bad)).unwrap();
        assert!(Project::load(&source).is_err(), "{bad}");
    }
    assert!(check_depth(&"[".repeat(100)).is_err());
}

#[test]
#[ignore = "requires local FFmpeg + FFprobe in BLLL_CLIP_TEST_TOOLS"]
fn offline_vfr_two_audio_tracks_quick_exact_and_ordered_merge() {
    let tools = PathBuf::from(std::env::var_os("BLLL_CLIP_TEST_TOOLS").unwrap());
    let exe = |name: &str| tools.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    let probe = exe("ffprobe");
    let run = |args: Vec<String>| {
        let mut command = Command::new(exe("ffmpeg"));
        command.args(args);
        let (outcome, _, err) = process::capture(command).unwrap();
        assert!(outcome.success, "{err}");
    };
    let (dir, source, _) = fixture(
        r#"{
        version:2,mediaFileName:'双轨 视频.mp4',
        cutSegments:[{start:1.3125,end:2.9375},{start:2.35,end:4.5},{start:3.0},{start:0,end:1}],
    }"#,
    );
    let input = dir.0.join("双轨 视频.mp4");
    let mut generate: Vec<_> = [
        "-v",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=160x96:rate=24:duration=6",
        "-f",
        "lavfi",
        "-i",
        "anullsrc=cl=stereo:r=48000:d=6",
        "-map",
        "0:v",
        "-map",
        "1:a",
        "-map",
        "1:a",
        "-vf",
        "select='if(lt(t,2),1,not(mod(n,2)))'",
        "-fps_mode",
        "vfr",
        "-c:v",
        "libx264",
        "-threads",
        "1",
        "-g",
        "48",
        "-c:a",
        "aac",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    generate.push(input.to_string_lossy().into_owned());
    run(generate);
    let project = Project::load(&source).unwrap();
    let video = Video::probe(&probe, &input).unwrap();
    assert_eq!(video.audio_tracks, 2);
    for precise in [false, true] {
        let output = dir.0.join(if precise { "exact.mp4" } else { "quick.mp4" });
        let specs = project
            .plan(&video, &output, precise.then(EncodeOptions::default))
            .unwrap();
        assert_eq!(specs.len(), 3);
        let mut files = Vec::new();
        let mut expected = 0.;
        for spec in specs {
            let target = Path::new(&spec.output);
            run(crate::ffmpeg::build_clip_args(&spec, target).unwrap());
            let produced = Video::probe(&probe, target).unwrap();
            assert_eq!((produced.video_tracks, produced.audio_tracks), (1, 1));
            let actual = seconds(produced.duration_us);
            let requested = spec.duration_seconds.unwrap();
            eprintln!(
                "precise={precise} start={} requested={requested} actual={actual}",
                spec.start_seconds
            );
            if precise {
                assert!((actual - requested).abs() < 0.2);
            }
            expected += actual;
            files.push(spec.output);
        }
        let list = dir.0.join("concat.txt");
        fs::write(
            &list,
            files
                .iter()
                .map(|name| format!("file '{}'\n", name.replace('\\', "/").replace('\'', "'\\''")))
                .collect::<String>(),
        )
        .unwrap();
        let encode = crate::tasks::check_merge_compatibility(&probe, &files)
            .is_err()
            .then(EncodeOptions::default);
        let merge = crate::MergeSpec {
            inputs: files,
            output: output.to_string_lossy().into_owned(),
            encode,
            overwrite: false,
        };
        run(crate::ffmpeg::build_merge_args(&merge, &list, &output).unwrap());
        let merged = Video::probe(&probe, &output).unwrap();
        assert!((seconds(merged.duration_us) - expected).abs() < 0.25);
        video.file.verify().unwrap();
        let project_path = adjacent(&output);
        project.save_copy(&project_path, &output, false).unwrap();
        let mut flow = crate::flows::Flow::new("切片验证");
        flow.add(Some(crate::TaskKind::Clip));
        let step = &mut flow.steps[0];
        step.clip_project = "{stem}-proj.llc".into();
        let inputs = vec![output.to_string_lossy().into_owned()];
        let actions = crate::flows::render::render(step, &inputs, 42, &inputs, &dir.0, false, Some(&probe)).unwrap();
        assert_eq!(actions.len(), 3);
        fs::write(project_path, b"external change").unwrap();
        let crate::flows::Action::Task(second) = &actions[1] else {
            panic!()
        };
        assert!(matches!(second.as_ref(), TaskSpec::Clip(c) if c.start_seconds == 2.35));
    }
}
