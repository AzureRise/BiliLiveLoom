//! Small read-only client for Bilibili public live-room metadata.

use crate::models::LiveRoomInfo;
use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};
use serde_json::Value;
use std::time::Duration;

const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) BiliLiveLoom/0.1";

pub(crate) fn get_json_with_referer(url: &str, referer: &str) -> Result<Value, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .user_agent(USER_AGENT)
        .build();
    let response = agent
        .get(url)
        .set("Referer", referer)
        .call()
        .map_err(|e| format!("请求 B 站接口失败：{e}"))?;
    let value: Value = response
        .into_json()
        .map_err(|e| format!("B 站接口返回了无效 JSON：{e}"))?;
    let code = value.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let message = value
            .get("message")
            .or_else(|| value.get("msg"))
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(format!("B 站接口错误 {code}：{message}"));
    }
    Ok(value.get("data").cloned().unwrap_or(Value::Null))
}

fn get_json(url: &str) -> Result<Value, String> {
    get_json_with_referer(url, "https://live.bilibili.com/")
}

fn as_u64(value: Option<&Value>) -> u64 {
    match value {
        Some(Value::Number(n)) => n.as_u64().or_else(|| n.as_i64().map(|v| v.max(0) as u64)).unwrap_or(0),
        Some(Value::String(s)) => s.parse().unwrap_or(0),
        _ => 0,
    }
}

/// Parse Bilibili's `live_time` (`YYYY-MM-DD HH:MM:SS`, Beijing time) as a UTC
/// instant. The API returns `0000-00-00 00:00:00` for rooms that have never
/// gone live; zero/unparsable timestamps are treated as unknown.
pub fn parse_live_time(raw: &str) -> Option<DateTime<Utc>> {
    let text = raw.trim();
    if text.is_empty() || text.starts_with("0000") {
        return None;
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
    if naive.and_utc().timestamp() <= 0 {
        return None;
    }
    // Bilibili live_time is China Standard Time (UTC+08:00) with no offset.
    let offset = FixedOffset::east_opt(8 * 3600)?;
    offset
        .from_local_datetime(&naive)
        .single()
        .map(|local| local.with_timezone(&Utc))
}

/// Normalise a user-entered live room reference. Accepts a numeric room/short
/// id or a `live.bilibili.com/<id>` URL.
pub fn parse_room_reference(input: &str) -> Result<u32, String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("请输入直播间号或直播间链接".into());
    }
    let numeric_part = if text.chars().all(|c| c.is_ascii_digit()) {
        text.to_string()
    } else if text.contains("bilibili.com") {
        let without_query = text.split(['?', '#']).next().unwrap_or(text).trim_end_matches('/');
        without_query
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim_start_matches("blanc")
            .to_string()
    } else {
        return Err("直播间号应为数字，或形如 https://live.bilibili.com/5440 的链接".into());
    };
    let id: u32 = numeric_part
        .parse()
        .map_err(|_| "无法从输入中识别直播间号".to_string())?;
    if id == 0 {
        return Err("直播间号必须大于 0".into());
    }
    Ok(id)
}

fn update_anchor(room: &mut LiveRoomInfo, master: &Value) {
    let Some(info) = master.get("info") else { return };
    if let Some(name) = info.get("uname").and_then(Value::as_str) {
        room.uname = name.trim().to_owned();
    }
    let url = info.get("face").and_then(Value::as_str).unwrap_or_default().trim();
    room.avatar = if url.starts_with("//") {
        format!("https:{url}")
    } else if url.starts_with("https://") || url.starts_with("http://") {
        url.to_owned()
    } else {
        String::new()
    };
}

pub fn fetch_room_info(room_id: u32) -> Result<LiveRoomInfo, String> {
    if room_id == 0 {
        return Err("直播间号必须大于 0".into());
    }
    let info = get_json(&format!(
        "https://api.live.bilibili.com/room/v1/Room/get_info?room_id={room_id}"
    ))?;
    let actual_id = as_u64(info.get("room_id")) as u32;
    let uid = as_u64(info.get("uid"));
    let parent = info.get("parent_area_name").and_then(Value::as_str).unwrap_or("");
    let child = info.get("area_name").and_then(Value::as_str).unwrap_or("");
    let area = match (parent.is_empty(), child.is_empty()) {
        (false, false) => format!("{parent} · {child}"),
        (false, true) => parent.to_string(),
        (true, false) => child.to_string(),
        _ => String::new(),
    };
    let mut room = LiveRoomInfo {
        room_id: if actual_id == 0 { room_id } else { actual_id },
        short_id: as_u64(info.get("short_id")) as u32,
        uid,
        uname: String::new(),
        avatar: String::new(),
        title: info.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string(),
        area,
        live_status: as_u64(info.get("live_status")) as u8,
        online: as_u64(info.get("online")),
        cover: info
            .get("user_cover")
            .or_else(|| info.get("keyframe"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        live_started_at: info
            .get("live_time")
            .and_then(Value::as_str)
            .and_then(parse_live_time),
    };
    if uid > 0 {
        let url = format!(
            "https://api.live.bilibili.com/live_user/v1/Master/info?uid={uid}"
        );
        if let Ok(master) = get_json(&url) {
            update_anchor(&mut room, &master);
        }
    }
    if room.uname.is_empty() {
        room.uname = format!("UID {uid}");
    }
    Ok(room)
}

/// Live rooms recommended by Bilibili's public homepage API, used as candidate
/// inputs for real-engine probes/tests (not for automatic subscription).
pub fn fetch_live_recommendations() -> Result<Vec<u32>, String> {
    let value = get_json_with_referer(
        "https://api.live.bilibili.com/room/v1/room/get_user_recommend?page=1&page_size=12",
        "https://live.bilibili.com/",
    )?;
    let list = value.as_array().ok_or_else(|| "推荐直播列表不是数组".to_string())?;
    Ok(list.iter().filter_map(|item| item.get("roomid").map(|v| as_u64(Some(v)))).filter_map(|v| u32::try_from(v).ok()).filter(|v| *v > 0).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchor_avatar_is_independent_of_live_cover_and_never_a_file_path() {
        let mut room = LiveRoomInfo { cover: "room.jpg".into(), ..Default::default() };
        update_anchor(&mut room, &serde_json::json!({"info":{"uname":" 小白 ", "face":"//i.example.test/anchor.png"}}));
        assert_eq!(room.uname, "小白");
        assert_eq!(room.avatar, "https://i.example.test/anchor.png");
        assert_eq!(room.cover, "room.jpg");
        update_anchor(&mut room, &serde_json::json!({"info":{"face":"file:///local"}}));
        assert!(room.avatar.is_empty());
    }

    #[test]
    fn room_reference_accepts_ids_and_urls() {
        assert_eq!(parse_room_reference("5440").unwrap(), 5440);
        assert_eq!(parse_room_reference(" https://live.bilibili.com/5440?visit_id=x ").unwrap(), 5440);
        assert_eq!(parse_room_reference("https://live.bilibili.com/blanc/5440/").unwrap(), 5440);
        assert!(parse_room_reference("abc").is_err());
        assert!(parse_room_reference("0").is_err());
    }

    #[test]
    fn live_time_is_parsed_as_beijing_time_and_invalid_values_are_unknown() {
        let parsed = parse_live_time("2026-12-28 20:30:05").unwrap();
        assert_eq!(parsed.to_rfc3339(), "2026-12-28T12:30:05+00:00");
        assert_eq!(parse_live_time("2026-12-28 20:30:05").unwrap().timestamp(),
                   chrono::Utc.with_ymd_and_hms(2026, 12, 28, 12, 30, 5).unwrap().timestamp());
        for bad in [
            "",
            "0000-00-00 00:00:00",
            "not a date",
            "2026-12-28",
            "2026-13-01 00:00:00",
            "1970-01-01 00:00:00",
        ] {
            assert_eq!(parse_live_time(bad), None, "{bad:?} must be unknown");
        }
    }
}
