//! Platform-account metadata and synchronization.
//!
//! This module never reads or stores secrets. It maps the authentication
//! provider's redacted account summary to a stable application-side AccountId
//! and keeps only non-sensitive display metadata on disk.

use crate::biliup::ListedBiliupAccount;
use crate::models::{Account, AccountPlatform, AccountProvider, AccountStore};
use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};

/// Fold one successful provider listing into the persisted account metadata.
///
/// * an application id is preserved for an existing backend account;
/// * a new account gets a new UUID;
/// * accounts that disappeared from the provider are removed;
/// * duplicate backend names are collapsed defensively.
pub fn merge_listed_accounts(
    existing: &[Account],
    listed: &[ListedBiliupAccount],
    legacy_default_cookie: bool,
    now: DateTime<Utc>,
) -> AccountStore {
    let by_key: HashMap<(&str, &str), &Account> = existing
        .iter()
        .filter(|account| account.provider == AccountProvider::Biliup)
        .map(|account| {
            (
                (
                    account.backend_key.as_str(),
                    account.platform_key(),
                ),
                account,
            )
        })
        .collect();
    let mut seen = HashSet::new();
    let mut accounts = Vec::new();
    for item in listed {
        let name = item.name.trim();
        if name.is_empty() || !seen.insert(name.to_string()) {
            continue;
        }
        let platform = AccountPlatform::Bilibili;
        // Reusing an id across a UID change would let every old task,
        // subscription and rule silently authenticate as a different person
        // who later claimed the same provider alias. Identity therefore needs
        // both a proven equal UID and the same backend key. A missing UID
        // cannot be proven equal and always mints a fresh id.
        let previous = by_key
            .get(&(name, platform.key()))
            .copied()
            .filter(|account| match (account.uid, item.uid) {
                // A proven match needs a UID on both sides.
                (Some(previous_uid), Some(uid)) => previous_uid == uid,
                // Two listings without UIDs keep the same unusable placeholder
                // id instead of rotating it on every task-start refresh. It
                // can never satisfy account validation because its status is
                // "unverified" and is_usable() requires a known UID.
                (None, None) => true,
                _ => false,
            });
        accounts.push(Account {
            id: previous
                .map(|account| account.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            platform,
            provider: AccountProvider::Biliup,
            backend_key: name.to_string(),
            uid: item.uid,
            nickname: item.nickname.clone().unwrap_or_default(),
            avatar: if item.uid.is_some() {
                previous.map(|account| account.avatar.clone()).unwrap_or_default()
            } else {
                String::new()
            },
            status: if item.uid.is_some() {
                item.status.clone()
            } else {
                "unverified".into()
            },
            expires_at: item.expires_at,
            expires_at_iso: item.expires_at_iso.clone(),
            active: item.active,
            has_access_token: item.has_access_token,
            last_synced_at: Some(now),
        });
    }
    AccountStore {
        accounts,
        legacy_default_cookie,
    }
}

impl Account {
    /// Stable string used only in the in-memory provider-key map.
    pub(crate) fn platform_key(&self) -> &'static str {
        self.platform.key()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn listed(name: &str, nickname: &str, status: &str) -> ListedBiliupAccount {
        ListedBiliupAccount {
            name: name.into(),
            active: false,
            uid: Some(42),
            nickname: Some(nickname.into()),
            platform: Some("Bilibili".into()),
            status: status.into(),
            expires_at: Some(1_900_000_000),
            expires_at_iso: Some("2030-01-01T00:00:00Z".into()),
            has_access_token: true,
        }
    }

    #[test]
    fn merge_preserves_ids_updates_metadata_and_drops_removed_accounts() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        let existing = vec![Account {
            id: "stable-id".into(),
            platform: AccountPlatform::Bilibili,
            provider: AccountProvider::Biliup,
            backend_key: "main".into(),
            uid: Some(42),
            nickname: "旧昵称".into(),
            avatar: "cached-avatar".into(),
            status: "valid".into(),
            expires_at: None,
            expires_at_iso: None,
            active: true,
            has_access_token: false,
            last_synced_at: None,
        }];
        let next = merge_listed_accounts(
            &existing,
            &[listed("main", "新昵称", "expiring"), listed("backup", "备用", "valid")],
            true,
            now,
        );
        assert_eq!(next.accounts.len(), 2);
        assert_eq!(next.accounts[0].id, "stable-id");
        assert_eq!(next.accounts[0].nickname, "新昵称");
        assert_eq!(next.accounts[0].avatar, "cached-avatar");
        assert_eq!(next.accounts[0].status, "expiring");
        assert_eq!(next.accounts[0].last_synced_at, Some(now));
        assert_ne!(next.accounts[1].id, "stable-id");
        assert!(next.legacy_default_cookie);
        // A successful listing that no longer contains "main" removes it.
        let after = merge_listed_accounts(&next.accounts, &[], false, now);
        assert!(after.accounts.is_empty());
    }

    #[test]
    fn merge_collapses_duplicate_backend_names() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        let next = merge_listed_accounts(
            &[],
            &[listed("main", "first", "valid"), listed("main", "second", "valid")],
            false,
            now,
        );
        assert_eq!(next.accounts.len(), 1);
        assert_eq!(next.accounts[0].nickname, "first");
    }

    #[test]
    fn merge_mints_a_new_id_when_uid_changes_or_cannot_be_proven() {
        let now = Utc.timestamp_opt(1_700_000_000, 0).single().unwrap();
        let mut existing = merge_listed_accounts(
            &[],
            &[listed("main", "original", "valid")],
            false,
            now,
        );
        let old_id = existing.accounts[0].id.clone();

        let mut replacement = listed("main", "other person", "valid");
        replacement.uid = Some(99);
        let changed = merge_listed_accounts(
            &existing.accounts,
            &[replacement],
            false,
            now,
        );
        assert_ne!(changed.accounts[0].id, old_id, "same alias with a different UID is a different account");

        let mut unknown_uid_listing = listed("main", "original", "valid");
        unknown_uid_listing.uid = None;
        let unknown = merge_listed_accounts(&existing.accounts, &[unknown_uid_listing], false, now);
        assert_ne!(unknown.accounts[0].id, old_id, "missing UID must not preserve an unproven identity");
        assert_eq!(unknown.accounts[0].status, "unverified");
        assert!(!unknown.accounts[0].is_usable(), "an account without a verified UID must never run account-bound work");
        let mut still_unknown = listed("main", "original", "valid");
        still_unknown.uid = None;
        let repeated = merge_listed_accounts(&unknown.accounts, &[still_unknown], false, now);
        assert_eq!(repeated.accounts[0].id, unknown.accounts[0].id, "a repeated uid-less listing must not rotate the unusable placeholder id");
        assert!(!repeated.accounts[0].is_usable());
        existing.accounts[0].uid = Some(42);
        let unchanged = merge_listed_accounts(&existing.accounts, &[listed("main", "renamed", "valid")], false, now);
        assert_eq!(unchanged.accounts[0].id, old_id, "same key and UID keep the id");
    }
}
