//! Pure planning tests. Fixtures intentionally do not exist: even a complete
//! plan should not create output folders, run an editor, or consult a service.
use super::*;
use std::path::Path;

fn flow() -> Flow {
    let mut flow = Flow::new("本地样例");
    flow.targets.push(Target {
        source: "ffmpeg_internal".into(),
        room_id: 101,
    });
    flow
}

fn segments() -> [Segment; 2] {
    [
        Segment::example("录制/第一段.flv", true),
        Segment::example("录制/第二段.flv", true),
    ]
}

fn task_mut(step: &mut Step) -> &mut TaskSpec {
    let Action::Task(task) = &mut step.action else {
        panic!("expected a media task")
    };
    task
}

fn prepare(step: &Step, results: &Results, input: &[Segment]) -> Result<Planned, String> {
    step.prepare(results, input, 101, Path::new("未创建/输出"), true, None)
}

#[test]
fn simulates_all_twelve_tools_and_notifications_without_touching_files() {
    let root = std::env::temp_dir().join(format!("BLLL-流程模拟-{}", new_id()));
    let input = segments();
    assert!(!root.exists());
    for kind in TaskKind::ALL.into_iter().map(Some).chain([None]) {
        let mut f = flow();
        f.add(kind);
        let step = &mut f.steps[0];
        if kind.is_some() {
            match task_mut(step) {
                TaskSpec::Sync(s) => s.destination = "本地归档/{room}".into(),
                TaskSpec::Webdav(s) => {
                    s.base_url = "https://example.invalid/archive".into();
                    s.remote_dir = "room-{room}".into();
                }
                TaskSpec::Download(s) => {
                    s.url = "https://www.bilibili.com/video/BV1GJ411x7h7".into();
                    s.output_dir = "下载".into();
                }
                TaskSpec::Upload(s) => {
                    s.tid = 171;
                    s.copyright = 1;
                    s.submit = "app".into();
                    s.part_titles = vec!["片段 {index} {stem}".into()];
                }
                TaskSpec::Clip(_) => step.clip_project = "不存在/{stem}-proj.llc".into(),
                _ => {}
            }
        }
        let copy = f.clone();
        let plan = f
            .simulate(101, &input, &root)
            .unwrap_or_else(|err| panic!("{kind:?}: {err}"));
        assert_eq!(plan.len(), 1);
        let Planned::Start(actions) = prepare(&f.steps[0], &Results::new(), &input).unwrap() else {
            panic!()
        };
        assert!(actions.iter().all(|action| action.kind() == kind));
        let single = matches!(
            kind,
            None | Some(TaskKind::Merge | TaskKind::Sync | TaskKind::Webdav | TaskKind::Download | TaskKind::Upload)
        );
        assert_eq!(actions.len(), if single { 1 } else { 2 }, "{kind:?}");
        let external = matches!(kind, Some(TaskKind::Download | TaskKind::Upload | TaskKind::Webdav));
        assert_eq!(f.local(), !external);
        if external {
            assert!(
                f.steps[0]
                    .prepare(&Results::new(), &input, 101, &root, false, None)
                    .is_err()
            );
        }
        assert_eq!(f, copy);
        assert!(!root.exists());
    }
}

#[test]
fn reorder_and_save_keep_producer_identity_while_deletion_and_cycles_are_rejected() {
    let mut f = flow();
    let convert = f.add(Some(TaskKind::DanmakuConvert));
    let burn = f.add(Some(TaskKind::Burn));
    let clip = f.add(Some(TaskKind::Clip));
    let notify = f.add(None);
    f.steps.reverse();
    let mut restored: Flow = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
    assert_eq!(restored.order().unwrap(), vec![3, 2, 1, 0]);
    assert_eq!(
        restored.step(&burn).unwrap().inputs,
        vec![Input::Video, Input::Output(convert.clone())]
    );
    assert_eq!(restored.step(&clip).unwrap().inputs, vec![Input::Output(burn)]);
    assert_eq!(restored.step(&notify).unwrap().after, vec![clip]);
    restored.simulate(101, &segments(), Path::new("示例")).unwrap();
    restored.steps[3].after.push(notify);
    assert!(restored.order().unwrap_err().contains("循环"));
    restored.steps.pop();
    assert!(restored.order().unwrap_err().contains("删除"));
    let duplicate = f.steps[0].clone();
    f.steps.push(duplicate);
    assert!(f.order().is_err());
}

#[test]
fn catches_type_and_cardinality_mismatches_before_dispatch() {
    let mut f = flow();
    let audio = f.add(Some(TaskKind::AudioExtract));
    f.add(Some(TaskKind::Burn));
    f.steps[1].inputs[0] = Input::Output(audio);
    assert!(f.order().is_err());
    f.steps[1].inputs = vec![Input::Video, Input::File("字幕.mp4".into())];
    assert!(f.order().is_err());
    f.steps[1].inputs.pop();
    assert!(f.order().is_err());
    f.steps[1].inputs.push(Input::File("固定.ass".into()));
    f.order().unwrap();
    assert!(prepare(&f.steps[1], &Results::new(), &segments()).is_err());
    f.steps[1].inputs[1] = Input::Xml;
    let Planned::Start(actions) = prepare(&f.steps[1], &Results::new(), &segments()).unwrap() else {
        panic!()
    };
    for (job, input) in actions.iter().zip(segments()) {
        let Action::Task(task) = job else { panic!() };
        let TaskSpec::Burn(spec) = task.as_ref() else { panic!() };
        assert_eq!(spec.input, input.video);
        assert_eq!(Some(&spec.subtitle), input.xml.as_ref());
    }
}

#[test]
fn gates_wait_for_dependencies_and_only_consume_available_outputs_in_slot_order() {
    let mut f = flow();
    let a = f.add(Some(TaskKind::Clip));
    let b = f.add(Some(TaskKind::Transcode));
    f.steps[1].inputs = vec![Input::Video];
    f.add(Some(TaskKind::Merge));
    let merge = &mut f.steps[2];
    merge.inputs = vec![
        Input::Output(b.clone()),
        Input::File("过场.mp4".into()),
        Input::Output(a.clone()),
    ];
    let mut results = Results::new();
    results.insert(b.clone(), Outcome::Success(vec!["B2.mp4".into(), "B1.mp4".into()]));
    assert!(prepare(merge, &results, &segments()).is_err());
    results.insert(a.clone(), Outcome::Success(vec!["A.mp4".into()]));
    let Planned::Start(actions) = prepare(merge, &results, &segments()).unwrap() else {
        panic!()
    };
    let Action::Task(job) = &actions[0] else { panic!() };
    let TaskSpec::Merge(spec) = job.as_ref() else { panic!() };
    assert_eq!(spec.inputs, ["B2.mp4", "B1.mp4", "过场.mp4", "A.mp4"]);
    results.insert(a.clone(), Outcome::Failed("模拟失败".into()));
    assert!(matches!(prepare(merge, &results, &segments()), Ok(Planned::Skip(_))));
    merge.gate = Gate::Any;
    let Planned::Start(actions) = prepare(merge, &results, &segments()).unwrap() else {
        panic!()
    };
    let Action::Task(job) = &actions[0] else { panic!() };
    let TaskSpec::Merge(spec) = job.as_ref() else { panic!() };
    assert_eq!(spec.inputs, ["B2.mp4", "B1.mp4", "过场.mp4"]);
    f.add(None);
    let notify = &mut f.steps[3];
    notify.after = vec![a.clone(), b];
    notify.gate = Gate::Failure;
    assert!(matches!(prepare(notify, &results, &segments()), Ok(Planned::Start(_))));
    results.insert(a, Outcome::Skipped("无弹幕".into()));
    assert!(matches!(prepare(notify, &results, &segments()), Ok(Planned::Skip(_))));
    notify.gate = Gate::Finished;
    assert!(matches!(prepare(notify, &results, &segments()), Ok(Planned::Start(_))));
}

#[test]
fn xml_and_no_xml_branches_are_mutually_exclusive_for_incomplete_batches() {
    let mut f = flow();
    f.add(Some(TaskKind::Burn));
    f.steps[0].gate = Gate::WithXml;
    f.add(Some(TaskKind::Transcode));
    f.steps[1].inputs = vec![Input::Video];
    f.steps[1].gate = Gate::WithoutXml;
    let mut files = segments();
    for complete in [true, false] {
        if !complete {
            files[1].xml = None;
        }
        let plan = f.simulate(101, &files, Path::new("示例")).unwrap();
        assert_eq!(plan[0].contains("跳过"), !complete);
        assert_eq!(plan[1].contains("跳过"), complete);
    }
}

#[test]
fn colliding_output_templates_and_empty_or_invalid_targets_are_rejected() {
    let mut f = flow();
    f.add(Some(TaskKind::Transcode));
    f.add(Some(TaskKind::Clip));
    f.steps[1].inputs = vec![Input::Video];
    let TaskSpec::Transcode(a) = task_mut(&mut f.steps[0]) else {
        panic!()
    };
    a.output = "{stem}-重复.mp4".into();
    let TaskSpec::Clip(b) = task_mut(&mut f.steps[1]) else {
        panic!()
    };
    b.output = "{stem}-重复.mp4".into();
    assert!(
        f.simulate(101, &segments(), Path::new("示例"))
            .unwrap_err()
            .contains("重名")
    );
    f.targets[0].room_id = 0;
    assert!(f.order().is_err());
    f.targets.clear();
    assert!(f.order().is_err());
}

#[test]
fn source_room_title_and_size_are_checked_together_at_exact_boundaries() {
    let mut f = flow();
    f.add(None);
    f.title_filter = " 直播 ".into();
    f.minimum_mib = 2;
    for (source, _) in SOURCES {
        f.targets[0].source = source.into();
        assert!(f.order().is_ok());
        assert!(f.matches(source, 101, "周五直播", 2 << 20));
        assert!(!f.matches("unbound", 101, "周五直播", 2 << 20));
        assert!(!f.matches(source, 102, "周五直播", 2 << 20));
        assert!(!f.matches(source, 101, "周五", 2 << 20));
        assert!(!f.matches(source, 101, "周五直播", (2 << 20) - 1));
    }
    f.window = Some(DailyWindow { start: 1380, end: 60 });
    f.order().unwrap();
    for (start, end) in [(0, 0), (1440, 60), (60, 1440)] {
        f.window = Some(DailyWindow { start, end });
        assert!(f.order().is_err());
    }
}
