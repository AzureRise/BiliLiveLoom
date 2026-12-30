//! Bilibili series/season subscriptions.
//!
//! The public web APIs below return the newest 30 archives per page and do not
//! require a login. The first successful scan records a baseline (matching the
//! original BiliLive-Tools behaviour); later scans queue downloads only for
//! BVIDs that have never been recorded for that subscription.

use crate::bili_api;
use crate::models::Subscription;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::HashSet;

const SPACE_REFERER: &str = "https://space.bilibili.com/";
const PAGE_SIZE: usize = 30;
pub const MAX_SCAN_PAGES: usize = 5;

/// Next scheduled check time for the UI: disabled subscriptions have none,
/// never-checked enabled ones are due immediately.
pub fn next_check_at(
    sub: &Subscription,
    interval_minutes: u64,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    if !sub.enabled {
        return None;
    }
    let interval = chrono::Duration::minutes(interval_minutes.max(1) as i64);
    Some(sub.last_checked.map(|last| last + interval).unwrap_or(now))
}

pub fn is_due(sub: &Subscription, interval_minutes: u64, now: DateTime<Utc>) -> bool {
    if !sub.enabled {
        return false;
    }
    match sub.last_checked {
        None => true,
        Some(last) => (now - last).num_seconds() >= (interval_minutes.max(1) * 60) as i64,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveItem {
    pub bvid: String,
    pub title: String,
    pub ctime: i64,
    pub duration: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ArchivePlan {
    pub baseline: bool,
    pub listed: usize,
    /// New videos in chronological order (oldest new upload first).
    pub new_items: Vec<ArchiveItem>,
    pub seen_next: Vec<String>,
}

/// Parse `https://space.bilibili.com/<mid>/lists/<id>?type=season|series`.
/// Only Bilibili series and seasons are subscription sources (matching the
/// upstream Bilibili provider; Douyu/Huya are out of this project's scope).
pub fn parse_subscription_url(input: &str) -> Result<(String, u64, u64), String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("请输入 B 站合集或系列链接".into());
    }
    let without_scheme = text
        .strip_prefix("https://")
        .or_else(|| text.strip_prefix("http://"))
        .ok_or_else(|| "请输入完整的 B 站链接（https://space.bilibili.com/...）".to_string())?;
    let rest = without_scheme
        .strip_prefix("www.space.bilibili.com/")
        .or_else(|| without_scheme.strip_prefix("space.bilibili.com/"))
        .ok_or_else(|| "只支持 space.bilibili.com 的合集或系列链接".to_string())?;
    let rest = rest.split('#').next().unwrap_or(rest);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() != 3 || segments[1] != "lists" {
        return Err("链接应形如 https://space.bilibili.com/<UP mid>/lists/<合集或系列 id>?type=season（或 type=series）".into());
    }
    let mid: u64 = segments[0]
        .parse()
        .map_err(|_| "无法识别 UP 主 UID".to_string())?;
    let sub_id: u64 = segments[2]
        .parse()
        .map_err(|_| "无法识别合集或系列 ID".to_string())?;
    if mid == 0 || sub_id == 0 {
        return Err("UP 主 UID 与合集/系列 ID 必须大于 0".into());
    }
    let kind = query
        .split('&')
        .find_map(|pair| pair.strip_prefix("type="))
        .ok_or_else(|| "链接缺少 ?type=season 或 ?type=series 参数".to_string())?;
    if kind != "season" && kind != "series" {
        return Err("仅支持 type=season（合集）或 type=series（系列）".into());
    }
    Ok((kind.to_string(), mid, sub_id))
}

fn space_data(url: &str) -> Result<Value, String> {
    bili_api::get_json_with_referer(url, SPACE_REFERER)
        .map_err(|e| format!("读取 B 站合集/系列失败：{e}"))
}

fn parse_u64(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

fn text(value: Option<&Value>) -> String {
    value.and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn fetch_page(kind: &str, mid: u64, sub_id: u64, page: usize, size: usize) -> Result<Value, String> {
    let url = match kind {
        "season" => format!(
            "https://api.bilibili.com/x/polymer/web-space/seasons_archives_list?mid={mid}&season_id={sub_id}&sort_reverse=true&page_num={page}&page_size={size}"
        ),
        "series" => format!(
            "https://api.bilibili.com/x/series/archives?mid={mid}&series_id={sub_id}&only_normal=true&sort=desc&pn={page}&ps={size}"
        ),
        _ => return Err("未知的订阅类型".into()),
    };
    space_data(&url)
}

/// Resolve subscription metadata and verify that the URL's UP id and
/// collection id match the authoritative metadata from Bilibili.
pub fn fetch_subscription_metadata(kind: &str, mid: u64, sub_id: u64) -> Result<String, String> {
    let data = match kind {
        "season" => space_data(&format!(
            "https://api.bilibili.com/x/polymer/web-space/seasons_archives_list?mid={mid}&season_id={sub_id}&sort_reverse=true&page_num=1&page_size=1"
        ))?,
        "series" => space_data(&format!(
            "https://api.bilibili.com/x/series/series?series_id={sub_id}"
        ))?,
        _ => return Err("未知的订阅类型".into()),
    };
    let meta = data.get("meta").cloned().unwrap_or(Value::Null);
    let meta_mid = parse_u64(meta.get("mid"));
    if meta_mid != mid {
        return Err("这个合集/系列不属于链接里的 UP 主，请检查链接是否完整".into());
    }
    if kind == "season" {
        if parse_u64(meta.get("season_id")) != sub_id {
            return Err("合集 ID 与 B 站返回的元数据不一致".into());
        }
    } else if parse_u64(meta.get("series_id")) != sub_id {
        return Err("系列 ID 与 B 站返回的元数据不一致".into());
    }
    let name = {
        let n = text(meta.get("name"));
        if n.is_empty() { text(meta.get("title")) } else { n }
    };
    if name.is_empty() {
        return Err("B 站没有返回合集/系列名称".into());
    }
    Ok(name)
}

pub fn parse_archive_list(data: &Value) -> Result<Vec<ArchiveItem>, String> {
    let raw = data
        .get("archives")
        .and_then(Value::as_array)
        .ok_or_else(|| "B 站投稿列表不完整或格式已变化".to_string())?;
    let mut items = Vec::with_capacity(raw.len());
    for archive in raw {
        let bvid = text(archive.get("bvid"));
        if bvid.is_empty() {
            // Do not accept entries without a stable identity: otherwise a new
            // scan would repeatedly treat them as unseen.
            continue;
        }
        if !bvid.starts_with("BV") || !bvid.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
            continue;
        }
        items.push(ArchiveItem {
            bvid,
            title: text(archive.get("title")),
            ctime: archive.get("ctime").and_then(Value::as_i64).unwrap_or(0),
            duration: parse_u64(archive.get("duration")) as u32,
        });
    }
    Ok(items)
}

/// Fetch newest pages, up to `MAX_SCAN_PAGES` (150 entries). Scans always walk
/// the same prefix instead of stopping at the first already-seen BVID: an old
/// video newly added to the collection then still gets discovered. Entries
/// older than this prefix require raising `MAX_SCAN_PAGES`.
pub fn fetch_subscription_archives(
    kind: &str,
    mid: u64,
    sub_id: u64,
) -> Result<Vec<ArchiveItem>, String> {
    let mut all: Vec<ArchiveItem> = Vec::new();
    let mut unique: HashSet<String> = HashSet::new();
    for page in 1..=MAX_SCAN_PAGES {
        let data = fetch_page(kind, mid, sub_id, page, PAGE_SIZE)?;
        let items = parse_archive_list(&data)?;
        let count = items.len();
        for item in items {
            if unique.insert(item.bvid.clone()) {
                all.push(item);
            }
        }
        let total = data
            .get("page")
            .and_then(|p| p.get("total"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if count < PAGE_SIZE || (total > 0 && all.len() >= total as usize) {
            break;
        }
    }
    Ok(all)
}

/// Pure scan planning used by the backend and tests.
pub fn plan_archives(seen: &[String], baseline_done: bool, archives: &[ArchiveItem]) -> ArchivePlan {
    let mut seen_next = seen.to_vec();
    let mut seen_set: HashSet<&str> = seen.iter().map(String::as_str).collect();
    let mut fresh = Vec::new();
    for archive in archives {
        if seen_set.insert(&archive.bvid) {
            seen_next.push(archive.bvid.clone());
            if baseline_done {
                fresh.push(archive.clone());
            }
        }
    }
    fresh.reverse(); // newest→oldest listing becomes oldest→newest queue order
    ArchivePlan {
        baseline: !baseline_done,
        listed: archives.len(),
        new_items: fresh,
        seen_next,
    }
}

/// Turn arbitrary Bilibili titles into a safe single Windows directory name.
pub fn safe_folder_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    out = out.trim().trim_end_matches(['.', ' ']).to_string();
    // Windows reserved device names are invalid with any extension.
    let stem = out.split('.').next().unwrap_or("").to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7" | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8" | "LPT9") {
        out = format!("_{out}");
    }
    if out.is_empty() { "订阅".into() } else { out.chars().take(80).collect() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subscription_urls_strictly_select_bilibili_series_or_season() {
        assert_eq!(
            parse_subscription_url("https://space.bilibili.com/2132180406/lists/576913?type=season").unwrap(),
            ("season".into(), 2132180406, 576913)
        );
        assert_eq!(
            parse_subscription_url(" http://www.space.bilibili.com/1891335475/lists/5157111?type=series#x ").unwrap(),
            ("series".into(), 1891335475, 5157111)
        );
        for bad in [
            "",
            "https://www.bilibili.com/video/BV1xx",
            "https://space.bilibili.com/1/lists/2",
            "https://space.bilibili.com/1/lists/2?type=video",
            "https://space.bilibili.com/1/lists/2/extra?type=season",
            "https://evil.example/space.bilibili.com/1/lists/2?type=season",
            "https://space.bilibili.com/0/lists/2?type=season",
        ] {
            assert!(parse_subscription_url(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn archive_list_parsing_ignores_malformed_items() {
        let data = json!({"archives": [
            {"bvid":"BV1new", "title":"新投稿", "ctime":1700000200_i64, "duration":61},
            {"bvid":"", "title":"没有编号"},
            {"bvid":"av123", "title":"不是 BV"},
            {"bvid":"BV1old", "title":"旧投稿", "ctime":1700000100_i64, "duration":"62"}
        ]});
        let items = parse_archive_list(&data).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].bvid, "BV1new");
        assert_eq!(items[0].duration, 61);
        assert_eq!(items[1].duration, 62);
        assert!(parse_archive_list(&json!({"data": []})).is_err());
    }

    #[test]
    fn baseline_records_everything_then_only_new_videos_queue_oldest_first() {
        let old = ArchiveItem { bvid: "BVold0000001".into(), title: "a".into(), ctime: 1, duration: 1 };
        let newer = ArchiveItem { bvid: "BVnew0000002".into(), title: "b".into(), ctime: 2, duration: 1 };
        let newer2 = ArchiveItem { bvid: "BVnew0000003".into(), title: "c".into(), ctime: 3, duration: 1 };
        // Listing is newest first: newer2, newer, old.
        let listing = vec![newer2.clone(), newer.clone(), old.clone()];
        let baseline = plan_archives(&[], false, &listing);
        assert!(baseline.baseline);
        assert!(baseline.new_items.is_empty());
        assert_eq!(baseline.seen_next, vec!["BVnew0000003", "BVnew0000002", "BVold0000001"]);
        let second = plan_archives(&baseline.seen_next, true, &listing);
        assert!(!second.baseline);
        assert!(second.new_items.is_empty());
        let fresh = ArchiveItem { bvid: "BVnew0000004".into(), title: "d".into(), ctime: 4, duration: 1 };
        let with_new = plan_archives(&baseline.seen_next, true, &[fresh.clone(), listing[0].clone(), listing[1].clone()]);
        assert_eq!(with_new.new_items, vec![fresh.clone()]);
        assert_eq!(with_new.seen_next[0], "BVnew0000003");
        assert!(with_new.seen_next.contains(&fresh.bvid));
    }

    #[test]
    fn folder_names_are_safe_and_never_empty() {
        assert_eq!(safe_folder_name("  深夜 电台: <合集>?  "), "深夜 电台_ _合集__");
        assert_eq!(safe_folder_name(" . "), "订阅");
        assert_eq!(safe_folder_name("CON"), "_CON");
        assert_eq!(safe_folder_name("a/b\\c"), "a_b_c");
        assert!(safe_folder_name(&"长".repeat(200)).chars().count() <= 80);
    }
    #[test]
    fn next_check_at_is_none_when_paused_and_immediate_before_first_check() {
        let now = Utc::now();
        let mut sub = Subscription::default();
        sub.enabled = true;
        assert_eq!(super::next_check_at(&sub, 30, now), Some(now));
        sub.last_checked = Some(now - chrono::Duration::minutes(10));
        assert_eq!(
            super::next_check_at(&sub, 30, now),
            Some(now + chrono::Duration::minutes(20))
        );
        sub.enabled = false;
        assert_eq!(super::next_check_at(&sub, 30, now), None);
    }

}
