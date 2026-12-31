//! The draft belongs to the UI. Only one patch may be in flight; newer edits
//! remain queued, including edits which revert an in-flight value.
use crate::app::DesktopApp;
use crate::async_rt::{Payload, ToastTone};
use bililiveloom_core::models::Settings;
use cpui::Ui;
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) const SAVE_KEY: &str = "settings.commit";
const DELAY: Duration = Duration::from_millis(450);

fn group(key: &str) -> &str {
    match key {
        "recorder_handle_time_start" | "recorder_handle_time_end" => "window",
        "recorder_only_audio" | "recorder_output_format" => "container",
        "font_size" | "density" | "appearance" | "accent" | "reduce_motion" | "high_contrast"
        | "show_room_covers" | "compact_room_cards" => "look",
        _ => key,
    }
}

fn delayed(key: &str) -> bool {
    matches!(
        key,
        "recorder_handle_time_start"
            | "recorder_handle_time_end"
            | "recorder_name_rule"
            | "recorder_title_keywords"
            | "recorder_custom_host"
            | "webhook_blacklist"
            | "notify_webhook_url"
            | "notify_task_title_template"
            | "notify_task_body_template"
    )
}

fn fields(settings: &Settings) -> Value {
    serde_json::to_value(settings).expect("Settings serializes as configuration JSON")
}

pub(crate) struct AutoSave {
    confirmed: Settings,
    observed: Settings,
    due: BTreeMap<String, Instant>,
    failed: BTreeMap<String, String>,
    writing: Option<String>,
    pub(crate) editing: Option<String>,
    saved_at: Option<Instant>,
    pub(crate) import: Option<Settings>,
}

impl AutoSave {
    pub(crate) fn new(confirmed: &Settings) -> Self {
        Self {
            confirmed: confirmed.clone(),
            observed: confirmed.clone(),
            due: BTreeMap::new(),
            failed: BTreeMap::new(),
            writing: None,
            editing: None,
            saved_at: None,
            import: None,
        }
    }

    fn observe(&mut self, draft: &Settings, now: Instant) {
        if draft == &self.observed {
            return;
        }
        self.import = None;
        let old = fields(&self.observed);
        let new = fields(draft);
        for (field, value) in new.as_object().unwrap() {
            if old[field] == *value {
                continue;
            }
            let key = group(field);
            self.failed.remove(key);
            let delay = if delayed(field) {
                DELAY
            } else {
                Duration::ZERO
            };
            self.due.insert(key.to_owned(), now + delay);
        }
        self.observed.clone_from(draft);
        self.saved_at = None;
    }

    pub(crate) fn has_changes(&self) -> bool {
        self.writing.is_some() || !self.due.is_empty() || !self.failed.is_empty()
    }

    pub(crate) fn has_error(&self) -> bool {
        !self.failed.is_empty()
    }

    fn take_ready(&mut self, now: Instant, flush: bool) -> Option<Settings> {
        if self.writing.is_some() {
            return None;
        }
        loop {
            let key = self
                .due
                .iter()
                .find(|(key, deadline)| {
                    flush || (**deadline <= now && self.editing.as_ref() != Some(key))
                })?
                .0
                .clone();
            self.due.remove(&key);
            let mut next = fields(&self.confirmed);
            let desired = fields(&self.observed);
            for (field, value) in desired.as_object().unwrap() {
                if key == "import" || group(field) == key {
                    next[field] = value.clone();
                }
            }
            let next: Settings = serde_json::from_value(next).expect("typed settings patch");
            if next == self.confirmed {
                continue;
            }
            self.writing = Some(key);
            return Some(next);
        }
    }

    fn finish(&mut self, draft: &mut Settings, result: Result<Settings, String>) {
        let Some(key) = self.writing.take() else {
            return;
        };
        match result {
            Ok(saved) => {
                // Keep edits made while the worker was saving. Also refresh
                // untouched fields that another editor changed on the backend.
                let mut updated = fields(&saved);
                let current = fields(&self.observed);
                for (field, value) in current.as_object().unwrap() {
                    let k = group(field);
                    if self.due.contains_key(k)
                        || self.failed.contains_key(k)
                        || self.failed.contains_key("import")
                    {
                        updated[field] = value.clone();
                    }
                }
                self.confirmed = saved;
                self.observed = serde_json::from_value(updated).expect("typed settings receipt");
                draft.clone_from(&self.observed);
                self.saved_at = Some(Instant::now());
            }
            Err(error) if !self.due.contains_key(&key) => {
                self.failed.insert(key, error);
            }
            Err(_) => {} // the superseding edit will be tried independently
        }
    }

    pub(crate) fn status(&self) -> &'static str {
        if self.has_error() {
            "未保存"
        } else if self.writing.is_some() {
            "保存中…"
        } else if !self.due.is_empty() {
            "编辑中"
        } else if self
            .saved_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            "已保存"
        } else {
            ""
        }
    }
}

impl DesktopApp {
    pub(crate) fn pump_settings(&mut self, flush: bool) {
        if !self.async_rt.has_waker() {
            return;
        }
        let f = &mut self.settings;
        if flush {
            f.queue_total.submit(&mut f.draft.max_concurrent);
        }
        let now = Instant::now();
        if f.save.import.is_some() && f.draft != f.save.observed {
            f.backup_message.clear();
        }
        f.save.observe(&f.draft, now);
        if self.async_rt.is_pending(SAVE_KEY) {
            return;
        }
        let Some(next) = f.save.take_ready(now, flush) else {
            return;
        };
        let base = f.save.confirmed.clone();
        self.async_rt
            .spawn(self.backend.clone(), SAVE_KEY, true, None, move |backend| {
                backend
                    .apply_settings(&base, next)
                    .map(|s| Payload::SettingsCommitted(Box::new(s)))
            });
        if !self.async_rt.is_pending(SAVE_KEY) {
            f.save
                .finish(&mut f.draft, Err("无法启动设置写入，请重试".into()));
        }
    }

    pub(crate) fn complete_settings(&mut self, result: Result<Payload, String>) {
        let result = result.and_then(|payload| match payload {
            Payload::SettingsCommitted(s) => Ok(*s),
            _ => Err("未收到设置确认".into()),
        });
        let f = &mut self.settings;
        f.save.observe(&f.draft, Instant::now());
        let was_import = f.save.writing.as_deref() == Some("import");
        if let Ok(next) = &result {
            if f.autostart_enabled && next.autostart_silent != f.save.confirmed.autostart_silent {
                if let Err(error) = bililiveloom_core::autostart::set_enabled_with_silent(
                    true,
                    next.autostart_silent,
                ) {
                    f.autostart_notice =
                        Some(format!("操作失败：设置已保存，启动项更新失败。{error}"));
                }
            }
            if was_import {
                f.backup_message = "设置已导入".into();
            }
            if self.snapshot.settings.records_dir != next.records_dir {
                self.recording_space = None;
            }
            self.snapshot.settings.clone_from(next);
        } else if let Err(error) = &result {
            if self.page != crate::app::Page::Settings {
                self.async_rt.toast("设置未保存", error, ToastTone::Warning);
            }
        }
        f.save.finish(&mut f.draft, result);
    }

    pub(crate) fn schedule_settings(&mut self, ui: &mut Ui<'_>) {
        self.pump_settings(!matches!(
            self.page,
            crate::app::Page::Settings | crate::app::Page::Publish
        ));
        let save = &self.settings.save;
        if save.writing.is_none() {
            if let Some(due) = save
                .due
                .iter()
                .filter(|(k, _)| Some(*k) != save.editing.as_ref())
                .map(|(_, due)| *due)
                .min()
            {
                ui.request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
        }
        if let Some(saved) = save.saved_at {
            let until = (saved + Duration::from_secs(2)).saturating_duration_since(Instant::now());
            if !until.is_zero() {
                ui.request_repaint_after(until);
            }
        }
    }

    pub(crate) fn settings_feedback(&mut self, ui: &mut Ui<'_>) {
        let save = &mut self.settings.save;
        let Some(error) = save.failed.values().next().cloned() else {
            return;
        };
        ui.alert(error).title("有设置未保存").warning();
        ui.row().gap(8).children(|ui| {
            if ui.button("重试").outline().small().clicked() {
                for key in std::mem::take(&mut save.failed).into_keys() {
                    save.due.insert(key, Instant::now());
                }
            }
            if ui
                .button("恢复未保存项")
                .ghost()
                .small()
                .disabled(save.writing.is_some())
                .clicked()
            {
                self.settings.draft.clone_from(&self.snapshot.settings);
                self.settings.queue_total = Default::default();
                *save = AutoSave::new(&self.snapshot.settings);
                self.settings.backup_message.clear();
            }
        });
    }

    pub(crate) fn apply_import(&mut self) {
        let f = &mut self.settings;
        if f.save.has_changes() {
            return;
        }
        if let Some(import) = f.save.import.take() {
            f.queue_total = Default::default();
            f.last_space_threshold_gib = 5;
            f.draft = import;
            f.save.observed.clone_from(&f.draft);
            f.save.due.insert("import".into(), Instant::now());
            f.backup_message.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewing_does_not_write_and_late_replies_keep_the_latest_value() {
        let mut draft = Settings::default();
        let start = Instant::now();
        let mut s = AutoSave::new(&draft);
        s.observe(&draft, start);
        assert!(s.take_ready(start, true).is_none());
        draft.subscription_check_minutes = 76;
        s.observe(&draft, start);
        let first = s.take_ready(start, false).unwrap();
        draft.subscription_check_minutes = 83;
        draft.font_size = 16;
        s.observe(&draft, start);
        assert!(s.take_ready(start, false).is_none());
        s.finish(&mut draft, Ok(first));
        assert_eq!(draft.subscription_check_minutes, 83);
        while let Some(next) = s.take_ready(start, true) {
            s.finish(&mut draft, Ok(next));
        }
        assert_eq!(s.confirmed, draft);
        assert_eq!(s.confirmed.font_size, 16);
        assert_eq!(s.confirmed.subscription_check_minutes, 83);
    }

    #[test]
    fn delayed_invalid_group_does_not_block_other_commits_or_loop() {
        let mut draft = Settings::default();
        let start = Instant::now();
        let mut s = AutoSave::new(&draft);
        draft.recorder_handle_time_start = "1".into();
        s.observe(&draft, start);
        assert!(s.take_ready(start, false).is_none());
        assert!(s.take_ready(start + DELAY, false).is_some());
        s.finish(&mut draft, Err("时段未完成".into()));
        draft.font_size = 16;
        s.observe(&draft, start);
        let next = s.take_ready(start, false).unwrap();
        assert_eq!(next.recorder_handle_time_start, "");
        s.finish(&mut draft, Ok(next));
        assert_eq!(draft.recorder_handle_time_start, "1");
        assert!(s.has_error());
        assert!(s.take_ready(start, true).is_none());
        draft.recorder_handle_time_start = "12:00".into();
        draft.recorder_handle_time_end = "22:00".into();
        s.observe(&draft, start);
        let next = s.take_ready(start, true).unwrap();
        assert_eq!(next.recorder_handle_time_end, "22:00");
        assert!(!s.has_error());
    }

    #[test]
    fn path_waits_for_blur_and_reverting_in_flight_is_not_lost() {
        let mut draft = Settings::default();
        let start = Instant::now();
        let mut s = AutoSave::new(&draft);
        s.editing = Some("records_dir".into());
        draft.records_dir = "D:/a".into();
        s.observe(&draft, start);
        assert!(s.take_ready(start + DELAY, false).is_none());
        s.editing = None;
        let first = s.take_ready(start, false).unwrap();
        draft.records_dir.clear();
        s.observe(&draft, start);
        s.finish(&mut draft, Ok(first));
        assert_eq!(draft.records_dir, "");
        assert_eq!(s.take_ready(start, true).unwrap().records_dir, "");
    }
}
