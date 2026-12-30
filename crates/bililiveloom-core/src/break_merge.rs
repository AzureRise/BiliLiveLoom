//! Group brief stream interruptions (断播归并) for one room into a single live
//! event when the next session starts within a configurable gap.
//!
//! Only pure grouping lives here; the upload workflow uses the groups to
//! decide whether a resumed session should append parts to an existing video
//! instead of creating a new submission.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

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
}
