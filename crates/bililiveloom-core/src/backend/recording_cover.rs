//! Bind a successfully published local cover to its producing attempt.
//! A later room image can never substitute for this recording artifact.
use super::*;
use crate::recording::{MediaFile, MediaFileKind, MediaFileOwner, MediaFileState};

pub(super) fn register(
    inner: &Inner,
    session: &str,
    attempt: &str,
    root: &Path,
    path: &Path,
    digest: [u8; 32],
) -> Result<(), String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    let relative = path.strip_prefix(root).map_err(|_| "封面不在录制目录中")?;
    let mut guard = lock(&inner.recording_store);
    let store = guard.as_mut().ok_or("没有录制记录")?;
    if store.media_files.iter().any(|m| {
        m.session_id == session
            && m.kind == MediaFileKind::Cover
            && m.state == MediaFileState::Closed
    }) {
        return Ok(());
    }
    let mut next = store.clone();
    let owned = next
        .attempts
        .iter_mut()
        .find(|a| a.id == attempt && a.session_id == session)
        .ok_or("找不到录制尝试")?;
    let live = next
        .sessions
        .iter_mut()
        .find(|s| s.id == session && s.room_id == owned.room_id)
        .ok_or("找不到直播场次")?;
    let id = format!("{attempt}:cover");
    let stamp = now();
    let mut media = MediaFile::new(
        &id,
        session,
        MediaFileOwner::attempt(attempt),
        MediaFileKind::Cover,
        path.to_string_lossy(),
        relative.to_string_lossy(),
        stamp,
    );
    media.cover_digest = Some(digest);
    media.begin_finalizing().map_err(|e| e.to_string())?;
    media.close(stamp, size, None).map_err(|e| e.to_string())?;
    owned.media_files.push(id.clone());
    live.media_files.push(id);
    next.media_files.push(media);
    next.save(&inner.data_dir).map_err(|e| e.to_string())?;
    *store = next;
    Ok(())
}

pub(super) fn saved(inner: &Inner, room: u32, session: &str) -> Option<(String, u64, [u8; 32])> {
    let guard = lock(&inner.recording_store);
    let store = guard.as_ref()?;
    let live = store
        .sessions
        .iter()
        .find(|s| s.id == session && s.room_id == room)?;
    store
        .media_files
        .iter()
        .find(|m| {
            m.session_id == session
                && m.kind == MediaFileKind::Cover
                && m.state == MediaFileState::Closed
                && live.media_files.contains(&m.id)
        })
        .and_then(|m| Some((m.path.clone(), m.size_bytes, m.cover_digest?)))
}
