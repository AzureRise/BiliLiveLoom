//! Time windows stored on existing queue entries.
#[cfg(test)]
fn validate_windows(windows: &[crate::models::DailyWindow]) -> Result<(), String> {
    if windows.len() > 24 || windows.iter().any(|w| w.start >= 1440 || w.end >= 1440 || w.start == w.end) {
        return Err("时段最多 24 个，起止需为不同的有效时刻".into());
    }
    Ok(())
}

#[cfg(test)]
fn parse_windows(text: &str) -> Result<Vec<crate::models::DailyWindow>, String> {
    fn minute(text: &str) -> Option<u16> {
        let (hour, minute) = text.trim().split_once(':')?;
        let hour: u16 = hour.parse().ok()?;
        let minute: u16 = minute.parse().ok()?;
        (hour < 24 && minute < 60).then(|| hour * 60 + minute)
    }
    let mut windows = Vec::new();
    for token in text.split([',', '，', '\n']).map(str::trim).filter(|token| !token.is_empty()) {
        let (start, end) = token.split_once(['-', '–', '—'])
            .and_then(|(start, end)| Some((minute(start)?, minute(end)?)))
            .ok_or_else(|| format!("时段“{token}”格式无效，请使用 HH:MM-HH:MM"))?;
        windows.push(crate::models::DailyWindow { start, end });
    }
    validate_windows(&windows)?;
    Ok(windows)
}

pub fn window_allows(windows: &[crate::models::DailyWindow], minute: u16) -> bool {
    windows.is_empty() || windows.iter().any(|w| {
        if w.start <= w.end {
            (w.start..w.end).contains(&minute)
        } else {
            minute >= w.start || minute < w.end
        }
    })
}

pub fn local_minute(time: &chrono::DateTime<chrono::Local>) -> u16 {
    use chrono::Timelike;
    (time.hour() * 60 + time.minute()) as u16
}

pub fn next_allowed_local(
    windows: &[crate::models::DailyWindow],
    now: chrono::DateTime<chrono::Local>,
) -> Option<chrono::DateTime<chrono::Local>> {
    use chrono::Timelike;
    if window_allows(windows, local_minute(&now)) {
        return Some(now);
    }
    let minute_start = now - chrono::Duration::seconds(i64::from(now.second()))
        - chrono::Duration::nanoseconds(i64::from(now.nanosecond()));
    // Advance along elapsed time so missing/repeated wall-clock hours need no special casing.
    (1..=2880).map(|minute| minute_start + chrono::Duration::minutes(minute))
        .find(|candidate| window_allows(windows, local_minute(candidate)))
}

#[cfg(test)]
#[test]
fn processing_windows_cross_midnight_and_exclude_the_end_minute() {
    let windows = parse_windows("23:00-07:00，08:00–10:00").unwrap();
    assert!(window_allows(&windows, 23 * 60));
    assert!(window_allows(&windows, 0));
    assert!(!window_allows(&windows, 7 * 60));
    assert!(window_allows(&windows, 8 * 60));
    assert!(!window_allows(&windows, 10 * 60));
    assert!(parse_windows("25:00-02:00").is_err());
    assert!(parse_windows("01:00-01:00").is_err());
}
