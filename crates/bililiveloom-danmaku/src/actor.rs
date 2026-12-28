// BiliLiveLoom danmaku engine — independent implementation.
// This file is part of BiliLiveLoom and is licensed GPL-3.0-or-later.

//! Ordered single-ingress actor for [`crate::DanmakuSegmentCoordinator`].
//!
//! [`DanmakuSegmentCoordinator`] is deterministic and mutex-serialized, but
//! concurrent calls on it are ordered only by lock acquisition. That is fine
//! for synchronous tests, not for wiring a transport thread together with
//! supervisor segment commands. [`DanmakuSegmentActor`] owns one coordinator on
//! one dedicated thread and exposes every mutation as a command on one
//! [`std::sync::mpsc`] queue:
//!
//! * commands are applied one at a time in queue order (the actor is the
//!   session's single ingress);
//! * `on_event`/`open_segment`/`accept_segment`/... wait for their command's
//!   result, while [`DanmakuSegmentActor::enqueue_event`] only enqueues and
//!   returns, so a transport callback never waits for disk I/O (use
//!   [`DanmakuSegmentActor::barrier`] to wait until previously enqueued
//!   commands have been applied);
//! * read-only snapshots (`stats`, `summary`, `pending_record_count`,
//!   `record_for`, `options`) are commands too, so they observe every command
//!   enqueued before them and never take the core lock on the caller thread;
//! * terminal records are delivered exactly once by
//!   [`DanmakuSegmentActor::drain_records`], never by accept/reject return
//!   values.
//!
//! **Ordering responsibility.** Queue order is the channel/send order. If a
//! transport thread and a supervisor thread call the actor independently, the
//! relative order of their commands is whichever send enters the queue first,
//! not the engine's sequence number. To make "event then Open" / "Close then
//! event" deterministic, the backend must enqueue both kinds from one ordered
//! dispatcher (or otherwise order the sends). The actor removes mutex/lock
//! interleaving inside the session, not the need for a single engine-order
//! dispatcher above it.
//!
//! Dropping the actor handle enqueues a shutdown command after any already
//! queued commands and joins the actor thread. XML writers are closed without
//! publishing final files on shutdown (the task must call `session_end` first
//! if it wants deterministic discard counters/records).

use crate::event::DanmakuEvent;
use crate::segment::{
    CoordinatorError, DanmakuSegmentCoordinator, EventReport, SegmentMediaProbe, SegmentOpen,
    SegmentOpened, SegmentXmlRecord, SessionCaptureOptions, SessionStats, SessionSummary,
};
use std::fmt;
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::Mutex;
use std::thread::{self, JoinHandle};

enum Command {
    Event {
        event: DanmakuEvent,
        reply: Option<SyncSender<EventReport>>,
    },
    Open {
        open: SegmentOpen,
        reply: SyncSender<Result<SegmentOpened, CoordinatorError>>,
    },
    Accept {
        seq: u64,
        closed_tick_ms: u64,
        media: SegmentMediaProbe,
        reply: SyncSender<Result<(), CoordinatorError>>,
    },
    Reject {
        seq: u64,
        closed_tick_ms: Option<u64>,
        reason: String,
        reply: SyncSender<Result<(), CoordinatorError>>,
    },
    Tick {
        now_tick_ms: u64,
        reply: SyncSender<()>,
    },
    SessionEnd {
        end_tick_ms: u64,
        reply: SyncSender<SessionSummary>,
    },
    DrainRecords {
        reply: SyncSender<Vec<SegmentXmlRecord>>,
    },
    PendingRecordCount {
        reply: SyncSender<usize>,
    },
    RecordFor {
        seq: u64,
        reply: SyncSender<Option<SegmentXmlRecord>>,
    },
    Stats {
        reply: SyncSender<SessionStats>,
    },
    Summary {
        reply: SyncSender<SessionSummary>,
    },
    Options {
        reply: SyncSender<SessionCaptureOptions>,
    },
    Barrier {
        reply: SyncSender<()>,
    },
    Shutdown,
}

fn run(coordinator: DanmakuSegmentCoordinator, receiver: Receiver<Command>) {
    while let Ok(command) = receiver.recv() {
        match command {
            Command::Event { event, reply } => {
                let report = coordinator.on_event(event);
                if let Some(reply) = reply {
                    let _ = reply.send(report);
                }
            }
            Command::Open { open, reply } => {
                let _ = reply.send(coordinator.open_segment(open));
            }
            Command::Accept {
                seq,
                closed_tick_ms,
                media,
                reply,
            } => {
                let _ = reply.send(coordinator.accept_segment(seq, closed_tick_ms, media));
            }
            Command::Reject {
                seq,
                closed_tick_ms,
                reason,
                reply,
            } => {
                let result = match closed_tick_ms {
                    Some(tick) => coordinator.reject_segment_at(seq, tick, reason),
                    None => coordinator.reject_segment(seq, reason),
                };
                let _ = reply.send(result);
            }
            Command::Tick {
                now_tick_ms,
                reply,
            } => {
                coordinator.tick(now_tick_ms);
                let _ = reply.send(());
            }
            Command::SessionEnd {
                end_tick_ms,
                reply,
            } => {
                let _ = reply.send(coordinator.session_end(end_tick_ms));
            }
            Command::DrainRecords { reply } => {
                let _ = reply.send(coordinator.drain_records());
            }
            Command::PendingRecordCount { reply } => {
                let _ = reply.send(coordinator.pending_record_count());
            }
            Command::RecordFor { seq, reply } => {
                let _ = reply.send(coordinator.record_for(seq));
            }
            Command::Stats { reply } => {
                let _ = reply.send(coordinator.stats());
            }
            Command::Summary { reply } => {
                let _ = reply.send(coordinator.summary());
            }
            Command::Options { reply } => {
                let _ = reply.send(coordinator.options());
            }
            Command::Barrier { reply } => {
                let _ = reply.send(());
            }
            Command::Shutdown => break,
        }
    }
}

/// Handle to an ordered single-ingress actor that owns one
/// [`DanmakuSegmentCoordinator`] on its own thread. See the module docs for the
/// ordering contract and for why the engine's dispatcher must still enqueue
/// transport events and supervisor commands in the intended order.
pub struct DanmakuSegmentActor {
    sender: Mutex<Sender<Command>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for DanmakuSegmentActor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DanmakuSegmentActor")
            .field("running", &self.thread.lock().map(|handle| handle.is_some()).unwrap_or(false))
            .finish()
    }
}

impl DanmakuSegmentActor {
    /// Start the actor thread with frozen session options. The validation is
    /// the same as [`DanmakuSegmentCoordinator::new`].
    pub fn spawn(options: SessionCaptureOptions) -> Result<Self, CoordinatorError> {
        let coordinator = DanmakuSegmentCoordinator::new(options)?;
        let (sender, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("bililiveloom-danmaku-actor".to_owned())
            .spawn(move || run(coordinator, receiver))
            .map_err(|source| CoordinatorError::Io {
                context: "spawn danmaku segment actor thread",
                source,
            })?;
        Ok(Self {
            sender: Mutex::new(sender),
            thread: Mutex::new(Some(thread)),
        })
    }

    fn send_command(&self, command: Command) -> Result<(), CoordinatorError> {
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sender
            .send(command)
            .map_err(|_| CoordinatorError::ActorStopped)
    }

    fn request<T>(
        &self,
        build: impl FnOnce(SyncSender<T>) -> Command,
    ) -> Result<T, CoordinatorError> {
        let (reply, response) = mpsc::sync_channel(1);
        self.send_command(build(reply))?;
        response.recv().map_err(|_| CoordinatorError::ActorStopped)
    }

    /// Enqueue an event and wait until the actor has applied it (the
    /// deterministic/test-friendly form). For the transport thread prefer
    /// [`Self::enqueue_event`] + [`Self::barrier`] so disk I/O is not on the
    /// callback path.
    pub fn on_event(&self, event: DanmakuEvent) -> Result<EventReport, CoordinatorError> {
        self.request(|reply| Command::Event {
            event,
            reply: Some(reply),
        })
    }

    /// Enqueue an event without waiting for the actor to process it. Returns
    /// once the command is in the ordered queue. A subsequent
    /// [`Self::barrier`] (or any synchronous request) observes its effect.
    pub fn enqueue_event(&self, event: DanmakuEvent) -> Result<(), CoordinatorError> {
        self.send_command(Command::Event { event, reply: None })
    }

    /// Wait until every command enqueued before this call has been applied by
    /// the actor (in particular, preceding `enqueue_event` calls).
    pub fn barrier(&self) -> Result<(), CoordinatorError> {
        self.request(|reply| Command::Barrier { reply })
    }

    /// Open a segment; applied in queue order relative to events and other
    /// commands. See [`DanmakuSegmentCoordinator::open_segment`].
    pub fn open_segment(&self, open: SegmentOpen) -> Result<SegmentOpened, CoordinatorError> {
        self.request(|reply| Command::Open { open, reply })?
    }

    /// Accept a segment with the mandatory explicit media probe. Terminal
    /// outcomes are delivered exactly once by [`Self::drain_records`].
    pub fn accept_segment(
        &self,
        seq: u64,
        closed_tick_ms: u64,
        media: SegmentMediaProbe,
    ) -> Result<(), CoordinatorError> {
        self.request(|reply| Command::Accept {
            seq,
            closed_tick_ms,
            media,
            reply,
        })?
    }

    /// Reject a segment using the last tick observed by the actor.
    pub fn reject_segment(
        &self,
        seq: u64,
        reason: impl Into<String>,
    ) -> Result<(), CoordinatorError> {
        let reason = reason.into();
        self.request(|reply| Command::Reject {
            seq,
            closed_tick_ms: None,
            reason,
            reply,
        })?
    }

    /// Reject a segment with an explicit closing tick.
    pub fn reject_segment_at(
        &self,
        seq: u64,
        closed_tick_ms: u64,
        reason: impl Into<String>,
    ) -> Result<(), CoordinatorError> {
        let reason = reason.into();
        self.request(|reply| Command::Reject {
            seq,
            closed_tick_ms: Some(closed_tick_ms),
            reason,
            reply,
        })?
    }

    /// Drive flush/sync timers; waits until the actor applied the tick.
    pub fn tick(&self, now_tick_ms: u64) -> Result<(), CoordinatorError> {
        self.request(|reply| Command::Tick {
            now_tick_ms,
            reply,
        })
    }

    /// End the session (idempotent) and return its final counters. Terminal
    /// failed records for open segments are queued for `drain_records`.
    pub fn session_end(&self, end_tick_ms: u64) -> Result<SessionSummary, CoordinatorError> {
        self.request(|reply| Command::SessionEnd {
            end_tick_ms,
            reply,
        })
    }

    /// Drain terminal records in emission order. Each record is delivered
    /// exactly once across the actor's lifetime; an empty vector means no
    /// terminal segment since the previous drain.
    pub fn drain_records(&self) -> Result<Vec<SegmentXmlRecord>, CoordinatorError> {
        self.request(|reply| Command::DrainRecords { reply })
    }

    /// Number of terminal records waiting to be drained.
    pub fn pending_record_count(&self) -> Result<usize, CoordinatorError> {
        self.request(|reply| Command::PendingRecordCount { reply })
    }

    /// Inspection-only terminal record lookup (does not consume the delivery
    /// queue; do not emit events from this).
    pub fn record_for(&self, seq: u64) -> Result<Option<SegmentXmlRecord>, CoordinatorError> {
        self.request(|reply| Command::RecordFor { seq, reply })
    }

    /// Read-only session counter snapshot, ordered after all previously
    /// enqueued commands.
    pub fn stats(&self) -> Result<SessionStats, CoordinatorError> {
        self.request(|reply| Command::Stats { reply })
    }

    /// Read-only summary snapshot, ordered after all previously enqueued
    /// commands.
    pub fn summary(&self) -> Result<SessionSummary, CoordinatorError> {
        self.request(|reply| Command::Summary { reply })
    }

    /// Clone of the frozen session options.
    pub fn options(&self) -> Result<SessionCaptureOptions, CoordinatorError> {
        self.request(|reply| Command::Options { reply })
    }
}

impl Drop for DanmakuSegmentActor {
    fn drop(&mut self) {
        {
            let sender = self
                .sender
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = sender.send(Command::Shutdown);
        }
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}
