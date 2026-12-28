//! Typed internal event boundary.
//!
//! External WebHook payloads are normalized at the edge. Everything inside
//! the application subscribes to typed [`LoomEvent`] values through this hub;
//! providers never call automation or UI code directly.

use crate::models::WebhookEvent;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// Where a normalized recording event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventSource {
    FfmpegInternal,
    BililiveRecorder,
    Blrec,
    /// DDTV `/webhook/ddtv` completion adapter (synthesizes opening+closing).
    Ddtv,
    /// oneLiveRec `/webhook/oneliverec` completion adapter (synthesizes
    /// opening+closing).
    OneliveRec,
    Custom,
    External,
}

impl EventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FfmpegInternal => "ffmpeg_internal",
            Self::BililiveRecorder => "bililive_recorder",
            Self::Blrec => "blrec",
            Self::Ddtv => "ddtv",
            Self::OneliveRec => "oneliverec",
            Self::Custom => "custom",
            Self::External => "external",
        }
    }
}

/// A normalized recording event plus an ingress classification hint.
///
/// Public WebHook routes are unauthenticated ingress hints only;
/// `FfmpegInternal` is the sole source produced from a crate-private path.
#[derive(Debug, Clone)]
pub struct RecordingEvent {
    pub source: EventSource,
    pub event: WebhookEvent,
}

/// Typed events available to in-process subscribers.
#[derive(Debug, Clone)]
pub enum LoomEvent {
    Recording(RecordingEvent),
    /// The internal XML sidecar for one accepted video segment reached a
    /// terminal state (`Sealed` or `Failed`). Distinct from the video-only
    /// `Recording`/`FileClosed` event: it is not a WebHook payload, is not
    /// persisted in the external event ledger, and does not run automation
    /// rules by itself. Mode-0 consumers that need the video+XML pair must
    /// wait for this event or check `DanmakuBinding.state == Sealed`.
    Danmaku(DanmakuFileClosed),
}

/// Terminal XML outcome for one `DanmakuBinding`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanmakuFileClosed {
    pub session_id: String,
    pub binding_id: String,
    pub attempt_id: String,
    pub video_media_id: String,
    pub xml_media_id: String,
    pub video_path: String,
    pub xml_path: String,
    /// `Sealed` (final same-base XML exists) or `Failed` (no usable XML).
    pub state: crate::recording::DanmakuBindingState,
    /// Rows in the sealed XML; rows discarded for a failed binding.
    pub rows: u64,
    /// Rows discarded with this binding (0 for a sealed XML).
    pub dropped: u64,
    pub error: Option<String>,
    pub occurred_at: chrono::DateTime<chrono::Utc>,
}

type Handler = Arc<dyn Fn(&LoomEvent) + Send + Sync>;

#[derive(Clone)]
struct Entry {
    id: u64,
    handler: Handler,
}

/// Opaque subscription returned by [`EventHub::subscribe`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SubscriptionId(u64);

/// Result of one synchronous fan-out. `failures` holds a short message for each
/// handler that panicked so callers can surface actionable diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PublishReport {
    pub attempted: usize,
    pub delivered: usize,
    pub failed: usize,
    pub failures: Vec<String>,
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    let message = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "未知 panic".to_string());
    let trimmed = message.trim();
    if trimmed.is_empty() {
        "未知 panic".into()
    } else {
        trimmed.chars().take(200).collect()
    }
}

/// Small synchronous fan-out hub. Publication never happens while the
/// subscriber list lock is held, and a panicking subscriber cannot prevent
/// later subscribers from receiving the event.
#[derive(Default)]
pub struct EventHub {
    next_id: AtomicU64,
    handlers: RwLock<Vec<Entry>>,
}

impl EventHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn subscribe<F>(&self, handler: F) -> SubscriptionId
    where
        F: Fn(&LoomEvent) + Send + Sync + 'static,
    {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        self.handlers
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .push(Entry {
                id,
                handler: Arc::new(handler),
            });
        SubscriptionId(id)
    }

    pub fn unsubscribe(&self, id: SubscriptionId) -> bool {
        let mut handlers = self.handlers.write().unwrap_or_else(|p| p.into_inner());
        let before = handlers.len();
        handlers.retain(|entry| entry.id != id.0);
        handlers.len() != before
    }

    pub fn subscriber_count(&self) -> usize {
        self.handlers.read().unwrap_or_else(|p| p.into_inner()).len()
    }

    /// Deliver to a snapshot of current subscribers. Returns per-handler
    /// delivery counts; a panicking handler is counted as failed and does not
    /// stop later handlers.
    pub fn publish(&self, event: &LoomEvent) -> PublishReport {
        let handlers: Vec<Handler> = self
            .handlers
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|entry| entry.handler.clone())
            .collect();
        let mut report = PublishReport {
            attempted: handlers.len(),
            ..PublishReport::default()
        };
        for handler in &handlers {
            match catch_unwind(AssertUnwindSafe(|| handler(event))) {
                Ok(()) => report.delivered += 1,
                Err(payload) => {
                    report.failed += 1;
                    report.failures.push(panic_message(payload));
                }
            }
        }
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;
    use serde_json::json;

    fn recording(id: &str) -> LoomEvent {
        LoomEvent::Recording(RecordingEvent {
            source: EventSource::BililiveRecorder,
            event: WebhookEvent {
                id: id.into(),
                event_type: "FileClosed".into(),
                raw_type: "recording.output.closed".into(),
                occurred_at: None,
                received_at: Utc::now(),
                room_id: Some(1),
                room_name: "room".into(),
                title: "title".into(),
                session_id: Some("s".into()),
                relative_path: Some("1/a.flv".into()),
                absolute_path: None,
                records_root: None,
                file_size: Some(1),
                duration_seconds: None,
                raw: json!({}),
            },
        })
    }

    #[test]
    fn subscribers_receive_typed_events_and_can_unsubscribe() {
        let hub = EventHub::new();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let first = hub.subscribe(move |event| {
            let LoomEvent::Recording(recording) = event else {
                return;
            };
            sink.lock().unwrap().push(recording.event.id.clone());
        });
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        hub.subscribe(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let report = hub.publish(&recording("e1"));
        assert_eq!((report.attempted, report.delivered, report.failed), (2, 2, 0));
        assert_eq!(*seen.lock().unwrap(), vec!["e1".to_string()]);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(hub.unsubscribe(first));
        assert!(!hub.unsubscribe(first));
        assert_eq!(hub.publish(&recording("e2")).delivered, 1);
        assert_eq!(*seen.lock().unwrap(), vec!["e1".to_string()]);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(hub.subscriber_count(), 1);
    }

    #[test]
    fn panicking_subscriber_does_not_block_later_subscribers() {
        let hub = EventHub::new();
        hub.subscribe(|_| panic!("intentional subscriber failure"));
        let delivered = Arc::new(AtomicUsize::new(0));
        let counter = delivered.clone();
        hub.subscribe(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let report = hub.publish(&recording("e"));
        assert_eq!((report.attempted, report.delivered, report.failed), (2, 1, 1));
        assert_eq!(report.failures, vec!["intentional subscriber failure".to_string()]);
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
    }
}
