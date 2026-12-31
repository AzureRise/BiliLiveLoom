//! Volatile task fields. State transitions still persist the complete queue and
//! advance the structural revision. A cursor belongs to the reader, so a second
//! window (or a slow reader) cannot consume another reader's changes.

use super::{lock, AppSnapshot, AtomicU64, Backend, Duration, Instant, Mutex, Ordering};

#[derive(Default)]
pub(super) struct TaskUpdates {
    revision: AtomicU64,
    changes: Mutex<Changes>,
}

#[derive(Default)]
struct Changes {
    // One pair of stamps per queue slot (the queue is capped at 300), regardless
    // of how many lines or progress events workers have produced.
    slots: Vec<Stamps>,
    last_wake: Option<Instant>,
}

#[derive(Default)]
struct Stamps {
    progress: u64,
    logs: u64,
}

pub(super) enum Field {
    Progress,
    Logs,
}

impl TaskUpdates {
    /// Called with the task lock held. The caller wakes the UI after unlocking.
    pub(super) fn mark(&self, index: usize, field: Field) -> bool {
        let mut changes = lock(&self.changes);
        if index >= changes.slots.len() {
            changes.slots.resize_with(index + 1, Stamps::default);
        }
        let next = self.revision.load(Ordering::Relaxed) + 1;
        match field {
            Field::Progress => changes.slots[index].progress = next,
            Field::Logs => changes.slots[index].logs = next,
        }
        self.revision.store(next, Ordering::Release);

        // The desktop also ticks every second while tasks are active, picking
        // up the tail of a burst. Completion wakes it immediately via bump().
        let now = Instant::now();
        if changes
            .last_wake
            .is_some_and(|t| now.duration_since(t) < Duration::from_millis(100))
        {
            return false;
        }
        changes.last_wake = Some(now);
        true
    }
}

impl Backend {
    /// Capture before copying a full snapshot so changes during the copy are
    /// replayed on the next refresh, never silently acknowledged.
    pub fn task_update_revision(&self) -> u64 {
        self.inner.task_updates.revision.load(Ordering::Acquire)
    }

    /// Patch only volatile fields. Call snapshot() instead on a structural
    /// revision change. Both writers and readers lock tasks before changes.
    pub fn apply_task_updates(&self, snapshot: &mut AppSnapshot, seen: &mut u64) -> bool {
        if self.task_update_revision() == *seen {
            return false;
        }
        let state = lock(&self.inner.tasks);
        let changes = lock(&self.inner.task_updates.changes);
        let mut changed = false;
        for ((stamp, source), target) in changes
            .slots
            .iter()
            .zip(&state.tasks)
            .zip(&mut snapshot.tasks)
        {
            if stamp.progress.max(stamp.logs) <= *seen {
                continue;
            }
            // Removal, insertion and status transitions always bump the full
            // snapshot. Don't patch a reused slot while that bump is in flight.
            if source.id != target.id || source.status != target.status {
                continue;
            }
            if stamp.progress > *seen {
                target.progress = source.progress;
                target.stage.clone_from(&source.stage);
            }
            if stamp.logs > *seen {
                target.logs.clone_from(&source.logs);
            }
            changed = true;
        }
        *seen = self.task_update_revision();
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    fn fixture() -> (Backend, Vec<String>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("loom-task-updates-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::for_dir(&dir);
        settings.auto_start_webhook = false;
        write_json(&settings_path(&dir), &settings).unwrap();
        let b = Backend::open(&dir).unwrap();
        b.set_queue_paused(true);
        let mut ids = Vec::new();
        {
            let mut state = lock(&b.inner.tasks);
            for _ in 0..8 {
                let mut t = TaskSnapshot::new(TaskSpec::Repair(RepairSpec::default()), false);
                t.status = TaskStatus::Running;
                t.stage = "处理".into();
                ids.push(t.id.clone());
                state.tasks.push(t);
            }
            b.inner.persist_tasks(&state);
        }
        (b, ids, dir)
    }

    fn history(b: &Backend) {
        let mut store = recording::RecordingStore::default();
        store.sessions = (0..10_000)
            .map(|i| recording::LiveSession {
                id: format!("history-{i}"),
                state: recording::LiveSessionState::Ended,
                ..Default::default()
            })
            .collect();
        *lock(&b.inner.recording_store) = Some(store);
        lock(&b.inner.upload_records).records = (0..500)
            .map(|i| crate::upload_records::UploadRecord {
                id: format!("upload-{i}"),
                ..Default::default()
            })
            .collect();
    }

    #[test]
    fn thousand_reports_skip_history_and_queue_writes_until_finish() {
        let (b, ids, dir) = fixture();
        history(&b);
        let wakes = Arc::new(AtomicU64::new(0));
        let calls = wakes.clone();
        b.set_notifier(move || {
            calls.fetch_add(1, Ordering::Relaxed);
        });
        let mut seen = b.task_update_revision();
        let mut snapshot = b.snapshot();
        let sessions = snapshot.recording.sessions.as_ptr();
        let uploads = snapshot.upload_records.as_ptr();
        let path = tasks_path(&dir);
        let before = fs::read(&path).unwrap();
        let start = Instant::now();
        let mut samples = Vec::new();
        for tick in 1..=125 {
            for (i, id) in ids.iter().enumerate() {
                let fraction = tick as f64 / 125.0;
                b.inner.progress_task(id, fraction, "处理");
                let now = Instant::now();
                assert_eq!(b.revision(), snapshot.revision);
                assert!(b.apply_task_updates(&mut snapshot, &mut seen));
                samples.push(now.elapsed());
                assert_eq!(snapshot.tasks[i].progress, fraction);
            }
        }
        let elapsed = start.elapsed();
        let calls = wakes.load(Ordering::Relaxed);
        assert!((1..=1 + elapsed.as_millis() as u64 / 100).contains(&calls));
        samples.sort_unstable();
        eprintln!("K2 incremental: 1000 updates, full snapshots=0, writes=0, wakes={calls}, patch p50={:?}, p95={:?}", samples[500], samples[950]);
        assert_eq!(seen, 1000);
        assert_eq!(snapshot.recording.sessions.as_ptr(), sessions);
        assert_eq!(snapshot.upload_records.as_ptr(), uploads);
        assert!(!b.apply_task_updates(&mut snapshot, &mut seen));
        b.inner.progress_task(&ids[0], 0.5, "收尾");
        for i in 0..201 {
            b.inner.log_task(&ids[0], &format!("日志 {i}"));
        }
        assert!(b.apply_task_updates(&mut snapshot, &mut seen));
        assert_eq!(snapshot.tasks[0].stage, "收尾");
        assert_eq!(snapshot.tasks[0].progress, 1.0);
        assert_eq!(snapshot.tasks[0].logs.len(), 141);
        assert_eq!(snapshot.tasks[0].logs.last().unwrap(), "日志 200");
        assert_eq!(b.revision(), snapshot.revision);
        assert_eq!(fs::read(&path).unwrap(), before);

        finish_task(&b.inner, &ids[0], TaskRunResult::cancelled());
        assert_ne!(b.revision(), snapshot.revision);
        let disk: TasksFile = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(disk.tasks[0].status, TaskStatus::Cancelled);
        assert_eq!(disk.tasks[0].progress, 1.0);
        assert_eq!(disk.tasks[0].logs[140], "日志 200");
        assert_eq!(disk.tasks[0].logs, b.snapshot().tasks[0].logs);
        drop(b);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_reports_reach_slow_and_fast_readers_without_crossing_slots() {
        let (b, ids, dir) = fixture();
        let mut slow = b.snapshot();
        let mut fast = b.snapshot();
        let (mut a, mut c) = (0, 0);
        thread::scope(|scope| {
            for id in &ids {
                let backend = &b;
                scope.spawn(move || {
                    for i in 1..=125 {
                        backend.inner.progress_task(id, i as f64 / 125.0, "处理");
                        backend.inner.log_task(id, &format!("{id} {i}"));
                    }
                });
            }
            for _ in 0..125 {
                b.apply_task_updates(&mut fast, &mut a);
            }
        });
        b.apply_task_updates(&mut fast, &mut a);
        assert!(b.apply_task_updates(&mut slow, &mut c));
        assert_eq!(a, 2000);
        assert_eq!(a, c);
        for (left, right) in slow.tasks.iter().zip(&fast.tasks) {
            assert_eq!(left.progress, 1.0);
            assert_eq!(right.progress, 1.0);
            assert_eq!(left.logs, right.logs);
            assert_eq!(left.logs.last().unwrap(), &format!("{} 125", left.id));
        }
        // Simulate a queue removal before the structural bump reaches the UI.
        lock(&b.inner.tasks).tasks.remove(0);
        b.inner.log_task(&ids[1], "new slot");
        assert!(!b.apply_task_updates(&mut slow, &mut c));
        assert_ne!(slow.tasks[0].logs.last().unwrap(), "new slot");
        drop(b);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "K2 reference measurement: performs 160 synchronous queue writes"]
    fn previous_five_percent_policy_reference() {
        let (b, ids, dir) = fixture();
        history(&b);
        let mut samples = Vec::new();
        for tick in 1..=125 {
            for id in &ids {
                let mut state = lock(&b.inner.tasks);
                let task = state.tasks.iter_mut().find(|t| t.id == *id).unwrap();
                let old = task.progress;
                task.progress = tick as f64 / 125.0;
                if (old * 20.0).floor() != (task.progress * 20.0).floor() {
                    b.inner.persist_tasks(&state);
                    drop(state);
                    b.inner.bump();
                    let now = Instant::now();
                    let snapshot = b.snapshot();
                    samples.push(now.elapsed());
                    assert_eq!(snapshot.recording.sessions.len(), 10_000);
                    assert_eq!(snapshot.upload_records.len(), 500);
                }
            }
        }
        assert_eq!(samples.len(), 160);
        samples.sort_unstable();
        eprintln!("K2 previous policy: 1000 updates, full snapshots=160, writes=160, snapshot p50={:?}, p95={:?}", samples[80], samples[152]);
        drop(b);
        let _ = fs::remove_dir_all(dir);
    }
}
