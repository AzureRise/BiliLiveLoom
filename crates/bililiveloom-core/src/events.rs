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
    Custom,
    External,
}

impl EventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FfmpegInternal => "ffmpeg_internal",
            Self::BililiveRecorder => "bililive_recorder",
            Self::Blrec => "blrec",
            Self::Custom => "custom",
            Self::External => "external",
        }
    }
}

/// A normalized recording event plus its trusted-origin classification.
#[derive(Debug, Clone)]
pub struct RecordingEvent {
    pub source: EventSource,
    pub event: WebhookEvent,
}

/// Typed events available to in-process subscribers.
#[derive(Debug, Clone)]
pub enum LoomEvent {
    Recording(RecordingEvent),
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

    /// Deliver to a snapshot of current subscribers. Returns delivery count.
    pub fn publish(&self, event: &LoomEvent) -> usize {
        let handlers: Vec<Handler> = self
            .handlers
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|entry| entry.handler.clone())
            .collect();
        for handler in &handlers {
            let _ = catch_unwind(AssertUnwindSafe(|| handler(event)));
        }
        handlers.len()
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
            if let LoomEvent::Recording(recording) = event {
                sink.lock().unwrap().push(recording.event.id.clone());
            }
        });
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        hub.subscribe(move |_| {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(hub.publish(&recording("e1")), 2);
        assert_eq!(*seen.lock().unwrap(), vec!["e1".to_string()]);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(hub.unsubscribe(first));
        assert!(!hub.unsubscribe(first));
        hub.publish(&recording("e2"));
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
        assert_eq!(hub.publish(&recording("e")), 2);
        assert_eq!(delivered.load(Ordering::SeqCst), 1);
    }
}
