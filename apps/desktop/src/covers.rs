//! Room-cover thumbnails for the live cards.
//!
//! Fetching and decoding run on async worker threads; the UI only ever asks
//! for a cached bitmap or shows a flat placeholder. The original image is
//! downloaded with the same UA/Referer helper the recorder uses for saved
//! covers, then normalized to a small PNG thumbnail with FFmpeg so it can be
//! decoded by CPUI's PNG backend. The thumbnail is cached on disk by
//! `(room_id, cover_url)` and in memory by the caller, so neither a failed
//! download nor an unavailable FFmpeg can block or spam room cards.

use cpui::Bitmap;
use std::path::{Path, PathBuf};

/// Disk cache directory: `<data_dir>/tmp/covers`.
pub fn cache_dir(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join("tmp").join("covers")
}

/// Stable 64-bit FNV-1a hash so a changed cover URL gets its own cache entry.
fn url_key(url: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in url.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Worker-thread entry point. Returns `None` for an empty URL, a failed
/// download, or an undecodable image; callers treat that as "show placeholder".
pub fn fetch_cover(room_id: u32, url: &str, cache_dir: &Path, ffmpeg: Option<&str>) -> Option<Bitmap> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let key = url_key(url);
    let png = cache_dir.join(format!("{room_id}-{key:016x}.png"));
    if let Ok(bytes) = std::fs::read(&png) {
        if let Ok(bitmap) = Bitmap::from_png(&bytes) {
            return Some(bitmap);
        }
        let _ = std::fs::remove_file(&png);
    }
    if std::fs::create_dir_all(cache_dir).is_err() {
        return None;
    }
    let source = cache_dir.join(format!("{room_id}-{key:016x}.src"));
    if bililiveloom_core::ffmpeg_recorder::download_cover(url, &source).is_err() {
        let _ = std::fs::remove_file(&source);
        return None;
    }
    // A PNG cover can be decoded directly; JPEG/WebP need FFmpeg to produce a
    // PNG thumbnail first. Missing FFmpeg simply leaves the placeholder.
    let direct = std::fs::read(&source).ok().and_then(|bytes| Bitmap::from_png(&bytes).ok());
    let bitmap = direct.or_else(|| {
        let ffmpeg = ffmpeg.filter(|path| !path.trim().is_empty())?;
        convert_to_png(ffmpeg, &source, &png)?;
        let bytes = std::fs::read(&png).ok()?;
        Bitmap::from_png(&bytes).ok()
    });
    let _ = std::fs::remove_file(&source);
    bitmap
}

/// Convert the downloaded cover into a 480×216 (card-cover aspect) PNG.
fn convert_to_png(ffmpeg: &str, source: &Path, png: &Path) -> Option<()> {
    let mut command = std::process::Command::new(ffmpeg);
    command
        .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(source)
        .args([
            "-vf",
            "scale=480:216:force_original_aspect_ratio=increase,crop=480:216",
            "-frames:v",
            "1",
        ])
        .arg(png);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: never flash a console for a background thumbnail.
        command.creation_flags(0x0800_0000);
    }
    command.status().ok()?.success().then_some(())
}
