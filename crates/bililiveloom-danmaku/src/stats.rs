// BiliLiveLoom danmaku engine — independent implementation.
//
// Bounded per-kind counters and distinct-sender sets follow the phase-0 design
// in docs/phase0-danmaku-binding.md §3.6. This file is part of BiliLiveLoom and
// is licensed GPL-3.0-or-later.

//! Bounded content counters for the future session actor.
//!
//! The actor owns sequencing, deduplication and the full session accounting
//! (written/buffered/dropped). This module only provides the small, pure
//! pieces that need bounded state:
//!
//! * [`KindCounts`] — accepted-row counters per parsed kind.
//! * [`UniqueUidTracker`] — distinct non-zero sender uids for chat, gift,
//!   SuperChat and guard, bounded *per kind* so hostile traffic cannot grow
//!   memory without limit. Reaching the bound sets `truncated` and further new
//!   uids are counted as truncated rather than inserted.
//!
//! Counters are for accepted, non-duplicate events. Callers should call
//! [`UniqueUidTracker::observe`] and [`KindCounts::record`] only after their
//! dedup gate has accepted the event.

use crate::event::{DanmakuEvent, DanmakuEventKind};
use std::collections::HashSet;

/// Default cap on distinct sender uids per kind (phase-0 §3.6).
pub const DEFAULT_MAX_UNIQUE_UIDS_PER_KIND: usize = 100_000;

/// Accepted event counts by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct KindCounts {
    /// Text chat rows.
    pub chat: u64,
    /// Gift rows.
    pub gift: u64,
    /// SuperChat rows.
    pub super_chat: u64,
    /// Guard rows.
    pub guard: u64,
    /// Room-change rows.
    pub room_change: u64,
    /// `INTERACT_WORD` events (never XML rows).
    pub interact: u64,
    /// Room lifecycle status events (never XML rows).
    pub room_status: u64,
    /// Room statistics events (never XML rows).
    pub room_stats: u64,
}

impl KindCounts {
    /// Count one accepted event of its kind.
    pub fn record(&mut self, event: &DanmakuEvent) {
        match event.kind {
            DanmakuEventKind::Chat { .. } => self.chat = self.chat.saturating_add(1),
            DanmakuEventKind::Gift { .. } => self.gift = self.gift.saturating_add(1),
            DanmakuEventKind::GuardBuy { .. } => self.guard = self.guard.saturating_add(1),
            DanmakuEventKind::SuperChat { .. } => self.super_chat = self.super_chat.saturating_add(1),
            DanmakuEventKind::RoomChange { .. } => {
                self.room_change = self.room_change.saturating_add(1)
            }
            DanmakuEventKind::Interact { .. } => self.interact = self.interact.saturating_add(1),
            DanmakuEventKind::RoomStatus { .. } => {
                self.room_status = self.room_status.saturating_add(1)
            }
            DanmakuEventKind::RoomStats { .. } => self.room_stats = self.room_stats.saturating_add(1),
        }
    }

    /// Sum of all counters.
    pub fn total(&self) -> u64 {
        [
            self.chat,
            self.gift,
            self.super_chat,
            self.guard,
            self.room_change,
            self.interact,
            self.room_status,
            self.room_stats,
        ]
        .into_iter()
        .fold(0u64, u64::saturating_add)
    }

    /// Sum of the five XML-recordable counters.
    pub fn xml_recordable(&self) -> u64 {
        [
            self.chat,
            self.gift,
            self.super_chat,
            self.guard,
            self.room_change,
        ]
        .into_iter()
        .fold(0u64, u64::saturating_add)
    }
}

/// Snapshot of distinct sender uids per XML-recordable kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UniqueUidCounts {
    /// Distinct non-zero uids in chat events.
    pub chat: u64,
    /// Distinct non-zero uids in gift events.
    pub gift: u64,
    /// Distinct non-zero uids in SuperChat events.
    pub super_chat: u64,
    /// Distinct non-zero uids in guard events.
    pub guard: u64,
    /// At least one kind reached its cap and further new uids were not stored.
    pub truncated: bool,
}

/// Bounded distinct-sender sets for chat, gift, SuperChat and guard.
///
/// uids equal to zero are ignored (anonymous/absent). Each kind has its own
/// set capped at `max_per_kind`; once a set is full, new uids are not inserted
/// and the tracker reports `truncated` (it never grows without bound).
#[derive(Debug, Clone)]
pub struct UniqueUidTracker {
    max_per_kind: usize,
    chat: HashSet<u64>,
    gift: HashSet<u64>,
    super_chat: HashSet<u64>,
    guard: HashSet<u64>,
    truncated: bool,
}

impl Default for UniqueUidTracker {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_UNIQUE_UIDS_PER_KIND)
    }
}

impl UniqueUidTracker {
    /// Create a tracker whose per-kind sets hold at most `max_per_kind` uids.
    /// A cap of zero disables storage and marks the counts truncated as soon
    /// as a non-zero uid is seen.
    pub fn new(max_per_kind: usize) -> Self {
        Self {
            max_per_kind,
            chat: HashSet::new(),
            gift: HashSet::new(),
            super_chat: HashSet::new(),
            guard: HashSet::new(),
            truncated: false,
        }
    }

    /// Record the sender of an accepted, non-duplicate event. Returns `true`
    /// when a new uid was inserted.
    pub fn observe(&mut self, event: &DanmakuEvent) -> bool {
        let (set, uid) = match &event.kind {
            DanmakuEventKind::Chat { uid, .. } => (&mut self.chat, *uid),
            DanmakuEventKind::Gift { uid, .. } => (&mut self.gift, *uid),
            DanmakuEventKind::GuardBuy { uid, .. } => (&mut self.guard, *uid),
            DanmakuEventKind::SuperChat { uid, .. } => (&mut self.super_chat, *uid),
            // Room changes have no sender; interact/room events are not part of
            // the documented UID stats.
            _ => return false,
        };
        if uid == 0 || set.contains(&uid) {
            return false;
        }
        if set.len() >= self.max_per_kind {
            self.truncated = true;
            return false;
        }
        set.insert(uid)
    }

    /// Current distinct uid counts.
    pub fn counts(&self) -> UniqueUidCounts {
        let count = |set: &HashSet<u64>| u64::try_from(set.len()).unwrap_or(u64::MAX);
        UniqueUidCounts {
            chat: count(&self.chat),
            gift: count(&self.gift),
            super_chat: count(&self.super_chat),
            guard: count(&self.guard),
            truncated: self.truncated,
        }
    }

    /// Whether any per-kind cap was reached.
    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// Number of uids currently stored across all kinds.
    pub fn stored(&self) -> usize {
        self.chat.len() + self.gift.len() + self.super_chat.len() + self.guard.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{RawRetention, ReceiveStamp, parse_notification};

    fn event(cmd: &str, data: serde_json::Value) -> DanmakuEvent {
        let mut value = serde_json::json!({"cmd": cmd});
        if cmd == "DANMU_MSG" {
            value = data;
        } else {
            value["data"] = data;
        }
        parse_notification(
            &serde_json::to_vec(&value).unwrap(),
            &ReceiveStamp::new(0, 1_700_000_000_000),
            RawRetention::off(),
        )
        .into_event()
        .expect("fixture should parse")
    }

    fn chat(uid: u64) -> DanmakuEvent {
        event(
            "DANMU_MSG",
            serde_json::json!({"cmd": "DANMU_MSG", "info": [[0, 1, 25, 0], "x", [uid, "u"]]}),
        )
    }

    fn gift(uid: u64) -> DanmakuEvent {
        event(
            "SEND_GIFT",
            serde_json::json!({"uid": uid, "uname": "u", "giftName": "g", "num": 1}),
        )
    }

    fn guard(uid: u64) -> DanmakuEvent {
        event(
            "GUARD_BUY",
            serde_json::json!({"uid": uid, "username": "u", "guard_level": 3, "num": 1}),
        )
    }

    fn sc(uid: u64) -> DanmakuEvent {
        event(
            "SUPER_CHAT_MESSAGE",
            serde_json::json!({"uid": uid, "user_info": {"uname": "u"}, "message": "m", "price": 1, "time": 1}),
        )
    }

    #[test]
    fn kind_counts_increment_each_kind_and_sum() {
        let mut counts = KindCounts::default();
        counts.record(&chat(1));
        counts.record(&chat(2));
        counts.record(&gift(3));
        counts.record(&guard(4));
        counts.record(&sc(5));
        counts.record(&event(
            "ROOM_CHANGE",
            serde_json::json!({"title": "t", "area_name": "a", "parent_area_name": "p"}),
        ));
        counts.record(&event(
            "INTERACT_WORD",
            serde_json::json!({"uid": 1, "uname": "u", "msg_type": 2}),
        ));
        counts.record(&event("PREPARING", serde_json::json!({})));
        counts.record(&event(
            "ROOM_REAL_TIME_MESSAGE_UPDATE",
            serde_json::json!({"fans": 1}),
        ));
        assert_eq!(counts.chat, 2);
        assert_eq!(counts.gift, 1);
        assert_eq!(counts.guard, 1);
        assert_eq!(counts.super_chat, 1);
        assert_eq!(counts.room_change, 1);
        assert_eq!(counts.interact, 1);
        assert_eq!(counts.room_status, 1);
        assert_eq!(counts.room_stats, 1);
        assert_eq!(counts.total(), 9);
        assert_eq!(counts.xml_recordable(), 6);
    }

    #[test]
    fn unique_uids_are_per_kind_and_ignore_zero() {
        let mut tracker = UniqueUidTracker::new(10);
        assert!(tracker.observe(&chat(1)));
        assert!(!tracker.observe(&chat(1)), "same uid in same kind is not new");
        assert!(tracker.observe(&chat(2)));
        assert!(tracker.observe(&gift(1)), "same uid in another kind is new");
        assert!(tracker.observe(&guard(7)));
        assert!(tracker.observe(&sc(8)));
        assert!(!tracker.observe(&chat(0)), "uid 0 is not counted");
        // Non-uid events and room changes are ignored.
        assert!(!tracker.observe(&event(
            "ROOM_CHANGE",
            serde_json::json!({"title": "t"})
        )));
        assert!(!tracker.observe(&event(
            "INTERACT_WORD",
            serde_json::json!({"uid": 9, "uname": "u", "msg_type": 2})
        )));
        assert_eq!(
            tracker.counts(),
            UniqueUidCounts {
                chat: 2,
                gift: 1,
                super_chat: 1,
                guard: 1,
                truncated: false,
            }
        );
        assert_eq!(tracker.stored(), 5);
        assert!(!tracker.is_truncated());
    }

    #[test]
    fn uid_caps_are_enforced_per_kind_and_mark_truncation() {
        let mut tracker = UniqueUidTracker::new(2);
        assert!(tracker.observe(&chat(1)));
        assert!(tracker.observe(&chat(2)));
        assert!(!tracker.observe(&chat(3)), "cap reached: not stored");
        assert!(tracker.is_truncated());
        assert_eq!(tracker.counts().chat, 2);
        assert_eq!(tracker.counts().truncated, true);
        // A different kind still has its own capacity.
        assert!(tracker.observe(&gift(1)));
        assert!(tracker.observe(&gift(2)));
        assert!(!tracker.observe(&gift(3)));
        assert_eq!(tracker.counts().gift, 2);
        // Existing uids remain idempotent after the cap is reached.
        assert!(!tracker.observe(&chat(1)));
        assert_eq!(tracker.stored(), 4);

        let mut disabled = UniqueUidTracker::new(0);
        assert!(!disabled.observe(&chat(1)));
        assert!(disabled.is_truncated());
        assert_eq!(disabled.stored(), 0);
        assert_eq!(disabled.counts().chat, 0);
    }

    #[test]
    fn default_cap_matches_the_phase_zero_constant() {
        assert_eq!(DEFAULT_MAX_UNIQUE_UIDS_PER_KIND, 100_000);
        let tracker = UniqueUidTracker::default();
        assert_eq!(tracker.max_per_kind, 100_000);
        assert_eq!(tracker.counts(), UniqueUidCounts::default());
    }
}
