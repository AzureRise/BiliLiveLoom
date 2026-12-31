//! Viewing-only danmaku feeds for the monitor window.
//!
//! Each feed owns one anonymous [`DanmakuLiveSession`] and keeps only the most
//! recent chat, SuperChat and guard items in memory for display. It never
//! writes XML, creates recording sessions, reads recording credentials or
//! touches the recording store: closing a preview feed cannot affect a
//! recording, and watching alone never creates history.

use bililiveloom_danmaku::{
    DanmakuCaptureOptions, DanmakuEvent, DanmakuEventKind, DanmakuLiveSession, LiveSessionConfig,
    LiveSessionState, SessionCaptureOptions,
};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const MAX_ITEMS: usize = 40;
const MAX_SUPER_CHATS: usize = 5;

/// One displayable preview item. `kind` is `"chat"`, `"super_chat"` or
/// `"guard"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDanmakuItem {
    pub kind: &'static str,
    pub user: String,
    pub text: String,
    /// SuperChat price in CNY; zero for other kinds.
    pub price_cny: u64,
    pub received_ms: i64,
}

impl PreviewDanmakuItem {
    pub fn is_super_chat(&self) -> bool {
        self.kind == "super_chat"
    }

    pub fn is_guard(&self) -> bool {
        self.kind == "guard"
    }
}

/// Point-in-time view for the monitor sidebar.
#[derive(Debug, Clone, Default)]
pub struct PreviewDanmakuSnapshot {
    /// `connecting` | `connected` | `reconnecting` | `stopped`
    pub state: &'static str,
    pub items: Vec<PreviewDanmakuItem>,
    pub super_chats: Vec<PreviewDanmakuItem>,
    pub received: u64,
    pub last_error: Option<String>,
}

impl PreviewDanmakuSnapshot {
    pub fn state_label(&self) -> &'static str {
        match self.state {
            "connected" => "弹幕已连接",
            "reconnecting" => "弹幕重连中",
            "stopped" => "弹幕已停止",
            _ => "弹幕连接中",
        }
    }
}

#[derive(Default)]
struct FeedState {
    items: VecDeque<PreviewDanmakuItem>,
    super_chats: VecDeque<PreviewDanmakuItem>,
    received: u64,
}

/// Handle of one room's read-only preview feed. Dropping it stops the
/// underlying transport worker off the UI thread.
pub struct PreviewDanmakuFeed {
    room_id: u32,
    state: Arc<Mutex<FeedState>>,
    session: Option<DanmakuLiveSession>,
}

impl PreviewDanmakuFeed {
    /// Start anonymous capture for `room_id`. `on_update` is called from the
    /// transport worker whenever a displayable item arrives (used to wake the
    /// desktop repaint).
    pub fn start(
        room_id: u32,
        on_update: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let content = DanmakuCaptureOptions {
            chat: true,
            gift: false,
            super_chat: true,
            guard: true,
            room_changes: false,
            server_timestamp: true,
            raw: false,
        };
        let capture = SessionCaptureOptions::new(
            u64::from(room_id),
            format!("monitor-preview-{room_id}"),
            content,
        );
        let config = LiveSessionConfig::new(capture);
        let state = Arc::new(Mutex::new(FeedState::default()));
        let sink_state = Arc::clone(&state);
        let session = DanmakuLiveSession::start(config, move |event: DanmakuEvent| {
            let Some(item) = preview_item(&event) else {
                return;
            };
            if let Ok(mut state) = sink_state.lock() {
                state.received = state.received.saturating_add(1);
                if state.items.len() >= MAX_ITEMS {
                    state.items.pop_front();
                }
                state.items.push_back(item.clone());
                if item.is_super_chat() {
                    if state.super_chats.len() >= MAX_SUPER_CHATS {
                        state.super_chats.pop_front();
                    }
                    state.super_chats.push_back(item);
                }
            }
            on_update();
        })
        .map_err(|err| format!("无法启动弹幕预览：{err}"))?;
        Ok(Self {
            room_id,
            state,
            session: Some(session),
        })
    }

    pub fn room_id(&self) -> u32 {
        self.room_id
    }

    pub fn snapshot(&self) -> PreviewDanmakuSnapshot {
        let (state_name, last_error) = match &self.session {
            Some(session) => {
                let status = session.status();
                let state_name = match status.state {
                    LiveSessionState::Connected => "connected",
                    LiveSessionState::Reconnecting => "reconnecting",
                    LiveSessionState::Stopped => "stopped",
                    LiveSessionState::Connecting => "connecting",
                };
                (state_name, status.last_error.map(|reason| reason.to_string()))
            }
            None => ("stopped", None),
        };
        let (items, super_chats, received) = self
            .state
            .lock()
            .map(|state| {
                (
                    state.items.iter().cloned().collect::<Vec<_>>(),
                    state.super_chats.iter().cloned().collect::<Vec<_>>(),
                    state.received,
                )
            })
            .unwrap_or_default();
        PreviewDanmakuSnapshot {
            state: state_name,
            items,
            super_chats,
            received,
            last_error,
        }
    }

    /// Stop the feed without blocking the caller.
    pub fn stop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = std::thread::Builder::new()
                .name(format!("preview-danmaku-stop-{}", self.room_id))
                .spawn(move || drop(session));
        }
    }
}

impl Drop for PreviewDanmakuFeed {
    fn drop(&mut self) {
        self.stop();
    }
}

fn preview_item(event: &DanmakuEvent) -> Option<PreviewDanmakuItem> {
    let received_ms = event.recv_unix_ms;
    match &event.kind {
        DanmakuEventKind::Chat {
            text, username, ..
        } => Some(PreviewDanmakuItem {
            kind: "chat",
            user: username.clone(),
            text: text.clone(),
            price_cny: 0,
            received_ms,
        }),
        DanmakuEventKind::SuperChat {
            username, text, price, ..
        } => Some(PreviewDanmakuItem {
            kind: "super_chat",
            user: username.clone(),
            text: text.clone(),
            price_cny: *price,
            received_ms,
        }),
        DanmakuEventKind::GuardBuy {
            username,
            guard_level,
            count,
            ..
        } => Some(PreviewDanmakuItem {
            kind: "guard",
            user: username.clone(),
            text: format!("{} ×{}", guard_name(*guard_level), count),
            price_cny: 0,
            received_ms,
        }),
        _ => None,
    }
}

fn guard_name(level: u8) -> &'static str {
    match level {
        1 => "总督",
        2 => "提督",
        _ => "舰长",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: DanmakuEventKind) -> DanmakuEvent {
        DanmakuEvent {
            kind,
            recv_tick_ms: 10,
            recv_unix_ms: 1_700_000_000_000,
            server_ts_ms: None,
            transport_epoch: 1,
            transport_seq: 1,
            raw: None,
        }
    }

    #[test]
    fn chat_and_super_chat_become_preview_items() {
        let chat = preview_item(&event(DanmakuEventKind::Chat {
            text: "666".into(),
            uid: 1,
            username: "观众".into(),
            color: 0,
            mode: 1,
            font_size: 25,
            sent_at_ms: None,
        }))
        .unwrap();
        assert_eq!(chat.kind, "chat");
        assert_eq!(chat.user, "观众");
        assert_eq!(chat.text, "666");
        assert!(!chat.is_super_chat());

        let sc = preview_item(&event(DanmakuEventKind::SuperChat {
            uid: 2,
            username: "舰长甲".into(),
            text: "加油".into(),
            price: 30,
            duration_seconds: 60,
            id: None,
        }))
        .unwrap();
        assert!(sc.is_super_chat());
        assert_eq!(sc.price_cny, 30);
        assert_eq!(sc.text, "加油");

        let guard = preview_item(&event(DanmakuEventKind::GuardBuy {
            uid: 3,
            username: "新舰长".into(),
            guard_level: 3,
            count: 1,
            gift_name: "舰长".into(),
            price: None,
            id: None,
        }))
        .unwrap();
        assert!(guard.is_guard());
        assert_eq!(guard.text, "舰长 ×1");

        // Non-display kinds are ignored instead of shown as blank rows.
        assert!(preview_item(&event(DanmakuEventKind::RoomChange {
            title: "新标题".into(),
            area: String::new(),
            parent_area: String::new(),
        }))
        .is_none());
    }

    #[test]
    fn snapshot_labels_cover_each_transport_state() {
        for (state, label) in [
            ("connecting", "弹幕连接中"),
            ("connected", "弹幕已连接"),
            ("reconnecting", "弹幕重连中"),
            ("stopped", "弹幕已停止"),
        ] {
            let snapshot = PreviewDanmakuSnapshot {
                state,
                ..Default::default()
            };
            assert_eq!(snapshot.state_label(), label);
        }
    }
}
