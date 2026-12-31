//! One Bilibili status pool shared by the supervisor and explicit refreshes.
//! A worker returns its permit before persisting metadata or starting an engine.
use super::*;
use std::collections::VecDeque;
use std::sync::{Condvar, mpsc};

type Reply = Result<LiveRoomInfo, String>;

struct Request {
    monitor: u64,
    engine: u64,
    publish: bool,
    start: bool,
    replies: Vec<mpsc::Sender<Reply>>,
}

#[derive(Default)]
struct State {
    requests: HashMap<u32, Request>,
    pending: VecDeque<u32>,
    running: usize,
    dispatching: bool,
    last_start: Option<Instant>,
}

#[derive(Default)]
pub(super) struct LiveChecks {
    state: Mutex<State>,
    wake: Condvar,
}

impl LiveChecks {
    #[cfg(test)]
    pub(super) fn counts(&self, id: u32) -> (usize, usize, usize) {
        let state = lock(&self.state);
        (state.running, state.pending.len(), state.requests.get(&id).map_or(0, |r| r.replies.len()))
    }

    pub(super) fn cancel(&self) {
        let mut state = lock(&self.state);
        state.pending.clear();
        // Running HTTP requests are time-bounded. Keep their permits until
        // they actually finish, but detach waiters and invalidate all replies.
        state.requests.clear();
        self.wake.notify_all();
    }
}

impl Backend {
    /// Join the existing check even when it is still waiting for a permit.
    /// Only synchronous callers need a return channel.
    fn queue_check(&self, id: u32, publish: bool, start: bool, wait: bool) -> Option<mpsc::Receiver<Reply>> {
        let pool = &self.inner.live_checks;
        let mut state = lock(&pool.state);
        let (sender, receiver) = if wait {
            let (tx, rx) = mpsc::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        if self.inner.shutting_down.load(Ordering::SeqCst)
            || self.inner.recorder_stopping.load(Ordering::SeqCst) > 0
        {
            return receiver;
        }
        if let Some(request) = state.requests.get_mut(&id) {
            request.publish |= publish;
            request.start |= start;
            request.replies.extend(sender);
            return receiver;
        }
        state.requests.insert(id, Request {
            monitor: self.monitor_generation(id),
            engine: self.inner.engine_generation.load(Ordering::SeqCst),
            publish, start,
            replies: sender.into_iter().collect(),
        });
        state.pending.push_back(id);
        if !state.dispatching {
            state.dispatching = true;
            let backend = self.clone();
            if let Err(err) = thread::Builder::new().name("blt-check-dispatch".into())
                .spawn(move || backend.dispatch_checks())
            {
                state.dispatching = false;
                state.pending.clear();
                state.requests.remove(&id);
                drop(state);
                self.inner.note_error(format!("无法启动直播检查调度：{err}"));
            }
        }
        receiver
    }

    fn dispatch_checks(&self) {
        let pool = &self.inner.live_checks;
        loop {
            // Re-read both limits at every admission. A decrease drains
            // existing checks naturally and never cancels a recording.
            let (limit, spacing) = {
                let settings = lock(&self.inner.settings);
                (resolve_recorder_timing(&settings).max_concurrent.clamp(1, 16) as usize,
                    Duration::from_millis(wait_ms_for(&settings)))
            };
            let mut state = lock(&pool.state);
            let Some(&id) = state.pending.front() else {
                state.dispatching = false;
                return;
            };
            let delay = state.last_start.map_or(Duration::ZERO, |last| spacing.saturating_sub(last.elapsed()));
            if state.running >= limit || !delay.is_zero() {
                let recheck = Duration::from_millis(250);
                let wait = if state.running >= limit { recheck } else { delay.min(recheck) };
                drop(pool.wake.wait_timeout(state, wait));
                continue;
            }
            state.pending.pop_front();
            state.running += 1;
            state.last_start = Some(Instant::now());
            let engine = state.requests[&id].engine;
            drop(state);
            let backend = self.clone();
            if let Err(err) = thread::Builder::new().name(format!("blt-check-{id}"))
                .spawn(move || {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        backend.fetch_room_info_for_poll(id)
                    })).unwrap_or_else(|_| Err("直播检查线程异常退出".into()));
                    backend.finish_check(id, engine, result);
                })
            {
                self.finish_check(id, engine, Err(format!("无法启动直播检查：{err}")));
            }
        }
    }

    fn finish_check(&self, id: u32, engine: u64, result: Reply) {
        let request = {
            let pool = &self.inner.live_checks;
            let mut state = lock(&pool.state);
            state.running -= 1;
            pool.wake.notify_one();
            if !state.requests.get(&id).is_some_and(|req| req.engine == engine) {
                return;
            }
            state.requests.remove(&id).unwrap()
        };
        let mut reply = result;
        if request.publish {
            if let Err(err) = self.apply_check(id, &request, &reply) {
                reply = Err(err);
            }
        }
        for waiter in request.replies {
            let _ = waiter.send(reply.clone());
        }
    }

    pub(super) fn check_room(&self, id: u32, publish: bool) -> Reply {
        self.queue_check(id, publish, false, true).unwrap().recv()
            .map_err(|_| "直播检查已取消".to_string())?
    }

    /// One overdue entry per room, oldest deadlines first. Never queue a
    /// burst of missed polls after waking from sleep.
    pub(super) fn poll_rooms(&self, force: bool, wait: bool) -> Result<(), String> {
        if !lock(&self.inner.recorder).cached.running {
            return Ok(());
        }
        let settings = lock(&self.inner.settings).clone();
        let timing = resolve_recorder_timing(&settings);
        let now = Instant::now();
        let rooms = lock(&self.inner.ffmpeg_rooms).clone();
        let last = lock(&self.inner.room_last_poll).clone();
        let mut due = Vec::new();
        for room in rooms {
            let id = room.room_id;
            let interval = self.inner.recording_room_overrides(id).monitor_interval_secs
                .unwrap_or(timing.interval_secs).max(5);
            let deadline = last.get(&id).and_then(|t| t.checked_add(Duration::from_secs(interval)));
            if force || deadline.is_none_or(|d| d <= now) {
                due.push((deadline, id));
            }
        }
        due.sort_unstable();
        let mut replies = Vec::new();
        for (_, id) in due {
            if let Some(rx) = self.queue_check(id, true, true, wait) {
                replies.push((id, rx));
            }
        }
        let mut errors = Vec::new();
        for (id, rx) in replies {
            match rx.recv() {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => errors.push(format!("{id}：{err}")),
                Err(_) => errors.push(format!("{id}：直播检查已取消")),
            }
        }
        if errors.is_empty() || !force { Ok(()) } else { Err(errors.join("；")) }
    }

    fn apply_check(&self, id: u32, request: &Request, result: &Reply) -> Result<(), String> {
        let (room_id, generation, notify) = {
            let _monitor = lock(&self.inner.monitor_transition_lock);
            if self.inner.shutting_down.load(Ordering::SeqCst)
                || self.inner.recorder_stopping.load(Ordering::SeqCst) > 0
                || self.inner.engine_generation.load(Ordering::SeqCst) != request.engine
                || self.monitor_generation(id) != request.monitor
                || !self.room_row_exists(id)
            {
                return Err("直播检查结果已过期".into());
            }
            lock(&self.inner.room_last_poll).insert(id, Instant::now());
            let info = match result {
                Ok(info) => info,
                Err(error) => {
                    lock(&self.inner.recorder).cached.error = Some(format!("刷新直播间失败：{id}：{error}"));
                    self.inner.bump();
                    return Ok(());
                }
            };
            let room_id = if info.room_id != 0 && info.room_id != id {
                if self.rekey_room_locked(id, info.room_id)? {
                    info.room_id
                } else if self.room_row_exists(info.room_id) {
                    // The canonical room or its alias is already recording.
                    // Never turn a deferred re-key into a second start.
                    return Ok(());
                } else {
                    id
                }
            } else { id };
            let previous = lock(&self.inner.room_cache).insert(room_id, info.clone());
            lock(&self.inner.auto_start_pending_poll).remove(&room_id);
            let previously_offline = previous.is_some_and(|prior| prior.live_status != 1);
            if let Some(marker) = self.room_skip_live(room_id) {
                let new_live = info.live_status == 1 && !Self::skip_applies_to_live(&marker, info.live_started_at);
                if new_live || (info.live_status != 1 && previously_offline) {
                    self.persist_room_skip_live(room_id, None)?;
                    lock(&self.inner.ffmpeg_manual_stop).remove(&room_id);
                }
            }
            if info.live_status != 1 && !lock(&self.inner.ffmpeg_active).contains_key(&room_id) {
                self.clear_room_retry(room_id);
            }
            {
                let mut rooms = lock(&self.inner.ffmpeg_rooms);
                if let Some(room) = rooms.iter_mut().find(|room| room.room_id == room_id) {
                    let changed = (!info.uname.trim().is_empty() && info.uname != room.name)
                        || (!info.title.trim().is_empty() && info.title != room.title);
                    if changed {
                        if !info.uname.trim().is_empty() { room.name.clone_from(&info.uname); }
                        if !info.title.trim().is_empty() { room.title.clone_from(&info.title); }
                        if let Err(err) = write_json(&ffmpeg_rooms_path(&self.inner.data_dir), &*rooms) {
                            self.inner.note_error(format!("保存录制房间镜像失败：{err}"));
                        }
                    }
                }
            }
            self.recording_update_room_metadata(room_id, Some(&info.uname), Some(&info.title), Some(&info.cover));
            (room_id, self.monitor_generation(room_id), previously_offline && info.live_status == 1)
        };
        let Ok(info) = result else { return Ok(()) };
        let settings = lock(&self.inner.settings).clone();
        if notify && settings.notify_live_start {
            self.notify_live_start(std::slice::from_ref(info), &settings);
        }
        let outcome = if request.start && info.live_status == 1 {
            self.try_auto_start(room_id, info, generation, &settings)
        } else { Ok(()) };
        self.ffmpeg_update_cached();
        {
            let mut rec = lock(&self.inner.recorder);
            if let Err(err) = &outcome {
                rec.cached.error = Some(format!("启动录制失败：{room_id}：{err}"));
            } else if rec.cached.error.as_ref().is_some_and(|err| {
                err.starts_with(&format!("刷新直播间失败：{id}："))
                    || err.starts_with(&format!("启动录制失败：{room_id}："))
            }) {
                rec.cached.error = None;
            }
        }
        self.inner.bump();
        outcome
    }

    fn try_auto_start(&self, id: u32, info: &LiveRoomInfo, generation: u64, settings: &Settings) -> Result<(), String> {
        if !lock(&self.inner.recorder).cached.running || !self.https_retry_auto_gate_allows(id)
            || lock(&self.inner.ffmpeg_active).contains_key(&id) || self.start_in_flight(id)
            || !self.room_retry_due(id, now())
        {
            return Ok(());
        }
        let config = self.room_effective_config(settings, id)?;
        if !ffmpeg_recorder::handling_time_allows(&config.handle_time_start.value,
            &config.handle_time_end.value, chrono::Local::now())
            || ffmpeg_recorder::title_keyword_matches(&config.title_keywords.value, &info.title)
        {
            return Ok(());
        }
        let trigger = if self.room_retry_attempts(id) > 0 {
            recording::AttemptTrigger::Retry
        } else {
            recording::AttemptTrigger::Auto
        };
        self.begin_retry_attempt(id);
        let result = self.ffmpeg_start_recording_checked(id, trigger, Some(generation));
        if let Err(err) = &result {
            if self.monitor_generation(id) == generation && !recording::is_shared_or_cancelled_start_error(err) {
                self.note_room_failure(id, recording::classify_start_error(err), err, false);
            }
        }
        result
    }
}
