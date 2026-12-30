//! Desktop room-list organisation preferences: groups, pinned rooms, manual
//! order and view mode.
//!
//! Stored in `<data_dir>/room-prefs.json`, separate from the recording domain
//! store so UI layout never mutates domain entities. Loading never fails: a
//! missing or corrupt file yields default preferences. Only known fields are
//! written back, in a normalised form.

use crate::models::RecorderRoom;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub const FILE: &str = "room-prefs.json";
const VERSION: u8 = 1;
const MAX_GROUPS: usize = 24;
const MAX_GROUP_NAME_CHARS: usize = 24;
const MAX_ROOMS: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoomView {
    #[default]
    Cards,
    List,
}

/// Per-room organisation entry. Absent fields use their defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RoomPref {
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Manual order rank. `None` falls back to the room id after rooms that
    /// carry an explicit rank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<u32>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomPrefs {
    pub version: u8,
    pub view: RoomView,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rooms: BTreeMap<u32, RoomPref>,
}

impl Default for RoomPrefs {
    fn default() -> Self {
        Self {
            version: VERSION,
            view: RoomView::Cards,
            groups: Vec::new(),
            rooms: BTreeMap::new(),
        }
    }
}

impl RoomPrefs {
    /// Load preferences from `data_dir`. Missing, unreadable or invalid files
    /// yield defaults (the desktop never fails to open because of UI layout).
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE);
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        let Ok(mut prefs) = serde_json::from_slice::<RoomPrefs>(&bytes) else {
            return Self::default();
        };
        if prefs.version > VERSION {
            return Self::default();
        }
        prefs.version = VERSION;
        prefs.normalize();
        prefs
    }

    /// Atomically write the normalised preferences.
    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        let mut next = self.clone();
        next.version = VERSION;
        next.normalize();
        let data = serde_json::to_vec_pretty(&next)
            .map_err(|_| "无法编码直播间分组设置。".to_owned())?;
        crate::fsutil::write_atomic(&data_dir.join(FILE), &data)
            .map_err(|_| "无法写入直播间分组设置。".to_owned())
    }

    fn normalize(&mut self) {
        let mut groups = Vec::new();
        for raw in self.groups.drain(..) {
            let name = raw.trim();
            if name.is_empty()
                || name.chars().count() > MAX_GROUP_NAME_CHARS
                || groups.iter().any(|existing| existing == name)
                || groups.len() >= MAX_GROUPS
            {
                continue;
            }
            groups.push(name.to_string());
        }
        for pref in self.rooms.values_mut() {
            if let Some(group) = pref.group.take() {
                let name = group.trim().to_string();
                if groups.iter().any(|existing| existing == &name) {
                    pref.group = Some(name);
                }
            }
        }
        self.groups = groups;
        if self.rooms.len() > MAX_ROOMS {
            let keep: Vec<u32> = self.rooms.keys().copied().take(MAX_ROOMS).collect();
            self.rooms.retain(|id, _| keep.contains(id));
        }
    }

    pub fn pref(&self, room_id: u32) -> Option<&RoomPref> {
        self.rooms.get(&room_id)
    }

    pub fn is_pinned(&self, room_id: u32) -> bool {
        self.rooms.get(&room_id).is_some_and(|pref| pref.pinned)
    }

    pub fn group_of(&self, room_id: u32) -> Option<&str> {
        self.rooms
            .get(&room_id)
            .and_then(|pref| pref.group.as_deref())
    }

    pub fn set_view(&mut self, view: RoomView) -> bool {
        if self.view == view {
            return false;
        }
        self.view = view;
        true
    }

    /// Pin or unpin a room. Pinning moves the room into the pinned section
    /// without discarding its manual rank or group.
    pub fn set_pinned(&mut self, room_id: u32, pinned: bool) -> bool {
        if self.is_pinned(room_id) == pinned {
            return false;
        }
        let pref = self.rooms.entry(room_id).or_default();
        pref.pinned = pinned;
        self.cleanup(room_id);
        true
    }

    /// Add a group name. Returns false for empty, overlong, duplicate names or
    /// when the group limit is reached.
    pub fn add_group(&mut self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty()
            || name.chars().count() > MAX_GROUP_NAME_CHARS
            || self.groups.len() >= MAX_GROUPS
            || self.groups.iter().any(|existing| existing == name)
        {
            return false;
        }
        self.groups.push(name.to_string());
        true
    }

    /// Move a room into a group (`None` = ungrouped). Unknown group names are
    /// rejected and leave the room unchanged.
    pub fn set_group(&mut self, room_id: u32, group: Option<&str>) -> bool {
        let group = match group {
            None => None,
            Some(name) => match self.groups.iter().find(|existing| existing.as_str() == name) {
                Some(existing) => Some(existing.clone()),
                None => return false,
            },
        };
        if self.group_of(room_id) == group.as_deref() {
            return false;
        }
        let pref = self.rooms.entry(room_id).or_default();
        pref.group = group;
        self.cleanup(room_id);
        true
    }

    /// Delete a group; rooms in it become ungrouped.
    pub fn remove_group(&mut self, name: &str) -> bool {
        let Some(index) = self.groups.iter().position(|existing| existing == name) else {
            return false;
        };
        self.groups.remove(index);
        for pref in self.rooms.values_mut() {
            if pref.group.as_deref() == Some(name) {
                pref.group = None;
            }
        }
        self.rooms.retain(|_, pref| !pref.is_empty());
        true
    }

    /// Move a room one step up/down within its pinned section. `ordered_ids`
    /// is the full room pool already sorted by the current preferences.
    /// Reassigns explicit ranks for every room so the new order is stable.
    pub fn move_room(&mut self, room_id: u32, offset: isize, ordered_ids: &[u32]) -> bool {
        let Some(index) = ordered_ids.iter().position(|id| *id == room_id) else {
            return false;
        };
        let Some(target) = index.checked_add_signed(offset) else {
            return false;
        };
        if target >= ordered_ids.len() {
            return false;
        }
        // Pinned and unpinned rooms are separate sections; a move never
        // crosses the boundary (use pin/unpin instead).
        if self.is_pinned(room_id) != self.is_pinned(ordered_ids[target]) {
            return false;
        }
        let mut ids = ordered_ids.to_vec();
        ids.swap(index, target);
        for (rank, id) in ids.iter().enumerate() {
            self.rooms.entry(*id).or_default().order = Some(rank as u32);
        }
        true
    }

    fn cleanup(&mut self, room_id: u32) {
        if self.rooms.get(&room_id).is_some_and(RoomPref::is_empty) {
            self.rooms.remove(&room_id);
        }
    }

    /// Sort rooms for display: pinned first, then explicit manual rank, then
    /// room id as a stable fallback.
    pub fn sort_rooms(&self, rooms: &mut [RecorderRoom]) {
        rooms.sort_by_key(|room| {
            let pref = self.rooms.get(&room.room_id);
            let pinned = pref.is_some_and(|pref| pref.pinned);
            let order = pref.and_then(|pref| pref.order).unwrap_or(u32::MAX);
            (if pinned { 0u8 } else { 1 }, order, room.room_id)
        });
    }
}

impl RoomPref {
    fn is_empty(&self) -> bool {
        !self.pinned && self.group.is_none() && self.order.is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn room(id: u32) -> RecorderRoom {
        RecorderRoom {
            room_id: id,
            ..RecorderRoom::default()
        }
    }

    fn ids(rooms: &[RecorderRoom]) -> Vec<u32> {
        rooms.iter().map(|room| room.room_id).collect()
    }

    #[test]
    fn default_preferences_keep_room_id_order_and_card_view() {
        let prefs = RoomPrefs::default();
        assert_eq!(prefs.view, RoomView::Cards);
        let mut rooms = vec![room(30), room(10), room(20)];
        prefs.sort_rooms(&mut rooms);
        assert_eq!(ids(&rooms), vec![10, 20, 30]);
        assert!(!prefs.is_pinned(10));
        assert_eq!(prefs.group_of(10), None);
    }

    #[test]
    fn pinned_rooms_come_first_then_manual_order_then_room_id() {
        let mut prefs = RoomPrefs::default();
        assert!(prefs.set_pinned(30, true));
        assert!(prefs.set_pinned(10, true));
        // Pinned rooms sort first by id: [10, 30]; unpinned: [20, 40].
        // Moving 30 above 10 inside the pinned section, then 40 above 20.
        assert!(prefs.move_room(30, -1, &[10, 30, 20, 40]));
        assert!(prefs.move_room(40, -1, &[30, 10, 20, 40]));
        let mut rooms = vec![room(20), room(40), room(30), room(10)];
        prefs.sort_rooms(&mut rooms);
        assert_eq!(ids(&rooms), vec![30, 10, 40, 20]);
        // Moving across the pinned boundary is refused and changes nothing.
        assert!(!prefs.move_room(10, 1, &[30, 10, 40, 20]));
        assert!(!prefs.move_room(30, -1, &[30, 10, 40, 20]));
        assert!(!prefs.move_room(999, 1, &[30, 10, 40, 20]));
        // Unpinning keeps the manual rank but restores normal sorting:
        // pinned 10 first, then unpinned by rank (30, 40, 20).
        assert!(prefs.set_pinned(30, false));
        prefs.sort_rooms(&mut rooms);
        assert_eq!(ids(&rooms), vec![10, 30, 40, 20]);
    }

    #[test]
    fn groups_validate_names_assign_rooms_and_release_on_removal() {
        let mut prefs = RoomPrefs::default();
        assert!(prefs.add_group("常看"));
        assert!(prefs.add_group(" 赛事 "));
        assert!(!prefs.add_group("常看"), "duplicate group rejected");
        assert!(!prefs.add_group("   "), "blank group rejected");
        assert!(!prefs.add_group(&"x".repeat(25)), "overlong group rejected");
        assert_eq!(prefs.groups, vec!["常看".to_string(), "赛事".to_string()]);

        assert!(prefs.set_group(10, Some("赛事")));
        assert_eq!(prefs.group_of(10), Some("赛事"));
        assert!(!prefs.set_group(10, Some("不存在")));
        assert_eq!(prefs.group_of(10), Some("赛事"), "unknown group leaves room unchanged");
        assert!(prefs.set_group(10, None));
        assert_eq!(prefs.group_of(10), None);
        assert!(prefs.rooms.get(&10).is_none(), "empty entry is dropped");

        assert!(prefs.set_group(20, Some("常看")));
        assert!(prefs.set_pinned(20, true));
        assert!(prefs.remove_group("常看"));
        assert_eq!(prefs.group_of(20), None);
        assert!(prefs.is_pinned(20), "group removal keeps pin and rank");
        assert!(!prefs.remove_group("常看"));
    }

    #[test]
    fn save_and_load_round_trip_through_the_data_dir() {
        let dir = std::env::temp_dir().join(format!("blt-prefs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut prefs = RoomPrefs::default();
        prefs.set_view(RoomView::List);
        prefs.add_group("常看");
        prefs.set_group(5440, Some("常看"));
        prefs.set_pinned(5440, true);
        prefs.set_pinned(99, true);
        prefs.save(&dir).unwrap();
        let loaded = RoomPrefs::load(&dir);
        assert_eq!(loaded, prefs);
        assert_eq!(loaded.view, RoomView::List);
        assert_eq!(loaded.group_of(5440), Some("常看"));
        assert!(loaded.is_pinned(5440));

        // Correlated or future files fall back to defaults instead of failing.
        std::fs::write(dir.join(FILE), b"not json").unwrap();
        assert_eq!(RoomPrefs::load(&dir), RoomPrefs::default());
        std::fs::write(dir.join(FILE), br#"{"version":9,"view":"list"}"#).unwrap();
        assert_eq!(RoomPrefs::load(&dir), RoomPrefs::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_normalises_dangling_groups_duplicates_and_trims_names() {
        let dir = std::env::temp_dir().join(format!("blt-prefs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(FILE),
            br#"{
                "version": 1,
                "view": "list",
                "groups": [" A ", "A", "", "B"],
                "rooms": {
                    "10": {"pinned": true, "group": "A"},
                    "20": {"group": "gone"},
                    "30": {"order": 2}
                }
            }"#,
        )
        .unwrap();
        let loaded = RoomPrefs::load(&dir);
        assert_eq!(loaded.groups, vec!["A".to_string(), "B".to_string()]);
        assert_eq!(loaded.group_of(10), Some("A"));
        assert_eq!(loaded.group_of(20), None, "dangling group is dropped");
        assert_eq!(loaded.pref(30).and_then(|pref| pref.order), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
