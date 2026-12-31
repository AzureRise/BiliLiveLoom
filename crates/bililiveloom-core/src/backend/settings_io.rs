//! Configuration commit rules shared by the main settings page and other editors.
use super::Settings;
use serde_json::Value;

// This tick is owned by the backend so minimizing or hiding the window
// cannot suspend subscriptions. Never run network requests on maintenance.
#[cfg(not(test))]
pub(super) fn wake_subscriptions(inner: &std::sync::Arc<super::Inner>) {
    use super::{Backend, Ordering, lock};
    if inner.scanning_subscriptions.load(Ordering::Acquire) {
        return;
    }
    let minutes = lock(&inner.settings).subscription_check_minutes;
    let now = super::now();
    if !lock(&inner.subscriptions)
        .subscriptions
        .iter()
        .any(|s| s.enabled && crate::subscription::is_due(s, minutes, now))
    {
        return;
    }
    if inner.scanning_subscriptions.swap(true, Ordering::AcqRel) {
        return;
    }
    let backend = Backend {
        inner: inner.clone(),
    };
    if let Err(error) = std::thread::Builder::new()
        .name("blt-subscriptions".into())
        .spawn(move || {
            struct Checking<'a>(&'a super::Inner);
            impl Drop for Checking<'_> {
                fn drop(&mut self) {
                    self.0
                        .scanning_subscriptions
                        .store(false, Ordering::Release);
                    self.0.bump();
                }
            }
            let _checking = Checking(&backend.inner);
            backend.inner.bump();
            backend.check_due_subscriptions(false);
        })
    {
        inner.scanning_subscriptions.store(false, Ordering::Release);
        inner.note_error(format!("无法启动订阅检查：{error}"));
    }
}

fn fields(settings: &Settings) -> Result<Value, String> {
    serde_json::to_value(settings).map_err(|e| format!("无法读取设置字段：{e}"))
}

pub(super) fn merge(
    base: &Settings,
    current: &Settings,
    edited: &Settings,
) -> Result<Settings, String> {
    let base = fields(base)?;
    let mut target = fields(current)?;
    let edited = fields(edited)?;
    for (name, value) in edited.as_object().ok_or("设置格式错误")? {
        if &base[name] == value {
            continue;
        }
        if target[name] != base[name] && &target[name] != value {
            return Err(format!("设置项 {name} 已在其他位置更新，请重新载入后再试"));
        }
        target[name] = value.clone();
    }
    serde_json::from_value(target).map_err(|e| format!("设置格式错误：{e}"))
}

pub(super) struct Impact {
    pub recording: bool,
    pub queue: bool,
}

pub(super) fn impact(previous: &Settings, edited: &Settings) -> Result<Impact, String> {
    let old = fields(previous)?;
    let new = fields(edited)?;
    let mut effect = Impact {
        recording: false,
        queue: false,
    };
    for (name, value) in new.as_object().ok_or("设置格式错误")? {
        if &old[name] == value {
            continue;
        }
        effect.recording |= name.starts_with("recorder_")
            || name.starts_with("bili_")
            || matches!(name.as_str(), "records_dir" | "monitor_interval_secs");
        effect.queue |= name.starts_with("max_concurrent");
    }
    Ok(effect)
}

pub(super) fn same_tool_paths(a: &Settings, b: &Settings) -> bool {
    a.ffmpeg_path == b.ffmpeg_path
        && a.ffprobe_path == b.ffprobe_path
        && a.danmaku_factory_path == b.danmaku_factory_path
        && a.mesio_path == b.mesio_path
        && a.biliup_path == b.biliup_path
}

#[cfg(test)]
mod tests {
    use super::super::{Backend, lock};
    use super::*;

    #[test]
    fn malformed_settings_are_never_replaced_at_startup() {
        let root = std::env::temp_dir().join(format!("bad-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        std::fs::write(&path, b"{").unwrap();
        assert!(Backend::open(&root).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
    }

    #[test]
    fn manual_stop_survives_other_saves_and_busy_port_keeps_original_listener() {
        use std::net::TcpListener;
        let root = std::env::temp_dir().join(format!("listen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("settings.json");
        let mut s = Settings::for_dir(&root);
        s.auto_start_webhook = false;
        s.webhook_port = TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(&path, serde_json::to_vec(&s).unwrap()).unwrap();
        let backend = Backend::open(&root).unwrap();
        backend.start_webhook().unwrap();
        let old = std::fs::read(&path).unwrap();
        let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut bad = s.clone();
        bad.webhook_port = occupied.local_addr().unwrap().port();
        assert!(backend.save_settings(bad).is_err());
        assert_eq!(old, std::fs::read(&path).unwrap());
        assert_eq!(lock(&backend.inner.settings).webhook_port, s.webhook_port);
        assert!(backend.start_webhook().unwrap().running);
        backend.stop_webhook();
        s.auto_start_webhook = true;
        s.font_size = 16;
        backend.save_settings(s).unwrap();
        assert!(lock(&backend.inner.webhook).is_none());
    }

    #[test]
    fn independent_edits_merge_and_conflicts_do_not_overwrite() {
        let base = Settings::default();
        let mut other = base.clone();
        other.subscription_check_minutes = 48;
        let mut edit = base.clone();
        edit.font_size = 16;
        let combined = merge(&base, &other, &edit).unwrap();
        assert_eq!(combined.subscription_check_minutes, 48);
        assert_eq!(combined.font_size, 16);
        assert!(!impact(&base, &combined).unwrap().recording);
        other.font_size = 18;
        assert!(merge(&base, &other, &edit).is_err());
        edit.monitor_interval_secs += 2;
        assert!(impact(&base, &edit).unwrap().recording);
    }
}
