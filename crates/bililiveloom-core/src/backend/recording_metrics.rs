//! Per-attempt progress. Only the supervisor touches files; readers copy the
//! last committed totals and never acquire the media-store or active-map lock.
use super::*;
use std::collections::VecDeque;
use std::time::SystemTime;

const WINDOW: Duration = Duration::from_secs(10);
const MAX_GAP: Duration = Duration::from_secs(3);

#[derive(Clone, PartialEq, Eq)]
enum Source {
    File(u32, Option<SystemTime>),
    Native(usize, usize, String),
    Split(u64),
}

#[derive(Clone, Default)]
pub(super) struct Progress {
    session: String,
    attempt: String,
    previous: u64,
    // Time-segmented external writers number parts consecutively from zero.
    // Once superseded, a part is immutable; never rescan its directory.
    index: u32,
    closed: u64,
    source: Option<Source>,
    samples: VecDeque<(Instant, u64)>,
}

impl Progress {
    fn new(ctx: &PartContext, media: &[recording::MediaFile]) -> Self {
        let mut seen = HashSet::new();
        let previous = media.iter().filter(|row| {
            let recording::MediaFileOwner::Attempt(attempt) = &row.owner;
            row.session_id == ctx.session_id && attempt != &ctx.attempt_id
                && row.kind == recording::MediaFileKind::Video
                && row.state == recording::MediaFileState::Closed
                && seen.insert(&row.id)
        }).fold(0u64, |sum, row| sum.saturating_add(row.size_bytes));
        Self { session: ctx.session_id.clone(), attempt: ctx.attempt_id.clone(),
            previous, ..Default::default() }
    }

    fn matches(&self, ctx: &PartContext) -> bool {
        self.session == ctx.session_id && self.attempt == ctx.attempt_id
    }

    fn read(&mut self, ctx: &PartContext) -> Option<(Source, u64)> {
        if let Some(split) = &ctx.split {
            // Includes published segments plus the current input. Remux
            // publication is a source change, never a second copy of the part.
            return Some((Source::Split(split.snapshot().updates_applied), split.live_bytes()));
        }
        if let Some(handle) = &ctx.native_report {
            let report = handle.snapshot();
            let source = Source::Native(report.opened_parts.len(), report.closed_parts.len(), report.state);
            let mut bytes = report.total_output_bytes;
            if bytes == 0 {
                // Older engine callbacks may report paths before progress.
                let mut seen = HashSet::new();
                for part in &report.closed_parts {
                    if seen.insert(embedded_engine::part_path_key(&part.path)) && part.has_media != Some(false) {
                        bytes = bytes.saturating_add(file_size(&part.path).unwrap_or(0));
                    }
                }
                for part in &report.opened_parts {
                    if seen.insert(embedded_engine::part_path_key(&part.path)) {
                        bytes = bytes.saturating_add(file_size(&part.path).unwrap_or(0));
                    }
                }
            }
            return Some((source, bytes));
        }
        let path = if ctx.segment_mode == RecorderSegmentMode::Time {
            let part = |index| match ctx.engine {
                RecorderEngine::Mesio => crate::mesio::segment_output_path(&ctx.output, index),
                _ => ffmpeg_recorder::segment_output_path(&ctx.output, ctx.output_container, index),
            };
            while let Some(next) = self.index.checked_add(1) {
                if !part(next).is_file() { break; }
                self.closed = self.closed.saturating_add(file_size(&part(self.index)).unwrap_or(0));
                self.index = next;
            }
            part(self.index)
        } else {
            ctx.output.clone()
        };
        let meta = fs::metadata(path).ok().filter(|meta| meta.is_file())?;
        Some((Source::File(self.index, meta.created().ok()), self.closed.saturating_add(meta.len())))
    }

    fn observe(&mut self, at: Instant, source: Source, bytes: u64) {
        let total = self.previous.saturating_add(bytes);
        if self.source.as_ref() != Some(&source)
            || self.samples.back().is_some_and(|&(last, old)| at.duration_since(last) > MAX_GAP || total < old)
        {
            self.samples.clear();
        }
        self.source = Some(source);
        self.samples.push_back((at, total));
        // Keep one sample at or just before the window boundary. Real sample
        // intervals include timer jitter, so use measured elapsed time.
        while self.samples.get(1).is_some_and(|&(time, _)| at.duration_since(time) >= WINDOW) {
            self.samples.pop_front();
        }
    }

    fn value(&self, at: Instant) -> Option<(u64, Option<f64>)> {
        let &(start, old) = self.samples.front()?;
        let &(end, total) = self.samples.back()?;
        let elapsed = end.duration_since(start);
        let rate = (self.source.is_some() && elapsed >= WINDOW && at.duration_since(end) <= MAX_GAP)
            .then(|| (total - old) as f64 * 8.0 / elapsed.as_secs_f64() / 1_000_000.0);
        Some((total, rate))
    }
}

fn file_size(path: &Path) -> Option<u64> {
    fs::metadata(path).ok().filter(|meta| meta.is_file()).map(|meta| meta.len())
}

impl Backend {
    /// Session video bytes and the last ten seconds' average write rate in
    /// decimal Mb/s. No entry until the first sample, no rate during warmup.
    pub fn recording_metrics(&self) -> HashMap<u32, (u64, Option<f64>)> {
        let at = Instant::now();
        lock(&self.inner.recording_progress).iter()
            .filter_map(|(&id, progress)| Some((id, progress.value(at)?))).collect()
    }

    /// Read progress without holding any engine or UI-facing lock. Validate
    /// identity again before publishing to avoid crossing a stop or fallback.
    pub(super) fn sample_progress(&self) -> Vec<(u32, String, PathBuf, String, PathBuf, bool, String)> {
        let contexts: Vec<_> = lock(&self.inner.ffmpeg_active).values()
            .filter(|proc| !proc.stop_incomplete).map(FfmpegActive::part_context).collect();
        let mut next = HashMap::with_capacity(contexts.len());
        let mut started = HashSet::new();
        for ctx in contexts {
            let existing = lock(&self.inner.recording_progress).get(&ctx.room_id)
                .filter(|progress| progress.matches(&ctx)).cloned();
            let mut progress = existing.unwrap_or_else(|| {
                let store = lock(&self.inner.recording_store);
                Progress::new(&ctx, store.as_ref().map_or(&[], |s| s.media_files.as_slice()))
            });
            if let Some((source, bytes)) = progress.read(&ctx) {
                if bytes > 0 || ctx.native_report.as_ref().is_some_and(|report| report.started()) {
                    started.insert(ctx.room_id);
                }
                progress.observe(Instant::now(), source, bytes);
            } else {
                progress.source = None;
            }
            next.insert(ctx.room_id, progress);
        }
        let mut active = lock(&self.inner.ffmpeg_active);
        next.retain(|room, progress| active.get(room).is_some_and(|proc| {
            proc.attempt_id == progress.attempt && proc.session_id == progress.session
        }));
        let mut ready = Vec::new();
        for id in started {
            if !next.contains_key(&id) { continue; }
            if let Some(proc) = active.get_mut(&id).filter(|proc| !proc.started_emitted) {
                proc.started_emitted = true;
                ready.push((id, proc.session_id.clone(), proc.output.clone(), proc.media_id.clone(),
                    proc.records_root.clone(), proc.config.save_cover, proc.attempt_id.clone()));
            }
        }
        *lock(&self.inner.recording_progress) = next;
        ready
    }
}

#[cfg(test)]
pub(super) fn test_attempt_bytes(ctx: &PartContext) -> Option<u64> {
    Progress::default().read(ctx).map(|(_, bytes)| bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_window_growth_cut_sleep_reconnect_and_stale_rate() {
        let at = Instant::now();
        let mut progress = Progress::default();
        let file = Source::File(0, None);
        for second in 0..=10 {
            let sample = at + Duration::from_secs(second);
            progress.observe(sample, file.clone(), second * 775_000);
            assert_eq!(progress.value(sample).unwrap().1, (second == 10).then_some(6.2));
        }
        assert_eq!(progress.value(at + Duration::from_secs(14)), Some((7_750_000, None)));
        for second in 11..=21 {
            let sample = at + Duration::from_secs(second);
            progress.observe(sample, Source::File(1, None), 8_000_000);
            assert_eq!(progress.value(sample).unwrap().1, (second == 21).then_some(0.0));
        }
        let wake = at + Duration::from_secs(50);
        progress.observe(wake, Source::File(1, None), 100_000_000);
        assert_eq!(progress.value(wake), Some((100_000_000, None)));
        progress.observe(wake + Duration::from_secs(1), Source::File(1, None), 500);
        assert_eq!(progress.samples.len(), 1);
        progress.observe(wake + Duration::from_secs(2), Source::Split(2), 1_000_000);
        progress.observe(wake + Duration::from_secs(3), Source::Split(3), 5_000_000);
        assert_eq!(progress.samples.len(), 1);
    }

    #[test]
    fn v2_cumulative_counter_does_not_double_count_parts_or_sidecars() {
        use recording::{MediaFile, MediaFileOwner, MediaFileKind, MediaFileState};
        const GIB: u64 = 1 << 30;
        let at = Instant::now();
        let mut ctx = PartContext {
            room_id: 42, engine: RecorderEngine::BililiveFlv, segment_mode: RecorderSegmentMode::Size,
            output: PathBuf::new(), output_container: ffmpeg_recorder::OutputContainer::Flv,
            session_id: "live".into(), attempt_id: "current".into(), records_root: PathBuf::new(),
            started_at: now(), split: None,
            native_report: Some(embedded_engine::NativeReportHandle::new(embedded_engine::NativeReport {
                total_output_bytes: 5 * GIB / 2, ..Default::default()
            })),
        };
        let video = |id: &str| MediaFile {
            id: id.into(), session_id: "live".into(), owner: MediaFileOwner::attempt("current"),
            kind: MediaFileKind::Video, state: MediaFileState::Closed, size_bytes: GIB,
            ..Default::default()
        };
        let media = vec![video("p1"), video("p2"), video("p1"),
            MediaFile { kind: MediaFileKind::Danmaku, ..video("xml") },
            MediaFile { kind: MediaFileKind::Cover, ..video("jpg") },
            MediaFile { state: MediaFileState::Missing, ..video("missing") },
            MediaFile { state: MediaFileState::Writing, ..video("part") }];
        let mut progress = Progress::new(&ctx, &media);
        let (source, bytes) = progress.read(&ctx).unwrap();
        progress.observe(at, source, bytes);
        assert_eq!(progress.value(at), Some((5 * GIB / 2, None)));
        ctx.attempt_id = "fallback".into();
        let mut fallback = Progress::new(&ctx, &media);
        fallback.observe(at, Source::File(0, None), GIB / 2);
        assert_eq!(fallback.value(at), Some((5 * GIB / 2, None)));
        ctx.session_id = "new-live".into();
        assert_eq!(Progress::new(&ctx, &media).previous, 0);
    }
}
