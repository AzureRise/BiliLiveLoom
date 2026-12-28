//! Real FLV repair checks. The embedded-engine task path is covered by
//! `native_engine_host`; this file exercises the mesio CLI path when the
//! development mesio binary is discoverable. Without mesio it skips cleanly,
//! like the other optional-engine integration tests.

use bililiveloom_core::models::*;
use bililiveloom_core::{Backend, fsutil, tools};
use std::path::PathBuf;
use std::time::{Duration, Instant};

fn workspace_file(relative: &str) -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(relative)
}

fn wait_task(backend: &Backend, id: &str, timeout: Duration) -> TaskSnapshot {
    let started = Instant::now();
    loop {
        if let Some(task) = backend.snapshot().tasks.into_iter().find(|task| task.id == id) {
            if task.status.is_terminal() {
                return task;
            }
        }
        assert!(
            started.elapsed() < timeout,
            "repair task {id} did not finish in {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn mesio_repair_task_publishes_flv_when_mesio_is_available() {
    let settings = Settings::default();
    if tools::resolve(&settings).mesio.is_none() {
        eprintln!("skipped: mesio CLI not available");
        return;
    }
    let root = std::env::temp_dir().join(format!(
        "blt-mesio-repair-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let mut settings = Settings::for_dir(&root);
    settings.auto_start_webhook = false;
    fsutil::write_json(&root.join("settings.json"), &settings).unwrap();
    let backend = Backend::open(&root).unwrap();
    let input = workspace_file("native/fixtures/tiny.flv");
    let output = root.join("mesio-repaired.flv");
    let task = backend
        .add_task(TaskSpec::Repair(RepairSpec {
            input: input.to_string_lossy().into_owned(),
            output: output.to_string_lossy().into_owned(),
            overwrite: false,
            engine: RepairEngine::Mesio,
        }))
        .unwrap();
    let finished = wait_task(&backend, &task.id, Duration::from_secs(60));
    assert_eq!(
        finished.status,
        TaskStatus::Succeeded,
        "mesio repair failed: {:?}\n{}",
        finished.error,
        finished.logs.join("\n")
    );
    let bytes = std::fs::read(&output).unwrap();
    assert!(bytes.len() > 3);
    assert_eq!(&bytes[..3], b"FLV");
    assert!(!finished.outputs.is_empty());
    backend.shutdown();
    let _ = std::fs::remove_dir_all(&root);
}
