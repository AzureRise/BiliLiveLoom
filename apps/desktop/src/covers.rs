//! Bounded static-image previews. All file I/O and pixel operations run on
//! workers. Only resized images enter the room cache.
use cpui::Bitmap;
use image::{ImageDecoder, ImageReader};
use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const MIB: u64 = 1024 * 1024;
const SOURCE_LIMIT: u64 = 20 * MIB;
const PIXEL_LIMIT: u64 = 16_000_000;
const MEMORY_LIMIT: usize = 30 * MIB as usize;
const DISK_LIMIT: u64 = 128 * MIB;
const FRESH: Duration = Duration::from_secs(600);
const RETRY: Duration = Duration::from_secs(30);
const CARD: (u32, u32) = (560, 224);
const AVATAR: u32 = 64; // 2 MiB for up to 128 visible/recent profiles
const UPLOAD: (u32, u32) = (508, 284);

#[derive(Clone, Copy, PartialEq)]
pub enum Layout {
    Card,
    Avatar,
    Upload,
    Original,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileVersion {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
}

fn version(path: &Path) -> Result<FileVersion, String> {
    let path = path.canonicalize().map_err(|e| format!("无法打开图片：{e}"))?;
    let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
    if !meta.is_file() { return Err("请选择图片文件。".into()); }
    if meta.len() > SOURCE_LIMIT { return Err("图片超过 20 MiB，已跳过预览。".into()); }
    Ok(FileVersion {
        path, bytes: meta.len(), modified: meta.modified().map_err(|e| e.to_string())?,
        created: meta.created().ok(),
    })
}

/// Called only from workers. A matching version avoids reading or decoding
/// the file again. A file replaced mid-read cannot poison the next hit.
pub fn local_thumbnail(path: &Path, previous: Option<&FileVersion>) -> ThumbnailResult {
    let source = version(path)?;
    if previous == Some(&source) { return Ok(None); }
    let bitmap = read_image(&source.path, Layout::Upload)?;
    if version(path)? != source { return Err("图片已更新，请重试。".into()); }
    Ok(Some((source, bitmap)))
}

pub fn read_image(path: &Path, layout: Layout) -> Result<Bitmap, String> {
    let mut bytes = Vec::new();
    fs::File::open(path).and_then(|file| file.take(SOURCE_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("无法读取图片：{e}"))?;
    decode(&bytes, layout)
}

// Workbench and cover-design jobs also decode an output PNG. Share the
// same two slots even if those jobs finish during a room-cover refresh.
struct DecodePermit;
static DECODERS: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
static SLOT_READY: std::sync::Condvar = std::sync::Condvar::new();

impl DecodePermit {
    fn acquire() -> Self {
        let active = DECODERS.lock().unwrap_or_else(|err| err.into_inner());
        let mut active = SLOT_READY.wait_while(active, |count| *count >= 2)
            .unwrap_or_else(|err| err.into_inner());
        *active += 1;
        Self
    }
}

impl Drop for DecodePermit {
    fn drop(&mut self) {
        *DECODERS.lock().unwrap_or_else(|err| err.into_inner()) -= 1;
        SLOT_READY.notify_one();
    }
}

pub(crate) fn decode(bytes: &[u8], layout: Layout) -> Result<Bitmap, String> {
    let _permit = DecodePermit::acquire();
    if bytes.len() as u64 > SOURCE_LIMIT { return Err("图片超过 20 MiB，已跳过预览。".into()); }
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(96 * MIB);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|_| "无法读取图片，请检查格式和尺寸。".to_string())?;
    let (w, h) = decoder.dimensions();
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > PIXEL_LIMIT || decoder.total_bytes() > 64 * MIB {
        return Err("图片过大，预览最多支持 1600 万像素。".into());
    }
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|_| "无法解码图片，请检查文件。".to_string())?;
    image.apply_orientation(orientation);
    let scaled = match layout {
        Layout::Avatar => {
            let (w, h) = (image.width(), image.height());
            let n = w.min(h);
            let mut pixels = image.crop_imm((w-n)/2, (h-n)/2, n, n)
                .thumbnail_exact(AVATAR, AVATAR).into_rgba8();
            let r = AVATAR as f32 * 0.5;
            for (x, y, p) in pixels.enumerate_pixels_mut() {
                let d = (x as f32 + 0.5 - r).hypot(y as f32 + 0.5 - r);
                p[3] = p[3].min(((r + 0.5 - d).clamp(0., 1.) * 255.) as u8);
            }
            return Bitmap::from_rgba(AVATAR, AVATAR, pixels.into_raw()).ok_or_else(|| "头像无效".into());
        }
        Layout::Card => {
            // Crop before resizing: a very tall panorama must not allocate
            // an enormous intermediate scaled to the card's full width.
            let (w, h) = (image.width(), image.height());
            let (cw, ch) = if w * CARD.1 > h * CARD.0 {
                ((h * CARD.0 / CARD.1).max(1), h)
            } else {
                (w, (w * CARD.1 / CARD.0).max(1))
            };
            image.crop_imm((w-cw)/2, (h-ch)/2, cw, ch).thumbnail_exact(CARD.0, CARD.1)
        }
        Layout::Upload if image.width() > UPLOAD.0 || image.height() > UPLOAD.1 => {
            image.thumbnail(UPLOAD.0, UPLOAD.1)
        }
        _ => image,
    };
    Bitmap::from_rgba(scaled.width(), scaled.height(), scaled.into_rgba8().into_raw())
        .ok_or_else(|| "图片尺寸无效。".into())
}

pub fn cache_dir(data_dir: &str) -> PathBuf {
    Path::new(data_dir).join("tmp").join("covers-v4")
}

pub fn url_key(url: &str) -> u64 {
    url.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn trim_disk(cache_dir: &Path, limit: u64) {
    let Ok(files) = fs::read_dir(cache_dir) else { return };
    let mut thumbnails: Vec<_> = files.flatten().filter_map(|file| {
        let name = file.file_name();
        let name = name.to_str()?;
        let key = name.strip_prefix("card-560x224-").or_else(|| name.strip_prefix("avatar-64-"))?.strip_suffix(".png")?;
        if key.len() != 16 || !key.bytes().all(|b| b.is_ascii_hexdigit()) { return None; }
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.is_symlink() { return None; }
        Some((meta.modified().ok()?, meta.len(), file.path()))
    }).collect();
    thumbnails.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.0));
    let mut total = 0u64;
    for (_, bytes, path) in thumbnails {
        total = total.saturating_add(bytes);
        if total > limit { let _ = fs::remove_file(path); }
    }
}

pub fn fetch_cover(url: &str, cache_dir: &Path, after: Option<SystemTime>, avatar: bool) -> Option<Bitmap> {
    let key = url_key(url);
    let (prefix, layout, (width, height)) = if avatar {
        ("avatar-64", Layout::Avatar, (AVATAR, AVATAR))
    } else { ("card-560x224", Layout::Card, CARD) };
    let png = cache_dir.join(format!("{prefix}-{key:016x}.png"));
    if let Some(modified) = fs::metadata(&png).ok().and_then(|m| m.modified().ok()) {
        // A pre-refresh worker may have just written a stale image. A
        // manual refresh bypasses disk hits for the entire freshness period.
        if after.is_none_or(|stamp| stamp.elapsed().is_ok_and(|age| age >= FRESH))
            && modified.elapsed().is_ok_and(|age| age < FRESH) {
            if let Ok(bitmap) = read_image(&png, layout) { return Some(bitmap); }
        }
    }
    if !url.starts_with("https://") && !url.starts_with("http://") { return None; }
    fs::create_dir_all(cache_dir).ok()?;
    let source = cache_dir.join(format!("{}-{prefix}-{key:016x}.download", std::process::id()));
    let loaded = bililiveloom_core::ffmpeg_recorder::download_cover(url, &source)
        .and_then(|_| read_image(&source, layout));
    let _ = fs::remove_file(&source);
    let bitmap = loaded.ok()?;
    if image::save_buffer_with_format(&png, bitmap.rgba(), width, height,
        image::ColorType::Rgba8, image::ImageFormat::Png).is_ok() {
        trim_disk(cache_dir, DISK_LIMIT);
    } else {
        let _ = fs::remove_file(&png);
    }
    Some(bitmap)
}

struct Entry {
    bitmap: Option<Bitmap>,
    touched: Instant,
    retry_at: Instant,
}

#[derive(Default)]
pub struct RoomCovers {
    items: HashMap<String, Entry>,
    shown: HashMap<u32, String>,
    generation: u64,
    invalidated: Option<SystemTime>,
    avatar_cache: bool,
}

impl RoomCovers {
    pub fn profiles() -> Self {
        Self { avatar_cache: true, ..Default::default() }
    }

    pub fn avatar(&self, url: &str) -> Option<&Bitmap> {
        // Never substitute another host's profile during a room/URL change.
        self.items.get(url)?.bitmap.as_ref()
    }

    pub fn bitmap(&self, room: u32) -> Option<&Bitmap> {
        self.items.get(self.shown.get(&room)?)?.bitmap.as_ref()
    }

    /// An old thumbnail stays visible until a replacement succeeds. Rooms
    /// store only URL references; identical URLs share a single bitmap.
    pub fn needs_request(&mut self, room: u32, url: &str) -> bool {
        if url.is_empty() { return false; }
        let Some(entry) = self.items.get_mut(url) else { return true };
        let now = Instant::now();
        entry.touched = now;
        if !self.avatar_cache && entry.bitmap.is_some() && self.shown.get(&room).is_none_or(|shown| shown != url) {
            self.shown.insert(room, url.to_string());
        }
        now >= entry.retry_at
    }

    pub fn request_version(&self) -> (u64, Option<SystemTime>) {
        (self.generation, self.invalidated)
    }

    pub fn refresh(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.invalidated = Some(SystemTime::now());
        for item in self.items.values_mut() { item.retry_at = Instant::now(); }
    }

    pub fn complete(&mut self, url: String, generation: u64, bitmap: Option<Bitmap>) {
        if generation != self.generation { return; }
        let now = Instant::now();
        let retry_at = now + if bitmap.is_some() { FRESH } else { RETRY };
        let entry = self.items.entry(url).or_insert(Entry { bitmap: None, touched: now, retry_at });
        if bitmap.is_some() { entry.bitmap = bitmap; }
        entry.touched = now;
        entry.retry_at = retry_at;
        self.evict(if self.avatar_cache { 2 * MIB as usize } else { MEMORY_LIMIT });
    }

    fn evict(&mut self, budget: usize) {
        let size = |item: &Entry| item.bitmap.as_ref().map_or(0, |bitmap| bitmap.rgba().len());
        let mut bytes: usize = self.items.values().map(size).sum();
        while bytes > budget || self.items.len() > 256 {
            let Some(key) = self.items.iter().min_by_key(|(_, item)| item.touched).map(|(key, _)| key.clone()) else { break };
            if let Some(removed) = self.items.remove(&key) {
                bytes = bytes.saturating_sub(size(&removed));
                self.shown.retain(|_, url| *url != key);
            }
        }
    }
}

pub type ThumbnailResult = Result<Option<(FileVersion, Bitmap)>, String>;

#[derive(Default)]
pub struct OriginalPreview {
    generation: u64,
    source: Option<(String, bool)>,
    result: Option<Result<Bitmap, String>>,
    native_size: bool,
}

impl OriginalPreview {
    pub fn open(&mut self, source: String, remote: bool) {
        self.generation = self.generation.wrapping_add(1);
        self.source = Some((source, remote));
        self.result = None;
        self.native_size = false;
    }

    pub fn complete(&mut self, generation: u64, result: Result<Bitmap, String>) {
        if self.source.is_some() && self.generation == generation {
            self.result = Some(result);
        }
    }

    pub fn close(&mut self) {
        self.source = None;
        self.result = None;
    }
}

pub fn show_original(app: &mut crate::app::DesktopApp, ui: &mut cpui::Ui<'_>) {
    let key = "preview.original";
    let state = &mut app.image_preview;
    let Some((source, remote)) = state.source.clone() else {
        if ui.is_dialog_open(key) { ui.close_dialog(key); }
        return;
    };
    if ui.dialog_dismissed(key) {
        state.close();
        return;
    }
    if !ui.is_dialog_open(key) { ui.open_dialog(key); }
    if state.result.is_none() && app.async_rt.image_worker_available() && !app.async_rt.is_pending(key) {
        let generation = state.generation;
        let root = cache_dir(&app.snapshot.data_dir);
        let input = source.clone();
        app.async_rt.spawn(app.backend.clone(), key, true, None, move |_| {
            let result = if remote {
                let path = root.join(format!("original-{}-{generation}.download", std::process::id()));
                let result = if input.starts_with("https://") || input.starts_with("http://") {
                    bililiveloom_core::ffmpeg_recorder::download_cover(&input, &path)
                        .and_then(|_| read_image(&path, Layout::Original))
                } else {
                    Err("封面链接无效。".into())
                };
                let _ = fs::remove_file(&path);
                result
            } else {
                read_image(Path::new(&input), Layout::Original)
            };
            Ok(crate::async_rt::Payload::OriginalImage { generation, result })
        });
    }
    let (win_w, win_h) = ui.window_size();
    let width = (win_w - 48.0).clamp(280.0, 1120.0);
    let mut close = false;
    let mut retry = false;
    ui.sheet(key).title("封面预览").size(width).children(|ui| {
        ui.flow().gap(8).items_center().children(|ui| {
            if let Some(Ok(image)) = &state.result {
                let (w, h) = image.size();
                ui.text(format!("{w} × {h}")).muted();
                if ui.button(if state.native_size { "适应窗口" } else { "原始尺寸" }).outline().clicked() {
                    state.native_size = !state.native_size;
                }
            }
            if !remote && ui.button("定位文件").outline().clicked() {
                if let Err(err) = bililiveloom_core::fsutil::reveal_path(Path::new(&source)) {
                    app.async_rt.toast("无法定位文件", err, crate::async_rt::ToastTone::Warning);
                }
            }
            close = ui.button("关闭").ghost().clicked();
        });
        match &state.result {
            Some(Ok(bitmap)) => {
                let (w, h) = bitmap.size();
                let scale = if state.native_size { 1.0 }
                    else { ((width - 56.0) / w as f32).min((win_h - 172.0).max(80.0) / h as f32).min(1.0) };
                ui.scroll().both_axes().fill().children(|ui| {
                    ui.image(bitmap).size(w as f32 * scale, h as f32 * scale).alt("原始封面图片");
                });
            }
            Some(Err(error)) => {
                ui.text(error.as_str()).muted();
                retry = ui.button("重试").outline().clicked();
            }
            None => { ui.text("正在读取原图…").muted(); }
        }
    });
    if close || ui.dialog_dismissed(key) {
        state.close();
        ui.close_dialog(key);
    } else if retry {
        state.open(source, remote);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let root = std::env::temp_dir().join(format!("blll-v4-image-{}-{}",
            std::process::id(), chrono::Utc::now().timestamp_nanos_opt().unwrap()));
        fs::create_dir(&root).unwrap();
        root
    }

    #[test]
    fn v4_static_formats_crop_and_fit_without_external_tools() {
        for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg, image::ImageFormat::WebP] {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(300, 600).write_to(&mut bytes, format).unwrap();
            let bytes = bytes.into_inner();
            assert_eq!(decode(&bytes, Layout::Original).unwrap().size(), (300, 600));
            assert_eq!(decode(&bytes, Layout::Card).unwrap().size(), CARD);
            let face = decode(&bytes, Layout::Avatar).unwrap();
            assert_eq!(face.size(), (64, 64));
            assert_eq!(face.rgba()[3], 0);
            assert_eq!(face.rgba()[4 * (32 * 64 + 32) + 3], 255);
            assert_eq!(decode(&bytes, Layout::Upload).unwrap().size(), (142, 284));
        }
        assert!(decode(b"broken", Layout::Card).is_err());
    }

    #[test]
    fn avatar_cache_is_shared_bounded_and_never_uses_another_profile() {
        let mut avatars = RoomCovers::profiles();
        let face = Bitmap::from_rgba(64,64,vec![255;64*64*4]).unwrap();
        avatars.complete("same".into(),0,Some(face.clone()));
        assert!(!avatars.needs_request(1, "same"));
        assert!(!avatars.needs_request(2, "same"));
        assert!(avatars.avatar("missing").is_none());
        assert_eq!(avatars.items.len(),1);
        avatars.refresh();
        avatars.complete("old".into(),0,Some(face.clone()));
        assert!(avatars.avatar("old").is_none());
        for i in 0..180 { avatars.complete(i.to_string(),1,Some(face.clone())); }
        assert_eq!(avatars.items.len(),128);
    }

    #[test]
    fn v4_oversized_image_header_is_rejected_before_pixel_decode() {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 5000, 4000);
        encoder.set_color(png::ColorType::Grayscale);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&vec![0; 20_000_000]).unwrap();
        drop(writer);
        assert!(bytes.len() < SOURCE_LIMIT as usize);
        assert!(decode(&bytes, Layout::Upload).is_err());
    }

    #[test]
    fn v4_file_replacement_and_disk_cleanup_preserve_originals() {
        let root = folder();
        let source = root.join("source.png");
        image::DynamicImage::new_rgb8(2, 4).save(&source).unwrap();
        let (old, first) = local_thumbnail(&source, None).unwrap().unwrap();
        assert_eq!(first.size(), (2, 4));
        assert!(local_thumbnail(&source, Some(&old)).unwrap().is_none());
        image::DynamicImage::new_rgb8(60, 40).save(&source).unwrap();
        let (_, changed) = local_thumbnail(&source, Some(&old)).unwrap().unwrap();
        assert_eq!(changed.size(), (60, 40));
        let output = root.join("upload-covers");
        fs::create_dir(&output).unwrap();
        let final_cover = output.join("cover.png");
        fs::copy(&source, &final_cover).unwrap();
        let cached = root.join("card-560x224-0000000000000020.png");
        fs::copy(&source, &cached).unwrap();
        trim_disk(&root, 0);
        assert!(!cached.exists());
        assert!(source.exists() && final_cover.exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn v4_memory_budget_refresh_retries_and_stale_originals() {
        let mut cache = RoomCovers::default();
        let make = || Bitmap::from_rgba(1, 1, vec![8, 12, 20, 255]).unwrap();
        cache.complete("url".into(), 0, Some(make()));
        assert!(!cache.needs_request(1, "url"));
        assert!(!cache.needs_request(2, "url"));
        assert_eq!(cache.items.len(), 1);
        cache.refresh();
        cache.complete("url".into(), 0, Some(make()));
        assert!(cache.needs_request(1, "url"));
        cache.complete("url".into(), 1, None);
        assert!(cache.bitmap(1).is_some());
        assert!(!cache.needs_request(1, "url"));
        cache.items.get_mut("url").unwrap().retry_at = Instant::now();
        assert!(cache.needs_request(2, "url"));
        cache.complete("other".into(), 1, Some(make()));
        cache.items.get_mut("url").unwrap().touched = Instant::now() - RETRY;
        cache.evict(4);
        assert!(cache.bitmap(1).is_none());
        assert_eq!(cache.items.len(), 1);
        let mut preview = OriginalPreview::default();
        preview.open("old".into(), false);
        let generation = preview.generation;
        preview.open("new".into(), false);
        preview.complete(generation, Ok(make()));
        assert!(preview.result.is_none());
        preview.close();
        preview.complete(preview.generation, Ok(make()));
        assert!(preview.result.is_none());
    }
}
