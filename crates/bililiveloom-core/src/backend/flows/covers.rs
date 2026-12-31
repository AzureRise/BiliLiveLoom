//! Recording sidecars are only resolved by the worker. A receipt belongs
//! to one source, session, file version and destination, not to a room cover URL.
use super::*;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct Receipt {
    source: String,
    identity: String,
    destination: String,
    complete: bool,
}

fn path_key(raw: &str) -> String {
    if cfg!(windows) {
        raw.replace('/', "\\").trim_end_matches('\\').to_lowercase()
    } else {
        raw.trim_end_matches('/').to_owned()
    }
}

// Preserve evidence even when another file in the same job failed.
// Local sync's planner excludes individual completed files on retry.
pub(super) fn record_completed(run: &mut Run, id: &str, completed: &[String]) {
    if completed.is_empty() {
        return;
    }
    if let Some(receipts) = run.covers.get_mut(id) {
        for item in receipts {
            item.complete |= completed
                .iter()
                .any(|s| path_key(s) == path_key(&item.source));
        }
    }
    if let Some(Action::Task(task)) = run
        .work
        .get_mut(id)
        .and_then(|batch| batch.pending.front_mut())
        && let TaskSpec::Sync(spec) = task.as_mut()
    {
        spec.retry_skip_sources.extend_from_slice(completed);
        spec.retry_skip_sources.sort();
        spec.retry_skip_sources.dedup();
    }
}

enum Claim {
    Free,
    Busy,
    Done,
}

fn claimed(inner: &Inner, run: &Run, id: &str, identity: &str, destination: &str) -> Claim {
    let book = lock(&inner.flows.book);
    for other in std::iter::once(run).chain(book.runs.iter().filter(|r| {
        r.id != run.id && r.source == run.source && r.room == run.room && r.session == run.session
    })) {
        for (key, receipts) in &other.covers {
            if other.id == run.id && key == id {
                continue;
            }
            for r in receipts {
                if r.identity == identity && r.destination == destination {
                    if r.complete {
                        return Claim::Done;
                    }
                    if other
                        .work
                        .get(key)
                        .is_some_and(|batch| batch.ticket.is_some())
                    {
                        return Claim::Busy;
                    }
                }
            }
        }
    }
    Claim::Free
}

pub(super) fn select(
    inner: &Inner,
    run: &mut Run,
    step: &mut Step,
    segments: &mut [Segment],
    stamp: i64,
) -> Result<bool, String> {
    let destination = match &step.action {
        Action::Task(task) => match task.as_ref() {
            TaskSpec::Sync(sync) => path_key(&sync.destination),
            _ => return Err("直播封面仅支持已开放的同步任务".into()),
        },
        _ => return Err("请先选择同步器".into()),
    };
    let mut available = BTreeMap::new();
    let internal = run.source == "ffmpeg_internal";
    let saved = internal
        .then(|| super::super::recording_cover::saved(inner, run.room, &run.session))
        .flatten();
    for segment in segments.iter_mut() {
        segment.cover = None;
        // Internal rooms require a matching media record. In particular,
        // disabled cover saving must never pick up a stale adjacent image.
        if internal && (saved.is_none() || !available.is_empty()) {
            continue;
        }
        if let Some((source, key)) = segment.checked_cover(saved.as_ref()) {
            available.entry(path_key(&key)).or_insert(source);
        }
    }
    if let Some(batch) = run.work.get(&step.id) {
        // A retry is tied to the original files, not whatever a later
        // recording has since written at the same paths.
        if let Some(receipts) = run.covers.get(&step.id) {
            for r in receipts.iter().filter(|r| !r.complete) {
                if !available.contains_key(&r.identity) {
                    return Err("原直播封面已变化，请核对文件".into());
                }
                match claimed(inner, run, &step.id, &r.identity, &destination) {
                    Claim::Free => (),
                    Claim::Busy => return Ok(false),
                    Claim::Done => return Err("另一任务已同步本场封面，请核对目标".into()),
                }
            }
        }
        return Ok(batch.ticket.is_none());
    }

    run.notes.remove(&step.id);
    if available.is_empty() {
        if stamp.saturating_sub(run.touched) < 20 {
            return Ok(false);
        }
        if !step.cover_required {
            run.notes
                .insert(step.id.clone(), "未找到可用封面，已跳过".into());
        }
        return Ok(true);
    }

    let mut receipts = Vec::new();
    let mut duplicates = 0;
    for (identity, source) in available {
        match claimed(inner, run, &step.id, &identity, &destination) {
            Claim::Busy => return Ok(false),
            Claim::Done => duplicates += 1,
            Claim::Free => receipts.push(Receipt {
                source,
                identity,
                destination: destination.clone(),
                complete: false,
            }),
        }
    }
    if duplicates > 0 {
        run.notes.insert(
            step.id.clone(),
            format!("本场已有 {duplicates} 张封面同步至此目标"),
        );
        if receipts.is_empty() {
            if step.inputs.len() == 1 {
                run.results
                    .insert(step.id.clone(), Outcome::Skipped("封面已同步".into()));
                return Ok(false);
            }
            step.cover_required = false;
        }
    }
    for (segment, r) in segments.iter_mut().zip(&receipts) {
        segment.cover = Some(r.source.clone());
    }
    run.covers.insert(step.id.clone(), receipts);
    Ok(true)
}
