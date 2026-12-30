//! Group brief stream interruptions (断播归并) for one room into a single live
//! event when the next session starts within a configurable gap.
//!
//! Pure grouping plus the span tracker used by the automation pipeline. When a
//! recording ends shortly after the previous one of the same room/account/rule,
//! the automatic upload is planned as an append (新增分 P) to the previous
//! submitted video instead of creating a new submission.

use crate::models::WebhookEvent;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// `(started_at, ended_at)` of one completed recording file.
pub type RecordingSpan = (DateTime<Utc>, DateTime<Utc>);

fn duration_start(event: &WebhookEvent, ended: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let seconds = event
        .duration_seconds
        .filter(|value| value.is_finite() && *value > 0.0)?;
    // Clamp absurd reported durations so the chrono duration cannot overflow.
    let ms = (seconds.min(31.0 * 24.0 * 3600.0) * 1000.0) as i64;
    Some(ended - chrono::Duration::milliseconds(ms))
}

/// A close event can stand alone only when it reports a usable duration.
pub fn span_from_event(event: &WebhookEvent) -> Option<RecordingSpan> {
    if event.event_type != "FileClosed" {
        return None;
    }
    event.room_id?;
    let ended = event.occurred_at.unwrap_or(event.received_at);
    let started = duration_start(event, ended)?;
    (started < ended).then_some((started, ended))
}

type FileKey = (crate::events::EventSource, u32, Option<String>, String);

#[derive(Debug, Default, Clone)]
pub struct RecordingSpanTracker {
    opened: HashMap<FileKey, DateTime<Utc>>,
}

impl RecordingSpanTracker {
    pub fn observe(&mut self, source: crate::events::EventSource, event: &WebhookEvent) -> Option<RecordingSpan> {
        let room = event.room_id?;
        let at = event.occurred_at.unwrap_or(event.received_at);
        let path = event.relative_path.as_deref().or(event.absolute_path.as_deref())
            .filter(|path| !path.trim().is_empty());
        if event.event_type == "SessionEnded" || event.event_type == "StreamEnded" {
            if let Some(session) = &event.session_id {
                self.opened.retain(|(src, id, active, _), _| {
                    *src != source || *id != room || active.as_ref() != Some(session)
                });
            }
            return None;
        }
        let key = path.map(|path| (source, room, event.session_id.clone(), path.replace('\\', "/")));
        match event.event_type.as_str() {
            "FileOpening" => {
                if let Some(key) = key {
                    let expiry = at - chrono::Duration::hours(36);
                    self.opened.retain(|_, opened| *opened >= expiry);
                    if self.opened.len() < 4096 {
                        self.opened.entry(key).and_modify(|opened| *opened = (*opened).min(at)).or_insert(at);
                    }
                }
                None
            }
            "FileClosed" => {
                let opened = key.and_then(|key| self.opened.remove(&key));
                span_from_event(event).or_else(|| opened.filter(|opened| *opened < at).map(|opened| (opened, at)))
            }
            _ => None,
        }
    }
}

/// Flattened upload-record view used to decide whether a new recording should
/// append to the previous submission of the same chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BreakMergeRecord {
    pub id: String,
    pub room_id: Option<u32>,
    pub account_id: String,
    pub rule_id: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub created_at: Option<DateTime<Utc>>,
    /// Submitted/approved video id when this recording can be appended to.
    pub append_target: Option<String>,
}

/// Return the append target (BV id) for `current` when the immediately
/// preceding record of the same room/account/rule ended within
/// `window_minutes` before `current` started. A previous pending/failed/rejected
/// recording or a missing target breaks the chain instead of reaching further
/// back to an older video.
pub fn previous_append_target(
    records: &[BreakMergeRecord],
    current: &BreakMergeRecord,
    window_minutes: u64,
) -> Option<String> {
    if window_minutes == 0 {
        return None;
    }
    let room_id = current.room_id?;
    let account_id = current.account_id.trim();
    if account_id.is_empty() {
        return None;
    }
    let rule_id = current
        .rule_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;
    let current_start = current.started_at?;
    let max_gap = (window_minutes as i64).saturating_mul(60);
    let previous = records
        .iter()
        .filter(|record| record.id != current.id)
        .filter(|record| record.room_id == Some(room_id))
        .filter(|record| record.account_id.trim() == account_id)
        .filter(|record| record.rule_id.as_deref() == Some(rule_id))
        .filter(|record| record.started_at.is_some() && record.ended_at.is_some())
        .filter(|record| record.ended_at.is_some_and(|ended| ended <= current_start))
        .max_by(|left, right| {
            left.ended_at
                .cmp(&right.ended_at)
                .then(left.created_at.cmp(&right.created_at))
                .then(left.started_at.cmp(&right.started_at))
                .then(left.id.cmp(&right.id))
        })?;
    let ended = previous.ended_at?;
    let gap = (current_start - ended).num_seconds();
    if gap < 0 || gap > max_gap {
        return None;
    }
    previous
        .append_target
        .as_deref()
        .map(str::trim)
        .filter(|target| !target.is_empty())
        .map(str::to_owned)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BreakSpan {
    pub id: String,
    pub room_id: u32,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BreakGroup {
    pub room_id: u32,
    /// Session ids ordered by start time.
    pub sessions: Vec<String>,
    /// Gaps in seconds between consecutive sessions in this group.
    pub gaps_seconds: Vec<i64>,
}

impl BreakGroup {
    pub fn is_merged(&self) -> bool {
        self.sessions.len() > 1
    }
}

/// Group sessions of the same room whose gap between `ended_at` and the next
/// `started_at` is between 0 and `window_minutes`. A disabled window (0) or
/// missing end time starts a new group. Input order does not matter.
pub fn group_breaks(spans: &[BreakSpan], window_minutes: u64) -> Vec<BreakGroup> {
    if window_minutes == 0 {
        return Vec::new();
    }
    let max_gap = (window_minutes as i64).saturating_mul(60);
    let mut sorted: Vec<&BreakSpan> = spans.iter().collect();
    sorted.sort_by(|left, right| {
        left.room_id
            .cmp(&right.room_id)
            .then(left.started_at.cmp(&right.started_at))
            .then(left.id.cmp(&right.id))
    });
    let mut groups: Vec<BreakGroup> = Vec::new();
    let mut current: Option<(BreakGroup, Option<DateTime<Utc>>)> = None;
    for span in sorted {
        match current.as_mut() {
            Some((group, last_end))
                if group.room_id == span.room_id
                    && group.sessions.last() != Some(&span.id) =>
            {
                let gap = last_end.map(|end| (span.started_at - end).num_seconds());
                if let Some(gap) = gap.filter(|gap| (0..=max_gap).contains(gap)) {
                    group.sessions.push(span.id.clone());
                    group.gaps_seconds.push(gap);
                    *last_end = span
                        .ended_at
                        .filter(|end| *end >= span.started_at);
                    continue;
                }
                // Gap too large, overlapping, or unknown previous end: close.
                let finished = current.take().expect("current exists");
                groups.push(finished.0);
            }
            Some(_) => {
                let finished = current.take().expect("current exists");
                groups.push(finished.0);
            }
            None => {}
        }
        let end = span.ended_at.filter(|end| *end >= span.started_at);
        current = Some((
            BreakGroup {
                room_id: span.room_id,
                sessions: vec![span.id.clone()],
                gaps_seconds: Vec::new(),
            },
            end,
        ));
    }
    if let Some((group, _)) = current {
        groups.push(group);
    }
    groups
}

/// Groups that actually merged two or more sessions.
pub fn merged_breaks(spans: &[BreakSpan], window_minutes: u64) -> Vec<BreakGroup> {
    group_breaks(spans, window_minutes)
        .into_iter()
        .filter(BreakGroup::is_merged)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, 0).unwrap() + chrono::Duration::minutes(minute as i64)
    }

    fn span(id: &str, room: u32, start: u32, end: Option<u32>) -> BreakSpan {
        BreakSpan {
            id: id.into(),
            room_id: room,
            started_at: at(start),
            ended_at: end.map(at),
        }
    }

    #[test]
    fn merges_short_breaks_within_one_room_and_keeps_rooms_apart() {
        let spans = vec![
            span("b", 1, 30, Some(80)),
            span("a", 1, 0, Some(30)),
            span("c", 1, 85, Some(120)),
            span("d", 2, 10, Some(20)),
            span("e", 2, 200, Some(230)),
        ];
        let groups = group_breaks(&spans, 30);
        assert_eq!(groups.len(), 3);
        let room1 = groups.iter().find(|g| g.room_id == 1 && g.is_merged()).unwrap();
        assert_eq!(room1.sessions, vec!["a", "b", "c"]);
        assert_eq!(room1.gaps_seconds, vec![0, 300]);
        let room2 = groups.iter().filter(|g| g.room_id == 2).collect::<Vec<_>>();
        assert_eq!(room2.len(), 2, "200-minute gap must split");
        assert!(room2.iter().all(|g| !g.is_merged()));
    }

    #[test]
    fn boundary_gap_overlaps_and_missing_end_are_handled() {
        // Exactly the window is merged; one second over starts a new group.
        let spans = vec![span("a", 1, 0, Some(10)), span("b", 1, 40, Some(50)), span("c", 1, 91, Some(100))];
        let groups = merged_breaks(&spans, 30);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].sessions, vec!["a", "b"]);
        // Missing ended_at: the next session is measured from its start, so a
        // session that overlaps cannot merge into the previous group.
        let spans = vec![span("a", 1, 0, None), span("b", 1, 5, Some(10))];
        let groups = group_breaks(&spans, 30);
        assert_eq!(groups.len(), 2);
        // Disabled window never merges.
        assert!(group_breaks(&[span("a", 1, 0, Some(1)), span("b", 1, 2, Some(3))], 0).is_empty());
    }

    fn recording_event(
        kind: &str,
        room: u32,
        at: DateTime<Utc>,
        duration: Option<f64>,
    ) -> WebhookEvent {
        WebhookEvent {
            id: format!("{kind}-{room}-{}", at.timestamp()),
            event_type: kind.into(),
            raw_type: kind.into(),
            occurred_at: Some(at),
            received_at: at,
            room_id: Some(room),
            room_name: "主播".into(),
            title: "直播".into(),
            session_id: None,
            relative_path: Some("room/file.flv".into()),
            absolute_path: None,
            records_root: None,
            file_size: None,
            duration_seconds: duration,
            raw: serde_json::json!({}),
        }
    }

    #[test]
    fn span_tracker_requires_duration_or_matching_opening() {
        let base = at(0);
        let mut tracker = RecordingSpanTracker::default();
        // No duration: use the preceding FileOpening time (DDTV/oneLiveRec).
        assert!(tracker.observe(crate::events::EventSource::Ddtv, &recording_event("FileOpening", 5440, base, None)).is_none());
        let closed = tracker
            .observe(crate::events::EventSource::Ddtv, &recording_event("FileClosed", 5440, base + chrono::Duration::minutes(30), None))
            .unwrap();
        assert_eq!(closed, (base, base + chrono::Duration::minutes(30)));
        // Duration present: media start is end - duration, regardless of the
        // (possibly late) opening event.
        tracker.observe(crate::events::EventSource::Ddtv, &recording_event("FileOpening", 5441, base, None));
        let closed = tracker
            .observe(crate::events::EventSource::Ddtv, &recording_event("FileClosed", 5441, base + chrono::Duration::minutes(20), Some(600.0)))
            .unwrap();
        assert_eq!(closed, (base + chrono::Duration::minutes(10), base + chrono::Duration::minutes(20)));
        // A close alone must not borrow a start from another source, file or room.
        let alone = base + chrono::Duration::hours(2);
        assert_eq!(
            tracker.observe(crate::events::EventSource::Ddtv, &recording_event("FileClosed", 5442, alone, None)),
            None
        );
        assert_eq!(span_from_event(&recording_event("FileClosed", 5442, alone, None)), None);
        let opening = recording_event("FileOpening", 7, base, None);
        let closing = recording_event("FileClosed", 7, alone, None);
        tracker.observe(crate::events::EventSource::Ddtv, &opening);
        assert!(tracker.observe(crate::events::EventSource::OneliveRec, &closing).is_none());
        let mut other = closing.clone();
        other.session_id = Some("other".into());
        assert!(tracker.observe(crate::events::EventSource::Ddtv, &other).is_none());
        assert_eq!(tracker.observe(crate::events::EventSource::Ddtv, &closing), Some((base, alone)));
        assert!(span_from_event(&recording_event("FileOpening", 5442, alone, Some(10.0))).is_none());
        assert!(span_from_event(&recording_event("FileClosed", 5442, alone, Some(60.0)))
            .is_some_and(|(start, _)| start == alone - chrono::Duration::seconds(60)));
    }

    fn merge_record(
        id: &str,
        room: u32,
        rule: &str,
        account: &str,
        start_min: u32,
        end_min: u32,
        target: Option<&str>,
    ) -> BreakMergeRecord {
        BreakMergeRecord {
            id: id.into(),
            room_id: Some(room),
            account_id: account.into(),
            rule_id: Some(rule.into()),
            started_at: Some(at(start_min)),
            ended_at: Some(at(end_min)),
            created_at: Some(at(end_min)),
            append_target: target.map(str::to_owned),
        }
    }

    #[test]
    fn previous_append_target_requires_adjacent_chain_member_within_window() {
        let records = vec![
            merge_record("first", 1, "rule-a", "acct", 0, 10, Some("BV1first")),
            merge_record("second", 1, "rule-a", "acct", 15, 25, Some("BV1first")),
        ];
        let current = |start_min: u32| BreakMergeRecord {
            id: "current".into(),
            room_id: Some(1),
            account_id: "acct".into(),
            rule_id: Some("rule-a".into()),
            started_at: Some(at(start_min)),
            ended_at: Some(at(start_min + 10)),
            created_at: None,
            append_target: None,
        };
        // Within the window after the immediately previous recording.
        assert_eq!(previous_append_target(&records, &current(35), 30).as_deref(), Some("BV1first"));
        // Exactly at the window boundary still merges; one second over does not.
        assert_eq!(previous_append_target(&records, &current(55), 30).as_deref(), Some("BV1first"));
        assert_eq!(previous_append_target(&records, &current(56), 30), None);
        // Disabled window never merges.
        assert_eq!(previous_append_target(&records, &current(35), 0), None);
        // Different account/rule or room is a separate chain.
        let mut other = current(35);
        other.account_id = "other".into();
        assert_eq!(previous_append_target(&records, &other, 30), None);
        let mut other = current(35);
        other.rule_id = Some("rule-b".into());
        assert_eq!(previous_append_target(&records, &other, 30), None);
        // The latest preceding recording with no usable target (Pending /
        // Failed / Rejected) breaks the chain instead of skipping to the first.
        let mut broken = records.clone();
        broken.push(merge_record("pending", 1, "rule-a", "acct", 30, 35, None));
        assert_eq!(previous_append_target(&broken, &current(40), 30), None);
        // Earlier recordings outside the window are irrelevant even if they
        // have a target.
        let old = vec![merge_record("first", 1, "rule-a", "acct", 0, 10, Some("BV1first"))];
        assert_eq!(previous_append_target(&old, &current(60), 30), None);
        // Overlapping records (negative gap) never merge.
        assert_eq!(previous_append_target(&records, &current(8), 30), None);
    }
}
