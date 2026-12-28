//! Bounded, persisted, metadata-only idempotency ledger for WebHook ingest.
//!
//! The removed legacy `live.json` store kept every full [`WebhookEvent`],
//! including its raw payload, title and file paths. Nothing in the product
//! reads that event list any more, so the only durable job left for it was
//! idempotency. This ledger keeps just enough metadata to answer "has this
//! event already been accepted?": `source`, `id`, `received_at`, `event_type`
//! and `room_id`. Raw payloads, titles, room names and file paths are never
//! written here; they only live in memory for the duration of the EventHub
//! fan-out.
//!
//! Identity is `(source, id)`: the same provider event id reported through two
//! different ingress routes is accepted by both. Entries migrated from the old
//! `live.json` use the reserved [`LEGACY_SOURCE`] and match by `id` alone,
//! reproducing the old raw-id dedupe for events the old store had already
//! seen. The ledger is bounded by [`MAX_ENTRIES`] and [`TTL_DAYS`]: entries
//! outside the window are dropped on load and on every insert.

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::fsutil::{backup_corrupt_file, preserve_unreadable_file, write_json};
use crate::models::WebhookEvent;

/// Current on-disk schema version for the ledger document.
pub const LEDGER_SCHEMA_VERSION: u32 = 1;
/// File name under the data directory.
pub const LEDGER_FILE: &str = "webhook-ledger.json";
/// Maximum number of entries retained. The oldest `received_at` entries are
/// dropped first.
pub const MAX_ENTRIES: usize = 2000;
/// Entries older than this many days (by `received_at`) are dropped.
pub const TTL_DAYS: i64 = 30;
/// Reserved source for events migrated from the removed `live.json` ledger.
/// Such entries are matched by `id` alone by every provider.
pub const LEGACY_SOURCE: &str = "legacy";

/// `<data_dir>/webhook-ledger.json`
pub fn ledger_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LEDGER_FILE)
}

/// One accepted WebHook event, reduced to metadata. Intentionally does not
/// carry `raw`, title, room name or any file path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookLedgerEntry {
    /// Stable provider/ingress name (`EventSource::as_str()`), or `legacy`.
    pub source: String,
    /// Normalized event id, unique within `source`.
    pub id: String,
    /// Time the event was first accepted.
    pub received_at: DateTime<Utc>,
    #[serde(default)]
    pub event_type: String,
    #[serde(default)]
    pub room_id: Option<u32>,
}

/// The persisted idempotency ledger document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookLedger {
    pub schema_version: u32,
    #[serde(default)]
    pub entries: Vec<WebhookLedgerEntry>,
}

impl Default for WebhookLedger {
    fn default() -> Self {
        Self {
            schema_version: LEDGER_SCHEMA_VERSION,
            entries: Vec::new(),
        }
    }
}

/// Metadata needed to seed a migrated legacy entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyLedgerSeed {
    pub id: String,
    pub received_at: DateTime<Utc>,
    pub event_type: String,
    pub room_id: Option<u32>,
}

impl WebhookLedger {
    /// Load the ledger from the data directory.
    ///
    /// A missing file is a clean empty ledger. A file that cannot be read is
    /// reported as a warning, preserved beside the original (copied, or moved
    /// aside when it cannot be copied), and treated as empty so the next save
    /// cannot silently destroy it. A file that cannot be parsed, or that
    /// declares an unsupported schema version, is copied beside the original
    /// with a unique timestamped name (the same backup behavior as
    /// `read_json_or_default`) and reported as a warning; the original file is
    /// left untouched. The returned ledger is pruned to the current bounds.
    pub fn load(data_dir: &Path, now: DateTime<Utc>) -> (Self, Option<String>) {
        let path = ledger_path(data_dir);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == ErrorKind::NotFound => return (Self::default(), None),
            Err(err) => {
                let preserved = preserve_unreadable_file(&path);
                let backup_note = preserved
                    .map(|path| format!("，原文件已保留到 {}", path.display()))
                    .unwrap_or_else(|| "，保留原文件失败".to_string());
                return (
                    Self::default(),
                    Some(format!(
                        "无法读取 WebHook 幂等账本 {}：{err}{backup_note}；本次以空账本运行，重启后会重试。",
                        path.display(),
                    )),
                );
            }
        };
        match serde_json::from_str::<Self>(&text) {
            Ok(mut ledger) if ledger.schema_version == LEDGER_SCHEMA_VERSION => {
                // Defensive cleanup for hand-edited or partially understood
                // files: drop rows that cannot dedupe anything and exact
                // duplicate keys, then enforce the bounds.
                ledger
                    .entries
                    .retain(|entry| !entry.id.trim().is_empty() && !entry.source.trim().is_empty());
                let mut keys: HashSet<(String, String)> = HashSet::new();
                ledger
                    .entries
                    .retain(|entry| keys.insert((entry.source.clone(), entry.id.clone())));
                ledger.prune(now);
                (ledger, None)
            }
            Ok(ledger) => {
                let backup = backup_corrupt_file(&path);
                let backup_note = backup
                    .map(|path| format!("，原文件已备份到 {}", path.display()))
                    .unwrap_or_else(|| "，备份原文件失败".to_string());
                (
                    Self::default(),
                    Some(format!(
                        "WebHook 幂等账本版本 {} 不受支持（当前 {}）{backup_note}；本次以空账本运行。",
                        ledger.schema_version, LEDGER_SCHEMA_VERSION
                    )),
                )
            }
            Err(err) => {
                let backup = backup_corrupt_file(&path);
                let backup_note = backup
                    .map(|path| format!("，原文件已备份到 {}", path.display()))
                    .unwrap_or_else(|| "，备份原文件失败".to_string());
                (
                    Self::default(),
                    Some(format!(
                        "WebHook 幂等账本 {} 无法解析：{err}{backup_note}；本次以空账本运行。",
                        path.display()
                    )),
                )
            }
        }
    }

    /// Persist atomically to `<data_dir>/webhook-ledger.json`. The current
    /// schema version is always written.
    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        let mut snapshot = self.clone();
        snapshot.schema_version = LEDGER_SCHEMA_VERSION;
        write_json(&ledger_path(data_dir), &snapshot).map_err(|err| err.to_string())
    }

    /// Whether `(source, id)` (or a migrated `legacy` entry with the same id)
    /// has already been accepted.
    pub fn is_seen(&self, source: &str, id: &str) -> bool {
        if id.trim().is_empty() {
            return false;
        }
        self.entries
            .iter()
            .any(|entry| entry.id == id && (entry.source == source || entry.source == LEGACY_SOURCE))
    }

    /// Whether `(source, id)` (or a migrated `legacy` entry with the same id)
    /// is still inside the TTL window at `now`. The early duplicate check in
    /// the ingest pipeline uses this so an entry that expired while the process
    /// was idle (no insert/prune happened in between) is treated as new,
    /// matching the documented "outside the window is not deduplicated"
    /// behavior.
    pub fn is_seen_at(&self, source: &str, id: &str, now: DateTime<Utc>) -> bool {
        if id.trim().is_empty() {
            return false;
        }
        let cutoff = now - Duration::days(TTL_DAYS);
        self.entries.iter().any(|entry| {
            entry.received_at >= cutoff
                && entry.id == id
                && (entry.source == source || entry.source == LEGACY_SOURCE)
        })
    }

    /// Record an accepted event. Returns `false` when it was already seen
    /// (the caller should treat it as a duplicate and not publish it again).
    /// The ledger is pruned to the bounds after the insert.
    pub fn insert(&mut self, source: &str, event: &WebhookEvent, now: DateTime<Utc>) -> bool {
        if self.is_seen_at(source, &event.id, now) {
            return false;
        }
        self.entries.push(WebhookLedgerEntry {
            source: source.to_string(),
            id: event.id.clone(),
            received_at: event.received_at,
            event_type: event.event_type.clone(),
            room_id: event.room_id,
        });
        self.prune(now);
        true
    }

    /// Add migrated `live.json` events under [`LEGACY_SOURCE`]. Idempotent:
    /// entries already present for `(legacy, id)` are skipped. Returns how
    /// many entries were added. Bounds are enforced afterwards.
    pub fn seed_legacy(&mut self, seeds: &[LegacyLedgerSeed], now: DateTime<Utc>) -> usize {
        let mut added = 0;
        for seed in seeds {
            if seed.id.trim().is_empty() {
                continue;
            }
            let exists = self
                .entries
                .iter()
                .any(|entry| entry.source == LEGACY_SOURCE && entry.id == seed.id);
            if exists {
                continue;
            }
            self.entries.push(WebhookLedgerEntry {
                source: LEGACY_SOURCE.to_string(),
                id: seed.id.clone(),
                received_at: seed.received_at,
                event_type: seed.event_type.clone(),
                room_id: seed.room_id,
            });
            added += 1;
        }
        self.prune(now);
        added
    }

    /// Drop entries older than [`TTL_DAYS`] and then the oldest entries above
    /// [`MAX_ENTRIES`]. Pure with respect to the clock: `now` is supplied by
    /// the caller so tests can pin it. Returns how many entries were removed.
    pub fn prune(&mut self, now: DateTime<Utc>) -> usize {
        let before = self.entries.len();
        let cutoff = now - Duration::days(TTL_DAYS);
        self.entries.retain(|entry| entry.received_at > cutoff);
        if self.entries.len() > MAX_ENTRIES {
            let excess = self.entries.len() - MAX_ENTRIES;
            let mut order: Vec<usize> = (0..self.entries.len()).collect();
            order.sort_by(|&left, &right| {
                self.entries[left]
                    .received_at
                    .cmp(&self.entries[right].received_at)
                    .then_with(|| self.entries[left].id.cmp(&self.entries[right].id))
                    .then_with(|| self.entries[left].source.cmp(&self.entries[right].source))
            });
            let remove: HashSet<usize> = order.into_iter().take(excess).collect();
            let mut index = 0;
            self.entries.retain(|_| {
                let keep = !remove.contains(&index);
                index += 1;
                keep
            });
        }
        before - self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(offset_secs: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_700_000_000 + offset_secs, 0).unwrap()
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("blt-ledger-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(source_id: &str, received_at: DateTime<Utc>) -> WebhookEvent {
        WebhookEvent {
            id: source_id.into(),
            event_type: "FileClosed".into(),
            raw_type: "recording.output.closed".into(),
            occurred_at: Some(received_at),
            received_at,
            room_id: Some(5440),
            room_name: "测试主播".into(),
            title: "标题".into(),
            session_id: Some("sess-1".into()),
            relative_path: Some("5440/a.flv".into()),
            absolute_path: Some("C:/secret/a.flv".into()),
            records_root: None,
            file_size: Some(123),
            duration_seconds: Some(1.5),
            raw: json!({"type": "recording.output.closed", "secret": "raw"}),
        }
    }

    #[test]
    fn dedupe_is_scoped_by_source_with_legacy_id_fallback() {
        let mut ledger = WebhookLedger::default();
        let now = at(0);
        let ev = event("evt-1", now);
        assert!(ledger.insert("custom", &ev, now));
        // Same provider + same id is a duplicate.
        assert!(!ledger.insert("custom", &ev, now));
        // Same id from a different provider is accepted (source-scoped key).
        assert!(ledger.insert("ddtv", &ev, now));
        assert_eq!(ledger.entries.len(), 2);
        assert!(ledger.is_seen("custom", "evt-1"));
        assert!(ledger.is_seen("ddtv", "evt-1"));
        assert!(!ledger.is_seen("blrec", "evt-1"));
        // Migrated legacy ids match by id alone, from any provider.
        let legacy = LegacyLedgerSeed {
            id: "old-raw-id".into(),
            received_at: now,
            event_type: "FileClosed".into(),
            room_id: Some(1),
        };
        assert_eq!(ledger.seed_legacy(&[legacy.clone()], now), 1);
        assert_eq!(ledger.seed_legacy(&[legacy], now), 0, "seeding is idempotent");
        assert!(ledger.is_seen("custom", "old-raw-id"));
        assert!(ledger.is_seen("bililive_recorder", "old-raw-id"));
        assert!(ledger.is_seen("legacy", "old-raw-id"));
        // An empty id never dedupes anything.
        let mut empty = event("", now);
        empty.id.clear();
        assert!(!ledger.is_seen("custom", ""));
        assert!(!ledger.is_seen("custom", "   "));
    }

    #[test]
    fn only_metadata_is_persisted() {
        let dir = temp("metadata");
        let now = at(0);
        let mut ledger = WebhookLedger::default();
        assert!(ledger.insert("custom", &event("evt-1", now), now));
        ledger.save(&dir).unwrap();
        let text = fs::read_to_string(ledger_path(&dir)).unwrap();
        for forbidden in ["raw", "secret", "测试主播", "标题", "5440/a.flv", "C:/secret", "sess-1"] {
            assert!(!text.contains(forbidden), "ledger must not persist {forbidden}: {text}");
        }
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["schema_version"], 1);
        let entry = &value["entries"][0];
        assert_eq!(entry["source"], "custom");
        assert_eq!(entry["id"], "evt-1");
        assert_eq!(entry["event_type"], "FileClosed");
        assert_eq!(entry["room_id"], 5440);
        assert!(entry.get("raw").is_none());
        // Roundtrip through a fresh load.
        let (loaded, warning) = WebhookLedger::load(&dir, now);
        assert!(warning.is_none());
        assert_eq!(loaded, ledger);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ttl_and_capacity_keep_the_ledger_bounded() {
        let now = at(0);
        // TTL: entries at or before the cutoff are expired, newer ones survive.
        let mut ledger = WebhookLedger::default();
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "expired-boundary".into(),
            received_at: now - Duration::days(TTL_DAYS),
            event_type: "FileClosed".into(),
            room_id: None,
        });
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "expired-older".into(),
            received_at: now - Duration::days(TTL_DAYS + 1),
            event_type: "FileClosed".into(),
            room_id: None,
        });
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "fresh".into(),
            received_at: now - Duration::days(TTL_DAYS - 1),
            event_type: "FileClosed".into(),
            room_id: None,
        });
        assert_eq!(ledger.prune(now), 2);
        assert_eq!(ledger.entries.len(), 1);
        assert_eq!(ledger.entries[0].id, "fresh");

        // Capacity: inserting above the cap drops the oldest received_at rows.
        let mut ledger = WebhookLedger::default();
        for index in 0..MAX_ENTRIES {
            ledger.entries.push(WebhookLedgerEntry {
                source: "custom".into(),
                id: format!("entry-{index:05}"),
                received_at: now - Duration::seconds((MAX_ENTRIES - index) as i64),
                event_type: "FileClosed".into(),
                room_id: None,
            });
        }
        // The newest existing entry is 1 second old; this one is brand new.
        assert!(ledger.insert("custom", &event("newest", now), now));
        assert_eq!(ledger.entries.len(), MAX_ENTRIES);
        assert!(ledger.is_seen("custom", "newest"));
        assert!(!ledger.is_seen("custom", "entry-00000"), "the oldest entry is evicted first");
        assert!(ledger.is_seen("custom", "entry-00001"));
        // Pruning again removes nothing.
        assert_eq!(ledger.prune(now), 0);
    }

    #[test]
    fn load_prunes_and_tolerates_missing_or_bad_rows() {
        let dir = temp("load");
        let now = at(0);
        assert_eq!(WebhookLedger::load(&dir, now).1, None, "missing file is clean");
        let mut ledger = WebhookLedger::default();
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "old".into(),
            received_at: now - Duration::days(TTL_DAYS + 5),
            event_type: "FileClosed".into(),
            room_id: None,
        });
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "keep".into(),
            received_at: now,
            event_type: "FileClosed".into(),
            room_id: None,
        });
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "keep".into(),
            received_at: now,
            event_type: "FileClosed".into(),
            room_id: None,
        });
        ledger.entries.push(WebhookLedgerEntry {
            source: "custom".into(),
            id: "  ".into(),
            received_at: now,
            event_type: "FileClosed".into(),
            room_id: None,
        });
        ledger.save(&dir).unwrap();
        let (loaded, warning) = WebhookLedger::load(&dir, now);
        assert!(warning.is_none());
        assert_eq!(loaded.entries.len(), 1, "expired, duplicate and empty-id rows are dropped");
        assert_eq!(loaded.entries[0].id, "keep");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_ledger_is_preserved_before_the_next_save_can_replace_it() {
        let dir = temp("unreadable");
        let path = ledger_path(&dir);
        // A directory at the ledger path cannot be read as a file, so the
        // load hits an I/O error rather than a parse error.
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("inside.txt"), b"keep me").unwrap();
        let (mut ledger, warning) = WebhookLedger::load(&dir, at(0));
        let warning = warning.expect("unreadable ledger must warn");
        assert!(warning.contains("无法读取"), "{warning}");
        assert!(warning.contains("保留"), "{warning}");
        // The unreadable original is moved aside (a directory cannot be
        // copied), so the next save creates a fresh ledger file instead of
        // replacing it.
        assert!(!path.is_dir(), "the unreadable path must be free for the next save");
        let preserved: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|entry| {
                entry
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("webhook-ledger.json.corrupt-")
            })
            .collect();
        assert_eq!(preserved.len(), 1, "{preserved:?}");
        assert_eq!(fs::read(preserved[0].join("inside.txt")).unwrap(), b"keep me");
        assert!(ledger.insert("custom", &event("after-unreadable", at(1)), at(1)));
        ledger.save(&dir).unwrap();
        assert!(path.is_file());
        let (reloaded, warning) = WebhookLedger::load(&dir, at(2));
        assert!(warning.is_none(), "{warning:?}");
        assert!(reloaded.is_seen("custom", "after-unreadable"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_ledger_is_backed_up_and_reported_as_a_warning() {
        let dir = temp("corrupt");
        let path = ledger_path(&dir);
        fs::write(&path, b"{not json").unwrap();
        let (ledger, warning) = WebhookLedger::load(&dir, at(0));
        assert!(ledger.entries.is_empty());
        let warning = warning.expect("corrupt ledger must warn");
        assert!(warning.contains("无法解析"), "{warning}");
        assert!(path.is_file(), "the original corrupt file is left in place");
        let backups: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("webhook-ledger.json.corrupt-"))
            .collect();
        assert_eq!(backups.len(), 1, "corrupt file must be preserved for diagnosis: {backups:?}");
        assert_eq!(fs::read(&path).unwrap(), b"{not json");
        // After the warning, ingest can keep using the empty in-memory ledger.
        let mut ledger = ledger;
        assert!(ledger.insert("custom", &event("after-corrupt", at(1)), at(1)));
        ledger.save(&dir).unwrap();
        let (reloaded, warning) = WebhookLedger::load(&dir, at(2));
        assert!(warning.is_none());
        assert!(reloaded.is_seen("custom", "after-corrupt"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unsupported_schema_version_is_backed_up_and_warned() {
        let dir = temp("schema");
        let path = ledger_path(&dir);
        fs::write(&path, br#"{"schema_version":99,"entries":[{"source":"custom","id":"x","received_at":"2023-11-14T00:00:00Z"}]}"#).unwrap();
        let (ledger, warning) = WebhookLedger::load(&dir, at(0));
        assert!(ledger.entries.is_empty());
        let warning = warning.expect("unsupported version must warn");
        assert!(warning.contains("99") && warning.contains("不受支持"), "{warning}");
        let backups = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with("webhook-ledger.json.corrupt-"))
            .count();
        assert_eq!(backups, 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
