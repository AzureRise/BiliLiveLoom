//! Normalize FileClosed metadata at ingestion. The worker checks actual
//! files separately, including after recovery and before handing off a path.
use crate::events::EventSource;
use crate::models::{Settings, WebhookEvent};
use quick_xml::{Reader, XmlVersion, events::Event};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Segment {
    pub video: String,
    pub xml: Option<String>,
    #[serde(default)]
    pub cover: Option<String>,
    root: String,
    internal_session: Option<String>,
}

/// An absent session is not a synthetic room/day identifier. Callers can
/// instead use their explicitly configured quiet-period grouping.
pub fn session_key(event: &WebhookEvent) -> String {
    event
        .session_id
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

impl Segment {
    pub fn from_event(
        source: EventSource,
        event: &WebhookEvent,
        settings: &Settings,
    ) -> Result<Self, String> {
        if event.event_type != "FileClosed" {
            return Err("仅接收已关闭的录制文件".into());
        }
        let internal = source == EventSource::FfmpegInternal;
        let root = if internal {
            event
                .records_root
                .as_deref()
                .unwrap_or(&settings.records_dir)
        } else {
            // External senders cannot grant themselves access to another
            // directory, even if their payload contains an internal marker.
            &settings.records_dir
        };
        let root = local_absolute(root)?;
        let relative = event
            .relative_path
            .as_deref()
            .map(relative_file)
            .transpose()?;
        let absolute = event
            .absolute_path
            .as_deref()
            .map(local_absolute)
            .transpose()?;
        let video = match (relative, absolute) {
            (Some(relative), absolute) => {
                let path = root.join(relative);
                if absolute.as_ref().is_some_and(|other| *other != path) {
                    return Err("录制事件的相对路径与绝对路径不一致".into());
                }
                path
            }
            (None, Some(path)) => path,
            _ => return Err("录制事件缺少视频路径".into()),
        };
        validate_video(&root, &video)?;
        let session = session_key(event);
        Ok(Self {
            video: video.to_string_lossy().into_owned(),
            xml: None,
            cover: None,
            root: root.to_string_lossy().into_owned(),
            internal_session: (internal && !session.is_empty()).then_some(session),
        })
    }

    /// Simulation has no trusted filesystem root. It can supply sample
    /// inputs to the planner but cannot be promoted to real work.
    pub fn example(path: &str, with_xml: bool) -> Self {
        Self {
            video: path.to_owned(),
            cover: Some(
                Path::new(path)
                    .with_extension("cover.jpg")
                    .to_string_lossy()
                    .into_owned(),
            ),
            xml: with_xml.then(|| {
                Path::new(path)
                    .with_extension("xml")
                    .to_string_lossy()
                    .into_owned()
            }),
            root: String::new(),
            internal_session: None,
        }
    }

    pub fn check_video(&self) -> Result<(), String> {
        let root = local_absolute(&self.root)?;
        let video = local_absolute(&self.video)?;
        validate_video(&root, &video)?;
        let file = checked_file(&root, &video)?;
        let mut header = Vec::with_capacity(377);
        file.take(377)
            .read_to_end(&mut header)
            .map_err(|e| format!("无法读取视频文件头：{e}"))?;
        let ext = extension(&video);
        let valid = match ext.as_str() {
            "flv" => header.starts_with(b"FLV\x01") && header.len() >= 9,
            "mp4" | "mov" | "m4v" => matches!(
                header.get(4..8),
                Some(b"ftyp" | b"moov" | b"mdat" | b"wide" | b"free")
            ),
            "mkv" | "webm" => header.starts_with(b"\x1a\x45\xdf\xa3"),
            "avi" => header.starts_with(b"RIFF") && header.get(8..12) == Some(b"AVI "),
            "ts" => header.len() >= 188 && header.iter().step_by(188).all(|&b| b == 0x47),
            _ => false,
        };
        if !valid {
            return Err("录制文件头与视频格式不符".into());
        }
        Ok(())
    }

    pub fn check(&self) -> Result<Self, String> {
        self.check_video()?;
        // Derive the sidecar afresh; a previously serialized XML path is
        // never authority to read a different file.
        let path = Path::new(&self.video).with_extension("xml");
        let xml = checked_file(Path::new(&self.root), &path)
            .ok()
            .filter(|file| sealed_xml(file, self.internal_session.as_deref()))
            .map(|_| path.to_string_lossy().into_owned());
        Ok(Self {
            xml,
            ..self.clone()
        })
    }

    /// A trigger never supplies a trusted cover path. Re-derive the sidecar
    /// under the verified recording root, including the recorder's _partNNN convention.
    pub(crate) fn checked_cover(
        &self,
        saved: Option<&(String, u64, [u8; 32])>,
    ) -> Option<(String, String)> {
        let root = local_absolute(&self.root).ok()?;
        let video = local_absolute(&self.video).ok()?;
        let direct = video.with_extension("cover.jpg");
        let common = (|| {
            let (base, number) = video.file_stem()?.to_str()?.rsplit_once('_')?;
            let digits = number
                .strip_prefix("part")
                .or_else(|| number.strip_prefix("PART"))?;
            if base.is_empty() || digits.len() < 3 || !digits.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            Some(video.with_file_name(format!("{base}.cover.jpg")))
        })();
        let candidates = if let Some((path, _, _)) = saved {
            vec![local_absolute(path).ok()?]
        } else {
            std::iter::once(direct).chain(common).collect()
        };
        candidates.into_iter().find_map(|path| {
            let file = checked_file(&root, &path).ok()?;
            let meta = file.metadata().ok()?;
            let size = meta.len();
            if size > 20 * 1024 * 1024 || saved.is_some_and(|(_, expected, _)| *expected != size) {
                return None;
            }
            let mut bytes = Vec::with_capacity(size as usize);
            file.take(size + 1).read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 != size {
                return None;
            }
            if saved.is_some_and(|(_, _, digest)| digest != &cover_digest(&bytes)) {
                return None;
            }
            validate_cover(&bytes)?;
            let modified = meta
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            let name = path.to_string_lossy().into_owned();
            Some((
                name.clone(),
                format!("{name}|{size}|{}", modified.as_nanos()),
            ))
        })
    }
}

/// Verify the exact, already recorded image on a background worker. Does
/// not search adjacent paths or resolve an image from the network.
pub fn validate_recorded_cover(path: &Path, size: u64, digest: Option<[u8; 32]>) -> bool {
    let Some(root) = path.parent() else {
        return false;
    };
    if !path.is_absolute() || size == 0 || size > 20 * 1024 * 1024 {
        return false;
    }
    let Ok(file) = checked_file(root, path) else {
        return false;
    };
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size + 1).read_to_end(&mut bytes).is_ok()
        && bytes.len() as u64 == size
        && digest.is_none_or(|expected| cover_digest(&bytes) == expected)
        && validate_cover(&bytes).is_some()
}

pub(crate) fn cover_digest(bytes: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref());
    out
}

pub(crate) fn validate_cover(bytes: &[u8]) -> Option<()> {
    use image::ImageDecoder;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(64 * 1024 * 1024);
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    reader.limits(limits);
    let decoder = reader.into_decoder().ok()?;
    if decoder.total_bytes() > 64 * 1024 * 1024 {
        return None;
    }
    image::DynamicImage::from_decoder(decoder).ok()?;
    Some(())
}

fn local_absolute(raw: &str) -> Result<PathBuf, String> {
    let text = raw.replace('\\', "/");
    let path = Path::new(&text);
    if text.trim() != text
        || text.starts_with("//")
        || !path.is_absolute()
        || path
            .components()
            .any(|component| component == Component::ParentDir)
        || text.chars().any(char::is_control)
    {
        return Err("录制路径必须是本机绝对路径".into());
    }
    Ok(path.components().collect())
}

fn relative_file(raw: &str) -> Result<PathBuf, String> {
    let text = raw.replace('\\', "/");
    if text.split('/').any(|part| {
        let name = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            name.as_str(),
            "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
        ) || name
            .strip_prefix("COM")
            .or_else(|| name.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && n.chars().all(char::is_numeric));
        part.is_empty()
            || part.starts_with('.')
            || part.ends_with([' ', '.'])
            || part.chars().any(char::is_control)
            || part.contains([':', '<', '>', '"', '|', '?', '*'])
            || device
    }) {
        return Err("录制路径含无效目录、设备名或临时文件".into());
    }
    Ok(Path::new(&text).components().collect())
}

fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn validate_video(root: &Path, path: &Path) -> Result<(), String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "视频不在允许的录制目录内")?;
    relative_file(&relative.to_string_lossy())?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !crate::media::VIDEO_EXTENSIONS.contains(&extension(path).as_str())
        || stem
            .rsplit('.')
            .next()
            .is_some_and(|ext| matches!(ext, "tmp" | "temp" | "partial" | "part" | "download"))
    {
        return Err("流程只接受正式视频文件".into());
    }
    Ok(())
}

pub(crate) fn checked_file(root: &Path, path: &Path) -> Result<File, String> {
    if !path.starts_with(root) {
        return Err("文件不在录制目录内".into());
    }
    // Check each component before resolving the next. In particular a
    // junction must not cause a lookup on a network share.
    let mut cursor = PathBuf::new();
    for component in path.components() {
        cursor.push(component);
        if !matches!(component, Component::Normal(_)) {
            continue;
        }
        let meta = fs::symlink_metadata(&cursor).map_err(|e| format!("无法检查录制路径：{e}"))?;
        #[cfg(windows)]
        let link = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x0400 != 0
        };
        #[cfg(not(windows))]
        let link = meta.is_symlink();
        if link {
            return Err("录制路径不允许使用符号链接或重解析点".into());
        }
        if cursor == path && (!meta.is_file() || meta.len() == 0) {
            return Err("录制文件为空或不是普通文件".into());
        }
    }
    let canonical_root = root.canonicalize().map_err(|e| e.to_string())?;
    let canonical = path.canonicalize().map_err(|e| e.to_string())?;
    if !canonical.starts_with(&canonical_root) {
        return Err("实际文件位于录制目录外".into());
    }
    File::open(canonical).map_err(|e| format!("无法打开录制文件：{e}"))
}

fn sealed_xml(mut file: &File, session: Option<&str>) -> bool {
    let Ok(before) = file.metadata() else {
        return false;
    };
    // A short tail read handles the common case of a still-open file. Only
    // scan the full document after the writer has emitted its closing tag.
    let mut tail = [0u8; 4096];
    let len = before.len().min(tail.len() as u64) as usize;
    if file.seek(SeekFrom::End(-(len as i64))).is_err()
        || file.read_exact(&mut tail[..len]).is_err()
        || !tail[..len].trim_ascii_end().ends_with(b"</i>")
        || file.rewind().is_err()
    {
        return false;
    }
    let mut reader = Reader::from_reader(BufReader::new(file.take(before.len())));
    let mut buf = Vec::new();
    let mut depth = 0;
    let mut closed = false;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(tag)) => {
                if depth == 0 {
                    if closed || tag.name().as_ref() != b"i" {
                        return false;
                    }
                    if let Some(expected) = session {
                        let Ok(Some(id)) = tag.try_get_attribute("session_id") else {
                            return false;
                        };
                        if !id
                            .normalized_value(XmlVersion::Implicit1_0)
                            .is_ok_and(|value| value == expected)
                        {
                            return false;
                        }
                    }
                }
                depth += 1;
                if depth > 64 {
                    return false;
                }
            }
            Ok(Event::End(_)) if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    closed = true;
                }
            }
            Ok(Event::Eof) => break,
            Ok(Event::Decl(_)) if depth == 0 && !closed => {}
            Ok(Event::Text(text)) if depth == 0 && text.as_ref().trim_ascii().is_empty() => {}
            Ok(Event::Comment(_)) => {}
            Ok(Event::Text(_) | Event::Empty(_) | Event::CData(_) | Event::GeneralRef(_))
                if depth > 0 => {}
            _ => return false,
        }
        buf.clear();
    }
    closed
        && file.metadata().is_ok_and(|after| {
            after.len() == before.len() && after.modified().ok() == before.modified().ok()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FLV: &[u8] = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00";

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("loom-flow-assets-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(dir.join("records")).unwrap();
            Self(dir)
        }

        fn settings(&self) -> Settings {
            Settings {
                records_dir: self.0.join("records").to_string_lossy().into_owned(),
                ..Settings::default()
            }
        }

        fn event(&self, relative: &str) -> WebhookEvent {
            crate::webhook_events::normalize_webhook(json!({
                "version": 3, "id": "close-2", "type": "recording.output.closed",
                "room": {"number": 522}, "data": {"SessionId": "session-A", "RelativePath": relative}
            })).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn assets_no_io_at_ingestion_check_video_and_xml_independently() {
        let fixture = Fixture::new();
        let mut event = fixture.event("room\\中文_part001.flv");
        let segment =
            Segment::from_event(EventSource::Custom, &event, &fixture.settings()).unwrap();
        assert!(segment.check_video().is_err());
        let path = Path::new(&segment.video);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, []).unwrap();
        assert!(segment.check_video().is_err());
        fs::write(path, b"wrong type").unwrap();
        assert!(segment.check_video().is_err());
        fs::write(path, FLV).unwrap();
        segment.check_video().unwrap();
        assert!(segment.check().unwrap().xml.is_none());
        let xml = path.with_extension("xml");
        for invalid in [
            "<i><d>unfinished",
            "<i><d></i>",
            "<i></i><i></i>",
            "<other></other>",
            "<!DOCTYPE i><i></i>",
        ] {
            fs::write(&xml, invalid).unwrap();
            assert!(segment.check().unwrap().xml.is_none(), "{invalid}");
        }
        fs::write(
            &xml,
            "<?xml version=\"1.0\"?>\n<i><d p=\"0\">弹幕 &amp; 测试</d></i>\n",
        )
        .unwrap();
        assert_eq!(segment.check().unwrap().xml.as_deref(), xml.to_str());
        let session = session_key(&event);
        event.event_type = "SessionEnded".into();
        assert_eq!(session, session_key(&event));
        assert!(Segment::from_event(EventSource::Custom, &event, &fixture.settings()).is_err());
        event.session_id = None;
        assert!(session_key(&event).is_empty());
    }

    #[test]
    fn assets_internal_root_and_session_only_trusted_for_internal_events() {
        let fixture = Fixture::new();
        let mut event = fixture.event("clip.flv");
        let custom = fixture.0.join("override");
        fs::create_dir(&custom).unwrap();
        event.records_root = Some(custom.to_string_lossy().into_owned());
        fs::write(custom.join("clip.flv"), FLV).unwrap();
        let settings = fixture.settings();
        let internal = Segment::from_event(EventSource::FfmpegInternal, &event, &settings).unwrap();
        let external = Segment::from_event(EventSource::Blrec, &event, &settings).unwrap();
        assert!(external.check_video().is_err());
        internal.check_video().unwrap();
        let xml = custom.join("clip.xml");
        fs::write(&xml, "<i session_id=\"session-OLD\"></i>").unwrap();
        assert!(internal.check().unwrap().xml.is_none());
        fs::write(&xml, "<i session_id=\"session-A\"></i>").unwrap();
        assert_eq!(internal.check().unwrap().xml.as_deref(), xml.to_str());
        let mut forged = internal.clone();
        forged.video = fixture.0.join("outside.flv").to_string_lossy().into_owned();
        fs::write(&forged.video, FLV).unwrap();
        assert!(forged.check_video().is_err());
        let simulation = Segment::example(&internal.video, true);
        assert!(simulation.xml.is_some());
        assert!(simulation.check_video().is_err());
    }

    #[test]
    fn assets_block_remote_device_escaped_temp_and_nonmedia_paths() {
        let fixture = Fixture::new();
        let settings = fixture.settings();
        for raw in [
            "../outside.mp4",
            "dir\\..\\outside.flv",
            "dir/../../clip.mkv",
            "C:movie.mp4",
            "\\\\other\\share\\test.flv",
            "//other/share/test.mp4",
            "/\\server\\file.mp4",
            "\\\\?\\C:\\clip.flv",
            "x:ads.flv",
            "CON.flv",
            "aux.mp4",
            "LPT1.mp4",
            ".loom-split/session/part.flv",
            ".blt-tmp-clip.mp4",
            "x.partial.mkv",
            "x.tmp.flv",
            "x.flv.tmp",
            "x.xml",
            "foo.mp4.",
            "x.mp4/stream.txt",
        ] {
            assert!(
                Segment::from_event(EventSource::Custom, &fixture.event(raw), &settings).is_err(),
                "{raw}"
            );
        }
        let mut event = fixture.event("ok.mp4");
        event.absolute_path = Some(fixture.0.join("other.mp4").to_string_lossy().into_owned());
        assert!(Segment::from_event(EventSource::External, &event, &settings).is_err());
        event.relative_path = None;
        assert!(Segment::from_event(EventSource::External, &event, &settings).is_err());
        event.absolute_path = Some(
            fixture
                .0
                .join("records")
                .join("ok.mp4")
                .to_string_lossy()
                .into_owned(),
        );
        assert!(Segment::from_event(EventSource::External, &event, &settings).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn assets_reject_symlinks_in_video_and_xml_paths() {
        use std::os::unix::fs::symlink;
        let fixture = Fixture::new();
        let records = fixture.0.join("records");
        fs::write(fixture.0.join("video.flv"), FLV).unwrap();
        symlink(&fixture.0, records.join("alias")).unwrap();
        let escaped = Segment::from_event(
            EventSource::Blrec,
            &fixture.event("alias/video.flv"),
            &fixture.settings(),
        )
        .unwrap();
        assert!(escaped.check_video().is_err());
        fs::write(records.join("video.flv"), FLV).unwrap();
        fs::write(fixture.0.join("video.xml"), "<i></i>").unwrap();
        symlink(fixture.0.join("video.xml"), records.join("video.xml")).unwrap();
        let safe = Segment::from_event(
            EventSource::Blrec,
            &fixture.event("video.flv"),
            &fixture.settings(),
        )
        .unwrap();
        assert!(safe.check().unwrap().xml.is_none());
    }
}
